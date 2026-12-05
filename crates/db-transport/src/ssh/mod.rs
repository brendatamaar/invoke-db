//! SSH tunnel transport (Phase 5, `Q3`) built on `russh` (pure Rust).
//!
//! # Frozen public contract (coordinator-owned)
//!
//! The types and signatures declared in THIS file are consumed in parallel by
//! `crates/app/src/ssh_ui/**`. Changes must be ADDITIVE only (new methods,
//! new enum variants behind `#[non_exhaustive]`, new modules). Implementation
//! lives in the submodules.
//!
//! Model (`docs/PRD.md` § SSH tunnel, `specs/quint/connection_tunnel.qnt`):
//! * ONE shared SSH connection per profile ([`SshTunnel`]); every DB
//!   connection (metadata + each tab session) gets its own `direct-tcpip`
//!   channel on it.
//! * Multi-hop jump hosts: `hops[0]` is the entry host dialed over TCP; each
//!   following hop is reached through a `direct-tcpip` channel of the previous
//!   one; the LAST hop forwards to the database endpoint.
//! * Auth per hop: password, key file (+ passphrase), or SSH agent
//!   ([`SshAgentProvider`]: Pageant / Windows OpenSSH named pipe on Windows).
//! * Host verification is MANDATORY for every hop through
//!   [`HostKeyVerifier`]; there is no bypass flag anywhere in this API.
//! * Local ports for drivers that cannot take a custom stream (MySQL) are
//!   chosen automatically ([`SshTunnel::local_forward`] binds `127.0.0.1:0`).

use std::fmt;
use std::sync::Arc;

use db_core::connection::Fingerprint;
use db_core::driver::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::TransportError;

pub mod agent;
pub mod keys;
pub mod tunnel;

pub use agent::default_agent_provider;
pub use keys::{KeyFormat, decode_private_key, detect_key_format, host_key_fingerprint};
pub use tunnel::{LocalForward, SshTransport, SshTunnel};

// =============================================================================
// Configuration (serializable, NO secrets)
// =============================================================================

/// How one hop authenticates. Secrets are never stored here; they come from
/// [`SshSecretSource`] at connect time.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SshAuthMethod {
    /// Password from [`SshSecretSource`] (`SshSecretKind::Password`).
    Password,
    /// Private key file (OpenSSH or PuTTY `.ppk`); an encrypted key asks
    /// [`SshSecretSource`] for `SshSecretKind::KeyPassphrase`.
    KeyFile { path: String },
    /// Keys held by the platform SSH agent ([`SshAgentProvider`]).
    Agent,
}

/// One SSH host in the chain.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SshHop {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: SshAuthMethod,
}

impl SshHop {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        auth: SshAuthMethod,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            auth,
        }
    }

    /// `host:port` key used for known-hosts pinning.
    pub fn host_key_id(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// SSH tunnel settings of one connection profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SshTunnelConfig {
    /// `hops[0]` = entry host, `hops[last]` = host that forwards to the DB.
    pub hops: Vec<SshHop>,
    /// SSH keepalive interval; `0` disables keepalives.
    #[serde(default = "default_keepalive_secs")]
    pub keepalive_secs: u32,
    /// Timeout for TCP connect + handshake of each hop.
    #[serde(default = "default_ssh_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
}

fn default_keepalive_secs() -> u32 {
    30
}

fn default_ssh_connect_timeout_ms() -> u64 {
    10_000
}

impl SshTunnelConfig {
    pub fn single(hop: SshHop) -> Self {
        Self {
            hops: vec![hop],
            keepalive_secs: default_keepalive_secs(),
            connect_timeout_ms: default_ssh_connect_timeout_ms(),
        }
    }

    /// Entry hop (the one whose host key drives the profile-level `Q3` core).
    pub fn entry_hop(&self) -> Option<&SshHop> {
        self.hops.first()
    }

    /// Reject empty chains, empty host/user, port 0 and empty key paths.
    pub fn validate(&self) -> Result<(), SshError> {
        if self.hops.is_empty() {
            return Err(SshError::Config("at least one SSH hop is required".into()));
        }
        for (i, hop) in self.hops.iter().enumerate() {
            if hop.host.trim().is_empty() {
                return Err(SshError::Config(format!("hop {}: host is empty", i + 1)));
            }
            if hop.port == 0 {
                return Err(SshError::Config(format!("hop {}: port must be > 0", i + 1)));
            }
            if hop.username.trim().is_empty() {
                return Err(SshError::Config(format!(
                    "hop {}: username is empty",
                    i + 1
                )));
            }
            if let SshAuthMethod::KeyFile { path } = &hop.auth
                && path.trim().is_empty()
            {
                return Err(SshError::Config(format!(
                    "hop {}: key file path is empty",
                    i + 1
                )));
            }
        }
        Ok(())
    }
}

