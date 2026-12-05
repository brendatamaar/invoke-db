//! Private-key loading and host-key fingerprints.
//!
//! # Supported private-key formats (v1 decision, PRD § SSH tunnel)
//!
//! Decoding is delegated to `russh::keys::decode_secret_key` (built with the
//! `key-encryption` + `key-rsa` + `key-ecdsa` features), which gives v1:
//!
//! | Format | Header | Encrypted variant |
//! | --- | --- | --- |
//! | OpenSSH (`ssh-keygen` default) | `-----BEGIN OPENSSH PRIVATE KEY-----` | yes (`bcrypt` KDF + `aes256-ctr`/`aes256-gcm`) |
//! | PuTTY `.ppk` v2 and v3 | `PuTTY-User-Key-File-2/3:` | yes (`aes256-cbc`, v3 Argon2 KDF) |
//! | PKCS#8 | `-----BEGIN PRIVATE KEY-----` / `ENCRYPTED PRIVATE KEY` | yes (PBES2) |
//! | PKCS#1 RSA (legacy PEM) | `-----BEGIN RSA PRIVATE KEY-----` | yes (`DEK-Info: AES-128-CBC`) |
//!
//! Key algorithms: Ed25519, ECDSA (P-256/384/521) and RSA (`rsa-sha2-256/512`
//! negotiated with the server, `ssh-rsa` fallback). DSA and FIDO/`sk-*`
//! keys are not supported (use the agent for hardware keys).
//!
//! Passphrases are never logged or stored here: they come from
//! [`super::SshSecretSource`] and are dropped right after decoding.

use russh::keys::{self, HashAlg, PrivateKey, PublicKey, PublicKeyOrCertificate};

use super::{HostKeyFingerprint, SshError};

/// Textual private-key container detected from the file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyFormat {
    OpenSsh,
    PuttyPpk,
    Pkcs8,
    Pkcs8Encrypted,
    Pkcs1Rsa,
    /// SEC1 `EC PRIVATE KEY` (decoded through the PKCS#8 path).
    Sec1Ec,
    Unknown,
}

/// Detect the container format from the key text (no decoding).
pub fn detect_key_format(text: &str) -> KeyFormat {
    let trimmed = text.trim_start();
    if trimmed.starts_with("PuTTY-User-Key-File-") {
        return KeyFormat::PuttyPpk;
    }
    for line in trimmed.lines() {
        match line.trim() {
            "-----BEGIN OPENSSH PRIVATE KEY-----" => return KeyFormat::OpenSsh,
            "-----BEGIN PRIVATE KEY-----" => return KeyFormat::Pkcs8,
            "-----BEGIN ENCRYPTED PRIVATE KEY-----" => return KeyFormat::Pkcs8Encrypted,
            "-----BEGIN RSA PRIVATE KEY-----" => return KeyFormat::Pkcs1Rsa,
            "-----BEGIN EC PRIVATE KEY-----" => return KeyFormat::Sec1Ec,
            _ => {}
        }
    }
    KeyFormat::Unknown
}

/// `true` when the key text is encrypted and needs a passphrase.
pub fn key_is_encrypted(text: &str) -> bool {
    match detect_key_format(text) {
        KeyFormat::PuttyPpk => text.lines().any(|l| {
            l.strip_prefix("Encryption:")
                .is_some_and(|v| !v.trim().eq_ignore_ascii_case("none"))
        }),
        KeyFormat::Pkcs8Encrypted => true,
        KeyFormat::Pkcs1Rsa | KeyFormat::Sec1Ec => text.contains("ENCRYPTED"),
        KeyFormat::OpenSsh => matches!(
            keys::decode_secret_key(text, None),
            Err(keys::Error::KeyIsEncrypted)
        ),
        KeyFormat::Pkcs8 | KeyFormat::Unknown => false,
    }
}

/// Decode a private key (see the module doc for formats). `passphrase` is
/// only used for encrypted keys.
pub fn decode_private_key(text: &str, passphrase: Option<&str>) -> Result<PrivateKey, SshError> {
    let format = detect_key_format(text);
    if format == KeyFormat::Unknown {
        return Err(SshError::Key(
            "unrecognized private key format (expected OpenSSH, PuTTY .ppk, PKCS#8 or PKCS#1 PEM)"
                .into(),
        ));
    }
    let encrypted = key_is_encrypted(text);
    if encrypted && passphrase.is_none() {
        return Err(SshError::Key(
            "private key is encrypted; passphrase required".into(),
        ));
    }
    keys::decode_secret_key(text, passphrase).map_err(|e| match e {
        keys::Error::KeyIsEncrypted => {
            SshError::Key("private key is encrypted; passphrase required".into())
        }
        other if encrypted => SshError::Key(format!(
            "could not decrypt private key (wrong passphrase?): {other}"
        )),
        other => SshError::Key(format!("could not read private key: {other}")),
    })
}

/// OpenSSH-style fingerprint of a raw public key.
pub fn public_key_fingerprint(key: &PublicKey) -> HostKeyFingerprint {
    HostKeyFingerprint {
        algorithm: key.algorithm().as_str().to_owned(),
        sha256: key.fingerprint(HashAlg::Sha256).to_string(),
    }
}

