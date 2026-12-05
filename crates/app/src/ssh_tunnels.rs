//! Runtime-side registry of the ONE shared SSH tunnel per profile (Phase 5, `Q3`).
//!
//! The tokio worker owns a [`SharedTunnelRegistry`]. Opening a tunnel is a
//! separate step (`RuntimeCommand::OpenSshTunnel`) that the UI only issues
//! after the `Q3` core emitted `StartSshHandshake`; DB connections (metadata,
//! every tab session, exports) are opened later through
//! [`TunnelRegistry::resolve`], which rewrites the profile endpoint to the
//! tunnel's automatic local forward. Every DB connection accepted on that
//! local port gets its own `direct-tcpip` channel on the shared SSH
//! connection, so `InvSingleSharedTunnelPerProfile` holds by construction.
//!
//! Fail-closed: an entry stays registered (even after its tunnel died) until
//! the profile is voluntarily disconnected, so a dropped tunnel never falls
//! back to a direct connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use db_core::driver::{ConnectionConfig, Endpoint};
use db_transport::ssh::{LocalForward, SshTunnel};

/// One live tunnel + its local forward to the profile's DB endpoint.
pub struct TunnelEntry {
    pub tunnel: Arc<SshTunnel>,
    pub forward: LocalForward,
}

impl TunnelEntry {
    pub fn is_live(&self) -> bool {
        !self.tunnel.is_closed() && !self.forward.is_closed()
    }
}

/// Profile id → live tunnel.
#[derive(Default)]
pub struct TunnelRegistry {
    entries: HashMap<String, TunnelEntry>,
}

/// Registry shared between the worker loop and spawned connect/watch tasks.
pub type SharedTunnelRegistry = Arc<Mutex<TunnelRegistry>>;

/// Lock ignoring poisoning (the map stays structurally valid).
pub fn lock_registry(registry: &SharedTunnelRegistry) -> MutexGuard<'_, TunnelRegistry> {
    registry.lock().unwrap_or_else(|p| p.into_inner())
}

/// Replace the endpoint of `config` with the tunnel's local forward.
pub fn rewrite_endpoint(mut config: ConnectionConfig, local: &Endpoint) -> ConnectionConfig {
    config.endpoint = Some(local.clone());
    config
}

impl TunnelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(
        &mut self,
        profile_id: impl Into<String>,
        entry: TunnelEntry,
    ) -> Option<TunnelEntry> {
        self.entries.insert(profile_id.into(), entry)
    }

    pub fn contains(&self, profile_id: &str) -> bool {
        self.entries.contains_key(profile_id)
    }

    pub fn get(&self, profile_id: &str) -> Option<&TunnelEntry> {
        self.entries.get(profile_id)
    }

    pub fn remove(&mut self, profile_id: &str) -> Option<TunnelEntry> {
        self.entries.remove(profile_id)
    }

    /// `true` when `profile_id` currently has an entry that is the same
    /// tunnel as `tunnel` (used by watchers to detect replacement/close).
    pub fn holds(&self, profile_id: &str, tunnel: &Arc<SshTunnel>) -> bool {
        self.entries
            .get(profile_id)
            .is_some_and(|e| Arc::ptr_eq(&e.tunnel, tunnel))
    }

    pub fn profile_ids(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn local_endpoint(&self, profile_id: &str) -> Option<Endpoint> {
        self.entries
            .get(profile_id)
            .map(|e| e.forward.local_endpoint.clone())
    }

    /// Route `config` through the profile's tunnel when one is registered.
    ///
    /// * no entry → `config` unchanged (direct profile);
    /// * live entry → endpoint rewritten to `127.0.0.1:<auto port>`;
    /// * dead entry → error (never silently connect directly).
    pub fn resolve(
        &self,
        profile_id: &str,
        config: ConnectionConfig,
    ) -> Result<ConnectionConfig, String> {
        match self.entries.get(profile_id) {
            None => Ok(config),
            Some(entry) if entry.is_live() => {
                Ok(rewrite_endpoint(config, &entry.forward.local_endpoint))
            }
            Some(_) => Err("SSH tunnel for this profile is closed; reconnect the profile".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::driver::{DbEngine, SslMode};

    fn cfg() -> ConnectionConfig {
        ConnectionConfig {
            engine: DbEngine::Postgres,
            endpoint: Some(Endpoint::new("db.internal", 5432)),
            file_path: None,
            database: "app".into(),
            username: "u".into(),
            ssl_mode: SslMode::Prefer,
            connect_timeout_ms: 5_000,
            read_only: false,
        }
    }

    #[test]
    fn rewrite_endpoint_only_touches_endpoint() {
        let local = Endpoint::new("127.0.0.1", 40123);
        let out = rewrite_endpoint(cfg(), &local);
        assert_eq!(out.endpoint, Some(local));
        assert_eq!(out.database, "app");
        assert_eq!(out.engine, DbEngine::Postgres);
    }

    #[test]
    fn resolve_without_entry_is_passthrough() {
        let reg = TunnelRegistry::new();
        assert_eq!(reg.resolve("p1", cfg()).unwrap(), cfg());
        assert!(reg.local_endpoint("p1").is_none());
    }
}
