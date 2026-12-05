//! [`SshAgentProvider`] implementations.
//!
//! * Windows (`cfg(target_os = "windows")`): [`PageantAgent`] (PuTTY Pageant),
//!   [`OpenSshPipeAgent`] (`\\.\pipe\openssh-ssh-agent`, the agent service
//!   bundled with Windows) and [`WindowsAgent`], the platform default, which
//!   prefers the OpenSSH pipe and falls back to Pageant.
//! * Everything else: [`UnixSocketAgent`] (`SSH_AUTH_SOCK`), unavailable when
//!   the variable is unset or the socket is missing.
//!
//! Windows-only code compiles out on Linux (and vice versa), so `cargo check`
//! on Linux never needs the Windows API crates.

use std::sync::Arc;

use db_core::driver::BoxFuture;

use super::{SharedAgentProvider, SshAgentClient, SshAgentProvider, SshError};

/// Agent that is never available (used when no platform agent exists, and
/// handy in tests).
#[derive(Debug, Default)]
pub struct UnavailableAgent;

impl SshAgentProvider for UnavailableAgent {
    fn label(&self) -> &'static str {
        "unavailable"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        Box::pin(async { Err(SshError::Agent("no SSH agent is available".into())) })
    }
}

fn agent_err(context: &str, err: impl std::fmt::Display) -> SshError {
    SshError::Agent(format!("{context}: {err}"))
}

// =============================================================================
// Unix (`SSH_AUTH_SOCK`)
// =============================================================================

/// OpenSSH agent over a unix-domain socket.
#[cfg(not(target_os = "windows"))]
#[derive(Debug, Clone, Default)]
pub struct UnixSocketAgent {
    /// Explicit socket path; `None` = read `SSH_AUTH_SOCK` on every use.
    pub socket_path: Option<std::path::PathBuf>,
}

#[cfg(not(target_os = "windows"))]
impl UnixSocketAgent {
    /// Agent at `SSH_AUTH_SOCK`.
    pub fn from_env() -> Self {
        Self { socket_path: None }
    }

    /// Agent at an explicit socket path.
    pub fn at(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            socket_path: Some(path.into()),
        }
    }

    fn resolve(&self) -> Option<std::path::PathBuf> {
        self.socket_path.clone().or_else(|| {
            std::env::var_os("SSH_AUTH_SOCK")
                .filter(|v| !v.is_empty())
                .map(Into::into)
        })
    }
}

#[cfg(not(target_os = "windows"))]
impl SshAgentProvider for UnixSocketAgent {
    fn label(&self) -> &'static str {
        "ssh-agent"
    }

    fn is_available(&self) -> bool {
        self.resolve().is_some_and(|p| p.exists())
    }

    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        Box::pin(async move {
            #[cfg(unix)]
            {
                let path = self
                    .resolve()
                    .ok_or_else(|| SshError::Agent("SSH_AUTH_SOCK is not set".into()))?;
                let stream = tokio::net::UnixStream::connect(&path)
                    .await
                    .map_err(|e| agent_err("cannot connect to ssh-agent socket", e))?;
                Ok(SshAgentClient::connect(Box::new(stream)))
            }
            #[cfg(not(unix))]
            {
                Err(SshError::Agent(
                    "unix-socket SSH agent is not supported on this platform".into(),
                ))
            }
        })
    }
}

// =============================================================================
// Windows (Pageant + OpenSSH named pipe)
// =============================================================================

/// Named pipe of the OpenSSH agent service shipped with Windows.
#[cfg(target_os = "windows")]
pub const OPENSSH_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// PuTTY Pageant.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, Default)]
pub struct PageantAgent;

#[cfg(target_os = "windows")]
impl SshAgentProvider for PageantAgent {
    fn label(&self) -> &'static str {
        "pageant"
    }

    fn is_available(&self) -> bool {
        pageant::wmmessage::is_pageant_running()
    }

    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        Box::pin(async {
            let stream = pageant::PageantStream::new()
                .await
                .map_err(|e| agent_err("cannot connect to Pageant", e))?;
            Ok(SshAgentClient::connect(Box::new(stream)))
        })
    }
}

/// Windows OpenSSH agent service (`\\.\pipe\openssh-ssh-agent`).
#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
pub struct OpenSshPipeAgent {
    pub pipe: String,
}

#[cfg(target_os = "windows")]
impl Default for OpenSshPipeAgent {
    fn default() -> Self {
        Self {
            pipe: OPENSSH_AGENT_PIPE.to_owned(),
        }
    }
}

#[cfg(target_os = "windows")]
impl SshAgentProvider for OpenSshPipeAgent {
    fn label(&self) -> &'static str {
        "openssh-agent"
    }

    fn is_available(&self) -> bool {
        std::path::Path::new(&self.pipe).exists()
    }

    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        Box::pin(async move {
            let client = tokio::net::windows::named_pipe::ClientOptions::new()
                .open(&self.pipe)
                .map_err(|e| agent_err("cannot open OpenSSH agent pipe", e))?;
            Ok(SshAgentClient::connect(Box::new(client)))
        })
    }
}

/// Platform default on Windows: OpenSSH agent pipe if running, else Pageant.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Default)]
pub struct WindowsAgent {
    pub openssh: OpenSshPipeAgent,
    pub pageant: PageantAgent,
}

#[cfg(target_os = "windows")]
impl SshAgentProvider for WindowsAgent {
    fn label(&self) -> &'static str {
        if self.openssh.is_available() {
            self.openssh.label()
        } else if self.pageant.is_available() {
            self.pageant.label()
        } else {
            "windows-agent"
        }
    }

    fn is_available(&self) -> bool {
        self.openssh.is_available() || self.pageant.is_available()
    }

    fn connect(&self) -> BoxFuture<'_, Result<SshAgentClient, SshError>> {
        Box::pin(async move {
            if self.openssh.is_available() {
                match self.openssh.connect().await {
                    Ok(client) => return Ok(client),
                    Err(e) if !self.pageant.is_available() => return Err(e),
                    Err(_) => {}
                }
            }
            if self.pageant.is_available() {
                return self.pageant.connect().await;
            }
            Err(SshError::Agent(
                "neither the Windows OpenSSH agent nor Pageant is running".into(),
            ))
        })
    }
}

/// Platform default agent provider (Windows: OpenSSH pipe then Pageant;
/// elsewhere: `SSH_AUTH_SOCK`).
pub fn default_agent_provider() -> SharedAgentProvider {
    #[cfg(target_os = "windows")]
    {
        Arc::new(WindowsAgent::default())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(UnixSocketAgent::from_env())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unavailable_agent_reports_and_fails() {
        let agent = UnavailableAgent;
        assert!(!agent.is_available());
        assert!(matches!(agent.connect().await, Err(SshError::Agent(_))));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn unix_agent_missing_socket_is_unavailable() {
        let agent = UnixSocketAgent::at("/nonexistent/invoke-db-agent.sock");
        assert_eq!(agent.label(), "ssh-agent");
        assert!(!agent.is_available());
        assert!(matches!(agent.connect().await, Err(SshError::Agent(_))));
    }

    #[test]
    fn default_provider_has_label() {
        let agent = default_agent_provider();
        assert!(!agent.label().is_empty());
    }
}