/// Fingerprint of the server host key presented during the handshake. For
/// host certificates the fingerprint is that of the certified key (what
/// `ssh-keygen -lf` shows), with the certificate algorithm name.
pub fn host_key_fingerprint(key: &PublicKeyOrCertificate) -> HostKeyFingerprint {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => public_key_fingerprint(key),
        PublicKeyOrCertificate::Certificate(cert) => {
            let inner = PublicKey::from(cert.public_key().clone());
            HostKeyFingerprint {
                algorithm: cert.algorithm().to_certificate_type().to_owned(),
                sha256: inner.fingerprint(HashAlg::Sha256).to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::ssh_key::LineEnding;
    use russh::keys::{Algorithm, ssh_key};

    fn ed25519() -> PrivateKey {
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
    }

    #[test]
    fn fingerprint_is_openssh_sha256_without_padding() {
        let key = ed25519();
        let fp = public_key_fingerprint(key.public_key());
        assert_eq!(fp.algorithm, "ssh-ed25519");
        assert!(fp.sha256.starts_with("SHA256:"), "{}", fp.sha256);
        let b64 = fp.sha256.trim_start_matches("SHA256:");
        // 32-byte digest -> 43 base64 chars without '=' padding.
        assert_eq!(b64.len(), 43);
        assert!(!b64.contains('='));
        assert_eq!(fp.to_string(), format!("ssh-ed25519 {}", fp.sha256));
        assert_ne!(fp.to_core(), db_core::connection::Fingerprint::NONE);

        let same = host_key_fingerprint(&PublicKeyOrCertificate::PublicKey {
            key: key.public_key().clone(),
            hash_alg: None,
        });
        assert_eq!(same, fp);
    }

    #[test]
    fn known_fingerprint_vector() {
        // Public key + fingerprint as printed by `ssh-keygen -lf`.
        let key = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti",
        )
        .unwrap();
        let fp = public_key_fingerprint(&key);
        assert_eq!(fp.algorithm, "ssh-ed25519");
        assert_eq!(
            fp.sha256,
            "SHA256:UCUiLr7Pjs9wFFJMDByLgc3NrtdU344OgUM45wZPcIQ"
        );
    }

    #[test]
    fn detects_formats() {
        let key = ed25519();
        let openssh = key.to_openssh(LineEnding::LF).unwrap();
        assert_eq!(detect_key_format(&openssh), KeyFormat::OpenSsh);
        assert!(!key_is_encrypted(&openssh));
        assert_eq!(
            detect_key_format("PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\n"),
            KeyFormat::PuttyPpk
        );
        assert!(!key_is_encrypted(
            "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\n"
        ));
        assert!(key_is_encrypted(
            "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: aes256-cbc\n"
        ));
        assert_eq!(
            detect_key_format("-----BEGIN RSA PRIVATE KEY-----\nabc\n"),
            KeyFormat::Pkcs1Rsa
        );
        assert_eq!(detect_key_format("garbage"), KeyFormat::Unknown);
        assert!(matches!(
            decode_private_key("garbage", None),
            Err(SshError::Key(_))
        ));
    }

    #[test]
    fn decodes_plain_and_encrypted_openssh_keys() {
        let key = ed25519();
        let plain = key.to_openssh(LineEnding::LF).unwrap();
        let decoded = decode_private_key(&plain, None).unwrap();
        assert_eq!(decoded.public_key(), key.public_key());

        let enc = key.encrypt(&mut rand::rng(), "s3cret").unwrap();
        let enc_text = enc.to_openssh(LineEnding::LF).unwrap();
        assert!(key_is_encrypted(&enc_text));

        let err = decode_private_key(&enc_text, None).unwrap_err();
        assert!(err.to_string().contains("passphrase required"), "{err}");

        let err = decode_private_key(&enc_text, Some("wrong")).unwrap_err();
        assert!(matches!(err, SshError::Key(_)), "{err}");

        let ok = decode_private_key(&enc_text, Some("s3cret")).unwrap();
        assert_eq!(ok.public_key(), key.public_key());
    }

    #[test]
    fn decodes_unencrypted_ppk() {
        // PPK v3 with `Encryption: none` built from a known OpenSSH key.
        let key = ed25519();
        let public = key.public_key().to_bytes().unwrap();
        let ssh_key::private::KeypairData::Ed25519(kp) = key.key_data() else {
            unreachable!()
        };
        // Private blob: mpint-free `string(private 32 bytes)` for ed25519.
        let mut private = Vec::new();
        private.extend_from_slice(&(32u32).to_be_bytes());
        private.extend_from_slice(kp.private.as_ref());
        let b64 = |b: &[u8]| {
            use ssh_key::encoding::base64::{Base64, Encoding};
            Base64::encode_string(b)
        };
        let pub_b64 = b64(&public);
        let priv_b64 = b64(&private);
        let comment = "test";
        let mac = ppk_v3_unencrypted_mac("ssh-ed25519", comment, &public, &private);
        let ppk = format!(
            "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\nComment: {comment}\nPublic-Lines: 1\n{pub_b64}\nPrivate-Lines: 1\n{priv_b64}\nPrivate-MAC: {mac}\n"
        );
        assert_eq!(detect_key_format(&ppk), KeyFormat::PuttyPpk);
        let decoded = decode_private_key(&ppk, None).unwrap();
        assert_eq!(decoded.public_key().key_data(), key.public_key().key_data());
    }

    /// HMAC-SHA-256 with an empty key over the PPK v3 MAC payload.
    fn ppk_v3_unencrypted_mac(alg: &str, comment: &str, public: &[u8], private: &[u8]) -> String {
        let mut data = Vec::new();
        for part in [alg.as_bytes(), b"none", comment.as_bytes(), public, private] {
            data.extend_from_slice(&(part.len() as u32).to_be_bytes());
            data.extend_from_slice(part);
        }
        hmac_sha256(&[], &data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        use ssh_key::sha2::{Digest, Sha256};
        let mut k = [0u8; 64];
        k[..key.len()].copy_from_slice(key);
        let mut inner = Sha256::new();
        inner.update(k.map(|b| b ^ 0x36));
        inner.update(data);
        let inner = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(k.map(|b| b ^ 0x5c));
        outer.update(inner);
        outer.finalize().into()
    }
}
