//! Platform credential storage for database passwords (Windows Credential Manager
//! via the `windows` crate directly, with an in-memory fallback for non-Windows hosts
//! and automated tests).
//!
//! Security invariant (PRD): passwords are NEVER written to `profiles.json` or any
//! other config file on disk.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use thiserror::Error;

/// Prefix used for all Windows Credential Manager target names.
pub const CREDENTIAL_TARGET_PREFIX: &str = "invoke-db:";

/// Errors returned by [`CredentialStore`] implementations.
#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("profile id must be non-empty and must not contain NUL bytes")]
    InvalidProfileId,
    #[error("password exceeds maximum credential blob size")]
    PasswordTooLarge,
    #[error("stored credential payload is not valid UTF-16")]
    InvalidUtf16,
    #[error("credential store backend error: {0}")]
    Backend(String),
}

/// Build the canonical credential target name (`invoke-db:{profile_id}`).
pub fn target_name_for_profile(profile_id: &str) -> Result<String, CredentialError> {
    if profile_id.is_empty() || profile_id.contains('\0') {
        return Err(CredentialError::InvalidProfileId);
    }
    Ok(format!("{CREDENTIAL_TARGET_PREFIX}{profile_id}"))
}

/// Encode a UTF-8 string into UTF-16LE bytes (without trailing NUL) for `CREDENTIALW::CredentialBlob`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn encode_utf16le_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Decode UTF-16LE bytes read from `CREDENTIALW::CredentialBlob` back into a `String`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn decode_utf16le_bytes(bytes: &[u8]) -> Result<String, CredentialError> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(CredentialError::InvalidUtf16);
    }
    let units: Vec<u16> = chunks
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    String::from_utf16(&units).map_err(|_| CredentialError::InvalidUtf16)
}

/// Thread-safe secret storage abstraction for per-profile passwords.
pub trait CredentialStore: Send + Sync {
    fn get_password(&self, profile_id: &str) -> Result<Option<String>, CredentialError>;
    fn set_password(&self, profile_id: &str, password: &str) -> Result<(), CredentialError>;
    fn delete_password(&self, profile_id: &str) -> Result<(), CredentialError>;
}

/// Windows Credential Manager backed by `CredReadW`, `CredWriteW`, `CredDeleteW`, and `CredFree`.
#[cfg(target_os = "windows")]
#[derive(Debug, Default, Clone, Copy)]
pub struct WinCredStore;

#[cfg(target_os = "windows")]
impl WinCredStore {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::ffi::c_void;
    use std::ptr;
    use std::slice;

    use windows::Win32::Foundation::ERROR_NOT_FOUND;
    use windows::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    };
    use windows::core::{PCWSTR, PWSTR};

    use super::{
        CredentialError, CredentialStore, WinCredStore, decode_utf16le_bytes, encode_utf16le_bytes,
        target_name_for_profile,
    };

    fn encode_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct CredGuard(*mut CREDENTIALW);

    impl Drop for CredGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CredFree(self.0.cast::<c_void>());
                }
            }
        }
    }

    impl CredentialStore for WinCredStore {
        fn get_password(&self, profile_id: &str) -> Result<Option<String>, CredentialError> {
            let target = target_name_for_profile(profile_id)?;
            let target_wide = encode_wide_null(&target);
            let mut cred_ptr: *mut CREDENTIALW = ptr::null_mut();

            let res = unsafe {
                CredReadW(
                    PCWSTR(target_wide.as_ptr()),
                    CRED_TYPE_GENERIC,
                    None,
                    &mut cred_ptr,
                )
            };

            if let Err(err) = res {
                if err.code() == ERROR_NOT_FOUND.to_hresult() {
                    return Ok(None);
                }
                return Err(CredentialError::Backend(err.to_string()));
            }

            let guard = CredGuard(cred_ptr);
            let cred = unsafe { &*guard.0 };
            if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                return Ok(Some(String::new()));
            }

            let blob = unsafe {
                slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize)
            };
            decode_utf16le_bytes(blob).map(Some)
        }

        fn set_password(&self, profile_id: &str, password: &str) -> Result<(), CredentialError> {
            let target = target_name_for_profile(profile_id)?;
            let mut target_wide = encode_wide_null(&target);
            let mut blob = encode_utf16le_bytes(password);
            let blob_len =
                u32::try_from(blob.len()).map_err(|_| CredentialError::PasswordTooLarge)?;

            let cred = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: PWSTR(target_wide.as_mut_ptr()),
                CredentialBlobSize: blob_len,
                CredentialBlob: if blob.is_empty() {
                    ptr::null_mut()
                } else {
                    blob.as_mut_ptr()
                },
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..Default::default()
            };

            unsafe { CredWriteW(&cred, 0) }.map_err(|err| CredentialError::Backend(err.to_string()))
        }

        fn delete_password(&self, profile_id: &str) -> Result<(), CredentialError> {
            let target = target_name_for_profile(profile_id)?;
            let target_wide = encode_wide_null(&target);

            let res = unsafe { CredDeleteW(PCWSTR(target_wide.as_ptr()), CRED_TYPE_GENERIC, None) };
            match res {
                Ok(()) => Ok(()),
                Err(err) if err.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
                Err(err) => Err(CredentialError::Backend(err.to_string())),
            }
        }
    }
}

