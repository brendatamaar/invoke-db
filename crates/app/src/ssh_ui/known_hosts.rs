//! Pinned SSH host keys (`known_hosts.json`, next to `profiles.json`) and the
//! pure trust decision used by [`super::verifier::AppHostKeyVerifier`].
//!
//! Security invariants (PRD § SSH tunnel, `Q3` `InvMandatoryHostVerification`):
//! * A corrupt / unreadable file is a hard error. It is NEVER treated as
//!   "empty", because that would silently turn a key mismatch into a
//!   first-connect prompt.
//! * A pinned key is only replaced through an explicit [`KnownHostsStore::remove`]
//!   (e.g. a future "forget host" action), never from the mismatch modal.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use db_transport::ssh::{HostKeyCheck, HostKeyFingerprint, SshHop};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::profiles::ProfileStore;

/// File name of the known-hosts store, placed next to `profiles.json`.
pub const KNOWN_HOSTS_FILE_NAME: &str = "known_hosts.json";

const KNOWN_HOSTS_FORMAT_VERSION: u32 = 1;

/// Outcome of comparing a presented server key against the pinned one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyDecision {
    /// Presented key equals the pinned key.
    Trusted,
    /// No pin yet: the mandatory fingerprint prompt must be shown.
    PromptRequired,
    /// A different key is pinned: hard failure, no way to accept from the UI.
    Mismatch { pinned: HostKeyFingerprint },
}

/// Pure trust decision (no I/O). Algorithm AND fingerprint must both match.
pub fn decide(
    pinned: Option<&HostKeyFingerprint>,
    presented: &HostKeyFingerprint,
) -> HostKeyDecision {
    match pinned {
        None => HostKeyDecision::PromptRequired,
        Some(p) if p == presented => HostKeyDecision::Trusted,
        Some(p) => HostKeyDecision::Mismatch { pinned: p.clone() },
    }
}

/// Canonical `host:port` key (host trimmed + ASCII-lowercased, since DNS
/// names are case-insensitive).
pub fn known_host_key(host: &str, port: u16) -> String {
    format!("{}:{}", host.trim().to_ascii_lowercase(), port)
}

/// [`known_host_key`] for a hop.
pub fn known_host_key_for_hop(hop: &SshHop) -> String {
    known_host_key(&hop.host, hop.port)
}

/// [`known_host_key`] for a verification request.
pub fn known_host_key_for_check(check: &HostKeyCheck) -> String {
    known_host_key(&check.host, check.port)
}

/// Errors returned by [`KnownHostsStore`].
#[derive(Debug, Error)]
pub enum KnownHostsError {
    #[error("known hosts I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("known hosts file is corrupt: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported known hosts file version {0}")]
    UnsupportedVersion(u32),
}

#[derive(Debug, Serialize, Deserialize)]
struct KnownHostsFile {
    version: u32,
    #[serde(default)]
    hosts: BTreeMap<String, HostKeyFingerprint>,
}

/// Result of [`KnownHostsStore::pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOutcome {
    /// Newly pinned.
    Pinned,
    /// The same key was already pinned (no change).
    AlreadyPinned,
    /// A different key is already pinned; nothing was changed.
    Conflict { pinned: HostKeyFingerprint },
}

/// In-memory map `host:port` → pinned [`HostKeyFingerprint`] backed by a JSON
/// file. Mutations only touch memory; call [`KnownHostsStore::save`] to persist.
#[derive(Debug, Clone)]
pub struct KnownHostsStore {
    path: PathBuf,
    hosts: BTreeMap<String, HostKeyFingerprint>,
}