// =============================================================================
// Secrets (CredentialStore adapter lives in the app)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SshSecretKind {
    Password,
    KeyPassphrase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSecretRequest {
    pub hop_index: usize,
    pub hop: SshHop,
    pub kind: SshSecretKind,
}

/// Supplies hop passwords / key passphrases at connect time (Credential
/// Manager or a user prompt). `Ok(None)` = no secret available.
pub trait SshSecretSource: Send + Sync {
    fn secret(&self, request: SshSecretRequest) -> BoxFuture<'_, Result<Option<String>, SshError>>;
}

// =============================================================================
// Host-key verification (mandatory, no bypass)
// =============================================================================

/// Server host-key fingerprint as shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HostKeyFingerprint {
    /// Key algorithm, e.g. `ssh-ed25519`.
    pub algorithm: String,
    /// OpenSSH-style `SHA256:<base64-no-pad>` fingerprint.
    pub sha256: String,
}

impl HostKeyFingerprint {
    /// Project onto the `Q3` core [`Fingerprint`] (u64): first 8 bytes of the
    /// FNV-1a-64 hash of `algorithm + " " + sha256`; never [`Fingerprint::NONE`].
    pub fn to_core(&self) -> Fingerprint {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self
            .algorithm
            .bytes()
            .chain(std::iter::once(b' '))
            .chain(self.sha256.bytes())
        {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if h == 0 {
            Fingerprint(1)
        } else {
            Fingerprint(h)
        }
    }
}

impl fmt::Display for HostKeyFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.algorithm, self.sha256)
    }
}

/// One host-key decision request, issued for EVERY hop during the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyCheck {
    pub hop_index: usize,
    pub host: String,
    pub port: u16,
    pub fingerprint: HostKeyFingerprint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyVerdict {
    Accept,
    Reject,
}

/// Decides whether a server key is trusted (known-hosts pin match, or the
/// user accepted the mandatory prompt). Rejection aborts the handshake.
pub trait HostKeyVerifier: Send + Sync {
    fn verify(&self, check: HostKeyCheck) -> BoxFuture<'_, HostKeyVerdict>;
}

// =============================================================================
// Agent
// =============================================================================

/// Platform SSH agent (Windows: Pageant + `\\.\pipe\openssh-ssh-agent`;
/// elsewhere: `SSH_AUTH_SOCK` or an unavailable stub). Implementations may
/// add methods (additive); the app only relies on these two.
pub trait SshAgentProvider: Send + Sync {
    fn label(&self) -> &'static str;
    fn is_available(&self) -> bool;

    /// Open a fresh connection to the agent (used to list identities and to
    /// sign the auth challenge). Additive; the default reports "unsupported".
    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        let label = self.label();
        Box::pin(async move {
            Err(SshError::Agent(format!(
                "SSH agent `{label}` does not support signing"
            )))
        })
    }
}

/// Type-erased byte stream to an SSH agent (unix socket, named pipe, Pageant).
pub type SshAgentStream = Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin + 'static>;

/// Connected SSH agent client (russh agent protocol).
pub type SshAgentClient = russh::keys::agent::client::AgentClient<SshAgentStream>;

/// Shared handle type.
pub type SharedAgentProvider = Arc<dyn SshAgentProvider>;

// =============================================================================
// Errors
// =============================================================================

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("invalid SSH configuration: {0}")]
    Config(String),
    #[error("SSH connect to hop {hop_index} failed: {message}")]
    Connect { hop_index: usize, message: String },
    #[error("host key of hop {hop_index} was rejected")]
    HostKeyRejected { hop_index: usize },
    #[error("authentication failed on hop {hop_index}: {message}")]
    AuthFailed { hop_index: usize, message: String },
    #[error("SSH agent error: {0}")]
    Agent(String),
    #[error("SSH key error: {0}")]
    Key(String),
    #[error("SSH channel error: {0}")]
    Channel(String),
    #[error("SSH tunnel is closed")]
    Closed,
    #[error("SSH operation timed out")]
    Timeout,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<SshError> for TransportError {
    fn from(err: SshError) -> Self {
        match err {
            SshError::Timeout => TransportError::Timeout,
            SshError::Closed => TransportError::Closed,
            SshError::Io(e) => TransportError::Io(e),
            other => TransportError::ConnectFailed(other.to_string()),
        }
    }
}