/// In-memory credential store used in unit tests and as the fallback on non-Windows targets.
#[derive(Default)]
pub struct InMemoryCredStore {
    entries: RwLock<HashMap<String, String>>,
}

impl InMemoryCredStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl fmt::Debug for InMemoryCredStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("InMemoryCredStore")
            .field("entry_count", &count)
            .finish()
    }
}

impl CredentialStore for InMemoryCredStore {
    fn get_password(&self, profile_id: &str) -> Result<Option<String>, CredentialError> {
        let target = target_name_for_profile(profile_id)?;
        let guard = self
            .entries
            .read()
            .map_err(|_| CredentialError::Backend("in-memory credential lock poisoned".into()))?;
        Ok(guard.get(&target).cloned())
    }

    fn set_password(&self, profile_id: &str, password: &str) -> Result<(), CredentialError> {
        let target = target_name_for_profile(profile_id)?;
        let mut guard = self
            .entries
            .write()
            .map_err(|_| CredentialError::Backend("in-memory credential lock poisoned".into()))?;
        guard.insert(target, password.to_string());
        Ok(())
    }

    fn delete_password(&self, profile_id: &str) -> Result<(), CredentialError> {
        let target = target_name_for_profile(profile_id)?;
        let mut guard = self
            .entries
            .write()
            .map_err(|_| CredentialError::Backend("in-memory credential lock poisoned".into()))?;
        guard.remove(&target);
        Ok(())
    }
}

/// Return the default platform [`CredentialStore`]: Windows Credential Manager on Windows,
/// [`InMemoryCredStore`] on non-Windows platforms.
pub fn default_credential_store() -> Arc<dyn CredentialStore> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(WinCredStore::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(InMemoryCredStore::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_cred_store_get_set_delete_and_missing() {
        let store = InMemoryCredStore::new();

        // Missing key returns Ok(None) and deleting missing key is a clean Ok(()).
        assert_eq!(store.get_password("pg-local").unwrap(), None);
        store.delete_password("pg-local").unwrap();

        // Set and retrieve.
        store.set_password("pg-local", "s3cr3t!").unwrap();
        assert_eq!(
            store.get_password("pg-local").unwrap().as_deref(),
            Some("s3cr3t!")
        );

        // Overwrite existing secret.
        store.set_password("pg-local", "rotated-pw").unwrap();
        assert_eq!(
            store.get_password("pg-local").unwrap().as_deref(),
            Some("rotated-pw")
        );

        // Delete removes secret.
        store.delete_password("pg-local").unwrap();
        assert_eq!(store.get_password("pg-local").unwrap(), None);

        // Invalid profile IDs are rejected.
        assert!(matches!(
            store.set_password("", "pw"),
            Err(CredentialError::InvalidProfileId)
        ));
        assert!(matches!(
            store.get_password("bad\0id"),
            Err(CredentialError::InvalidProfileId)
        ));
    }

    #[test]
    fn utf16le_blob_roundtrip_and_redacted_debug() {
        let original = "p@ssw0rd-日本語-🔐";
        let bytes = encode_utf16le_bytes(original);
        let decoded = decode_utf16le_bytes(&bytes).unwrap();
        assert_eq!(decoded, original);

        assert!(matches!(
            decode_utf16le_bytes(&[0x41]),
            Err(CredentialError::InvalidUtf16)
        ));

        let store = InMemoryCredStore::new();
        store.set_password("prod", "do-not-leak").unwrap();
        let dbg = format!("{store:?}");
        assert!(!dbg.contains("do-not-leak"));
    }
}