impl KnownHostsStore {
    /// Empty store bound to `path` (nothing is read).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            hosts: BTreeMap::new(),
        }
    }

    /// `known_hosts.json` in the same directory as [`ProfileStore::default_path`]
    /// (`%APPDATA%\invoke-db\` on Windows).
    pub fn default_path() -> PathBuf {
        Self::path_next_to(&ProfileStore::default_path())
    }

    /// `known_hosts.json` next to an arbitrary profiles file.
    pub fn path_next_to(profiles_path: &Path) -> PathBuf {
        profiles_path.with_file_name(KNOWN_HOSTS_FILE_NAME)
    }

    /// Load from `path`. A missing or blank file yields an empty store; a corrupt
    /// file is an error (never silently reset).
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, KnownHostsError> {
        let path = path.into();
        let hosts = match fs::read_to_string(&path) {
            Ok(raw) if raw.trim().is_empty() => BTreeMap::new(),
            Ok(raw) => {
                let file: KnownHostsFile = serde_json::from_str(&raw)?;
                if file.version != KNOWN_HOSTS_FORMAT_VERSION {
                    return Err(KnownHostsError::UnsupportedVersion(file.version));
                }
                file.hosts
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path, hosts })
    }

    /// [`Self::load`] from [`Self::default_path`].
    pub fn load_default() -> Result<Self, KnownHostsError> {
        Self::load(Self::default_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.hosts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Pinned key for `host:port` (use [`known_host_key`] to build `host_key`).
    pub fn lookup(&self, host_key: &str) -> Option<&HostKeyFingerprint> {
        self.hosts.get(host_key)
    }

    /// Pinned key for `host`/`port`.
    pub fn lookup_host(&self, host: &str, port: u16) -> Option<&HostKeyFingerprint> {
        self.lookup(&known_host_key(host, port))
    }

    /// Trust decision for a verification request against this store.
    pub fn decide_check(&self, check: &HostKeyCheck) -> HostKeyDecision {
        decide(
            self.lookup(&known_host_key_for_check(check)),
            &check.fingerprint,
        )
    }

    /// Pin `fingerprint` for `host_key` unless a DIFFERENT key is already pinned.
    pub fn pin(
        &mut self,
        host_key: impl Into<String>,
        fingerprint: HostKeyFingerprint,
    ) -> PinOutcome {
        let host_key = host_key.into();
        match self.hosts.get(&host_key) {
            Some(existing) if *existing == fingerprint => PinOutcome::AlreadyPinned,
            Some(existing) => PinOutcome::Conflict {
                pinned: existing.clone(),
            },
            None => {
                self.hosts.insert(host_key, fingerprint);
                PinOutcome::Pinned
            }
        }
    }

    /// Remove a pin (explicit "forget host"). Returns the removed key.
    pub fn remove(&mut self, host_key: &str) -> Option<HostKeyFingerprint> {
        self.hosts.remove(host_key)
    }

    /// Iterate pins in `host:port` order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &HostKeyFingerprint)> {
        self.hosts.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Atomically persist (temp file + rename), creating parent directories.
    pub fn save(&self) -> Result<(), KnownHostsError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = KnownHostsFile {
            version: KNOWN_HOSTS_FORMAT_VERSION,
            hosts: self.hosts.clone(),
        };
        let json = serde_json::to_string_pretty(&file)?;
        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, json.as_bytes())?;
        if fs::rename(&tmp_path, &self.path).is_err() {
            // Fallback on filesystems where rename over an existing file can fail.
            fs::write(&self.path, json.as_bytes())?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Unique scratch path under the OS temp dir.
    pub(crate) fn temp_known_hosts_path(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("invoke-db-ssh-ui-{tag}-{}-{n}", std::process::id()))
            .join(KNOWN_HOSTS_FILE_NAME)
    }

    pub(crate) fn fp(alg: &str, sha: &str) -> HostKeyFingerprint {
        HostKeyFingerprint {
            algorithm: alg.into(),
            sha256: format!("SHA256:{sha}"),
        }
    }

    #[test]
    fn decide_covers_all_three_outcomes() {
        let a = fp("ssh-ed25519", "AAAA");
        let b = fp("ssh-ed25519", "BBBB");
        let a_rsa = fp("rsa-sha2-256", "AAAA");

        assert_eq!(decide(None, &a), HostKeyDecision::PromptRequired);
        assert_eq!(decide(Some(&a), &a), HostKeyDecision::Trusted);
        assert_eq!(
            decide(Some(&a), &b),
            HostKeyDecision::Mismatch { pinned: a.clone() }
        );
        // Algorithm is part of the identity.
        assert_eq!(
            decide(Some(&a), &a_rsa),
            HostKeyDecision::Mismatch { pinned: a.clone() }
        );
    }

    #[test]
    fn host_key_is_normalized() {
        assert_eq!(
            known_host_key("  Bastion.Example.COM ", 22),
            "bastion.example.com:22"
        );
        let hop = SshHop::new("DB-GW", 2222, "u", db_transport::ssh::SshAuthMethod::Agent);
        assert_eq!(known_host_key_for_hop(&hop), "db-gw:2222");
    }

    #[test]
    fn pin_lookup_remove_and_conflict() {
        let mut store = KnownHostsStore::new(temp_known_hosts_path("pin"));
        let a = fp("ssh-ed25519", "AAAA");
        let b = fp("ssh-ed25519", "BBBB");
        assert!(store.is_empty());
        assert_eq!(store.pin("h:22", a.clone()), PinOutcome::Pinned);
        assert_eq!(store.pin("h:22", a.clone()), PinOutcome::AlreadyPinned);
        assert_eq!(
            store.pin("h:22", b.clone()),
            PinOutcome::Conflict { pinned: a.clone() }
        );
        assert_eq!(store.lookup("h:22"), Some(&a));
        assert_eq!(store.lookup_host("H", 22), Some(&a));
        assert_eq!(store.remove("h:22"), Some(a));
        assert_eq!(store.lookup("h:22"), None);
    }

    #[test]
    fn persistence_roundtrip_and_missing_file() {
        let path = temp_known_hosts_path("persist");
        // Missing file → empty store.
        let mut store = KnownHostsStore::load(&path).unwrap();
        assert!(store.is_empty());

        store.pin("bastion:22", fp("ssh-ed25519", "AAAA"));
        store.pin("db:2222", fp("ecdsa-sha2-nistp256", "CCCC"));
        store.save().unwrap();
        assert!(!path.with_extension("json.tmp").exists());

        let reloaded = KnownHostsStore::load(&path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(
            reloaded.lookup("db:2222"),
            Some(&fp("ecdsa-sha2-nistp256", "CCCC"))
        );

        // Overwrite with a removal.
        let mut again = reloaded.clone();
        again.remove("bastion:22");
        again.save().unwrap();
        assert_eq!(KnownHostsStore::load(&path).unwrap().len(), 1);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_file_is_an_error_not_an_empty_store() {
        let path = temp_known_hosts_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        assert!(matches!(
            KnownHostsStore::load(&path),
            Err(KnownHostsError::Json(_))
        ));
        fs::write(&path, r#"{"version": 99, "hosts": {}}"#).unwrap();
        assert!(matches!(
            KnownHostsStore::load(&path),
            Err(KnownHostsError::UnsupportedVersion(99))
        ));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn default_path_is_next_to_profiles() {
        let p = KnownHostsStore::default_path();
        assert_eq!(p.file_name().unwrap(), KNOWN_HOSTS_FILE_NAME);
        assert_eq!(p.parent(), ProfileStore::default_path().parent());
    }
}
