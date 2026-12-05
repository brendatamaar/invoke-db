//! Connection profile persistence, password policy, and `Q3` Sans-I/O profile runtime state.
//!
//! Security invariants (PRD):
//! - [`ConnectionProfile`] NEVER stores passwords or SSH passphrases.
//! - [`ProfileStore`] is NEVER called synchronously before the first GPUI frame is painted.
//! - [`ProfileRuntimeState`] drives `db_core::connection::step` (`Q3`) so startup never
//!   auto-connects and `reported_active_count` always matches
//!   `active_session_ids.len() + metadata_conn_open as usize`.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::connection::{
    ProfileCore, ProfileEffect, ProfileInput, ProfileState, SessionId, TransportKind, step,
};
use db_core::driver::{ConnectionConfig, DbEngine, Endpoint, SslMode};
use db_core::schema::SchemaCache;
use gpui::SharedString;
use serde::{Deserialize, Serialize};
use thiserror::Error;

static NEXT_PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Per-profile password handling policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PasswordPolicy {
    /// Save the password in the OS Credential Manager (`WinCredStore` on Windows).
    #[default]
    Save,
    /// Prompt the user for the password on every connect and never persist it.
    AlwaysAsk,
}

impl PasswordPolicy {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Save => "Save in Credential Manager",
            Self::AlwaysAsk => "Always Ask",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Save => Self::AlwaysAsk,
            Self::AlwaysAsk => Self::Save,
        }
    }
}

/// Serializable connection profile persisted in `profiles.json`.
///
/// Security invariant: this struct intentionally holds NO password field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub config: ConnectionConfig,
    #[serde(default)]
    pub password_policy: PasswordPolicy,
    #[serde(default = "default_transport_kind")]
    pub transport_kind: TransportKind,
}

const fn default_transport_kind() -> TransportKind {
    TransportKind::Direct
}

impl ConnectionProfile {
    /// Construct a new direct PostgreSQL connection profile.
    #[allow(clippy::too_many_arguments)]
    pub fn new_postgres(
        id: impl Into<String>,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        database: impl Into<String>,
        username: impl Into<String>,
        ssl_mode: SslMode,
        password_policy: PasswordPolicy,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            config: ConnectionConfig {
                engine: DbEngine::Postgres,
                endpoint: Some(Endpoint::new(host, port)),
                file_path: None,
                database: database.into(),
                username: username.into(),
                ssl_mode,
                connect_timeout_ms: 10_000,
                read_only: false,
            },
            password_policy,
            transport_kind: TransportKind::Direct,
        }
    }

    /// Construct a new direct MySQL connection profile.
    #[allow(clippy::too_many_arguments)]
    pub fn new_mysql(
        id: impl Into<String>,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        database: impl Into<String>,
        username: impl Into<String>,
        ssl_mode: SslMode,
        password_policy: PasswordPolicy,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            config: ConnectionConfig {
                engine: DbEngine::MySql,
                endpoint: Some(Endpoint::new(host, port)),
                file_path: None,
                database: database.into(),
                username: username.into(),
                ssl_mode,
                connect_timeout_ms: 10_000,
                read_only: false,
            },
            password_policy,
            transport_kind: TransportKind::Direct,
        }
    }

    /// Construct a new local SQLite connection profile.
    pub fn new_sqlite(
        id: impl Into<String>,
        name: impl Into<String>,
        file_path: impl Into<String>,
        read_only: bool,
    ) -> Self {
        let file_path = file_path.into();
        let database = if file_path == ":memory:" {
            "main".to_string()
        } else {
            Path::new(&file_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("main")
                .to_string()
        };
        Self {
            id: id.into(),
            name: name.into(),
            config: ConnectionConfig {
                engine: DbEngine::Sqlite,
                endpoint: None,
                file_path: Some(file_path),
                database,
                username: String::new(),
                ssl_mode: SslMode::Disable,
                connect_timeout_ms: 5_000,
                read_only,
            },
            password_policy: PasswordPolicy::AlwaysAsk,
            transport_kind: TransportKind::Direct,
        }
    }

    /// Compact host:port/database summary for list rows.
    pub fn endpoint_display(&self) -> String {
        match (&self.config.endpoint, &self.config.file_path) {
            (Some(ep), _) => {
                if self.config.database.is_empty() {
                    ep.to_string()
                } else {
                    format!("{ep}/{}", self.config.database)
                }
            }
            (None, Some(path)) => path.clone(),
            (None, None) => self.config.database.clone(),
        }
    }
}

/// Generate a unique, URL/filename-safe profile identifier without extra dependencies.
pub fn generate_profile_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = NEXT_PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("pg-{millis:x}-{seq:x}")
}

/// Errors returned by [`ProfileStore`].
#[derive(Debug, Error)]
pub enum ProfileStoreError {
    #[error("profile I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("profile JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// JSON file store for connection profiles (`profiles.json`).
///
/// Must only be invoked off the main thread (inside `runtime.rs`) AFTER first paint.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    path: PathBuf,
}

impl ProfileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn with_default_path() -> Self {
        Self::new(Self::default_path())
    }

    pub fn default_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Ok(appdata) = std::env::var("APPDATA")
                && !appdata.trim().is_empty()
            {
                return PathBuf::from(appdata)
                    .join("invoke-db")
                    .join("profiles.json");
            }
            PathBuf::from(".invoke-db").join("profiles.json")
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
                && !xdg.trim().is_empty()
            {
                return PathBuf::from(xdg).join("invoke-db").join("profiles.json");
            }
            if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                return PathBuf::from(home)
                    .join(".config")
                    .join("invoke-db")
                    .join("profiles.json");
            }
            PathBuf::from(".invoke-db").join("profiles.json")
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load profiles from disk. Returns an empty `Vec` if the file does not exist yet.
    pub fn load(&self) -> Result<Vec<ConnectionProfile>, ProfileStoreError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(Vec::new());
                }
                Ok(serde_json::from_str(&raw)?)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(ProfileStoreError::Io(err)),
        }
    }

    /// Persist profiles as formatted JSON, creating parent directories if missing.
    pub fn save(&self, profiles: &[ConnectionProfile]) -> Result<(), ProfileStoreError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(profiles)?;
        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, json.as_bytes())?;
        if fs::rename(&tmp_path, &self.path).is_err() {
            // Fallback on filesystems where rename over existing file can fail.
            fs::write(&self.path, json.as_bytes())?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

/// Live per-profile UI + `Q3` Sans-I/O state machine + indexed `SchemaCache`.
#[derive(Debug, Clone)]
pub struct ProfileRuntimeState {
    pub profile: ConnectionProfile,
    pub core: ProfileCore,
    pub schema_cache: SchemaCache,
    pub expanded_nodes: HashSet<SharedString>,
    pub loaded_schemas: HashSet<String>,
    pub loading_schemas: HashSet<String>,
    pub last_error: Option<String>,
    pub connecting: bool,
}

impl ProfileRuntimeState {
    /// Construct a disconnected profile runtime state (`Q3` initial state).
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            core: ProfileCore::initial(),
            schema_cache: SchemaCache::new(),
            expanded_nodes: HashSet::new(),
            loaded_schemas: HashSet::new(),
            loading_schemas: HashSet::new(),
            last_error: None,
            connecting: false,
        }
    }

    /// Advance the `Q3` state machine via the pure `db_core::connection::step` function.
    pub fn step(&mut self, input: ProfileInput) -> Vec<ProfileEffect> {
        let (next, effects) = step(&self.core, input);
        self.core = next;
        effects
    }

    /// Signal first-frame boot (`Q3` `AppStart`). Never opens any network connection.
    pub fn on_app_start(&mut self) -> Vec<ProfileEffect> {
        self.step(ProfileInput::AppStart)
    }

    /// Begin connecting this profile using its configured [`TransportKind`].
    pub fn connect(&mut self) -> Vec<ProfileEffect> {
        self.step(ProfileInput::ConnectProfile(self.profile.transport_kind))
    }

    /// Open the dedicated metadata connection for the Schema Browser.
    pub fn open_metadata_conn(&mut self) -> Vec<ProfileEffect> {
        self.step(ProfileInput::OpenMetadataConn)
    }

    /// Register a new per-tab SQL session on this profile.
    pub fn open_tab_session(&mut self, sid: SessionId) -> Vec<ProfileEffect> {
        self.step(ProfileInput::OpenTabSession(sid))
    }

    /// Close an existing per-tab SQL session on this profile.
    pub fn close_tab_session(&mut self, sid: SessionId) -> Vec<ProfileEffect> {
        self.step(ProfileInput::CloseTabSession(sid))
    }

    /// Request a voluntary disconnect. Refused with `RejectDisconnect(n)` if tab sessions remain.
    pub fn request_disconnect(&mut self) -> Vec<ProfileEffect> {
        self.step(ProfileInput::RequestDisconnectProfile)
    }

    /// Complete teardown after the runtime confirms the metadata connection has closed.
    pub fn teardown_complete(&mut self) -> Vec<ProfileEffect> {
        self.step(ProfileInput::TeardownComplete)
    }

    /// Current active connection count (`active_session_ids.len() + metadata_conn_open`).
    pub fn active_connection_count(&self) -> usize {
        self.core.reported_active_count
    }

    /// Whether the profile is currently in `ProfileState::Connected`.
    pub fn is_connected(&self) -> bool {
        self.core.profile_state == ProfileState::Connected
    }

    /// Clear cached catalog metadata and UI expansion state (used on disconnect/reconnect).
    pub fn reset_metadata_state(&mut self) {
        self.schema_cache.clear();
        self.expanded_nodes.clear();
        self.loaded_schemas.clear();
        self.loading_schemas.clear();
        self.connecting = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::connection::ConnOwner;

    fn temp_profiles_path(tag: &str) -> PathBuf {
        let unique = format!(
            "invoke-db-profiles-{tag}-{}-{}.json",
            std::process::id(),
            generate_profile_id()
        );
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn profile_store_roundtrip_and_never_contains_passwords() {
        let path = temp_profiles_path("roundtrip");
        let store = ProfileStore::new(&path);

        // Missing file loads cleanly as empty Vec.
        assert!(store.load().unwrap().is_empty());

        let profiles = vec![
            ConnectionProfile::new_postgres(
                "prod-ro",
                "Production Replica",
                "db.internal.example",
                5432,
                "orders",
                "readonly_user",
                SslMode::Require,
                PasswordPolicy::AlwaysAsk,
            ),
            ConnectionProfile::new_postgres(
                "local-dev",
                "Local Postgres",
                "127.0.0.1",
                5432,
                "postgres",
                "postgres",
                SslMode::Prefer,
                PasswordPolicy::Save,
            ),
        ];

        store.save(&profiles).unwrap();
        let raw_json = fs::read_to_string(&path).unwrap();

        // Security invariant: serialized JSON must never contain a password field.
        assert!(!raw_json.contains("\"password\""));
        assert!(raw_json.contains("password_policy"));

        let loaded = store.load().unwrap();
        assert_eq!(loaded, profiles);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn q3_profile_lifecycle_enforces_invariants() {
        let profile = ConnectionProfile::new_postgres(
            "pg-1",
            "Local PG",
            "localhost",
            5432,
            "postgres",
            "postgres",
            SslMode::Prefer,
            PasswordPolicy::Save,
        );
        let mut rt = ProfileRuntimeState::new(profile);

        // AppStart must never auto-connect.
        assert!(rt.on_app_start().is_empty());
        assert_eq!(rt.core.profile_state, ProfileState::Disconnected);
        assert_eq!(rt.active_connection_count(), 0);
        assert!(!rt.core.metadata_conn_open);

        // ConnectProfile(Direct) transitions to Connected, then OpenMetadataConn bumps count to 1.
        assert!(rt.connect().is_empty());
        assert_eq!(rt.core.profile_state, ProfileState::Connected);
        assert_eq!(rt.active_connection_count(), 0);

        let meta_effects = rt.open_metadata_conn();
        assert_eq!(
            meta_effects,
            vec![
                ProfileEffect::OpenDbConnection(ConnOwner::MetadataConn),
                ProfileEffect::ReportActiveCount(1),
            ]
        );
        assert_eq!(rt.active_connection_count(), 1);

        // Opening two tab sessions raises active count to 3 (1 metadata + 2 tab sessions).
        assert_eq!(
            rt.open_tab_session(SessionId(1)),
            vec![
                ProfileEffect::OpenDbConnection(ConnOwner::SessionConn(SessionId(1))),
                ProfileEffect::ReportActiveCount(2),
            ]
        );
        assert_eq!(
            rt.open_tab_session(SessionId(2)),
            vec![
                ProfileEffect::OpenDbConnection(ConnOwner::SessionConn(SessionId(2))),
                ProfileEffect::ReportActiveCount(3),
            ]
        );
        assert_eq!(rt.active_connection_count(), 3);

        // RequestDisconnectProfile must be rejected while 2 tab sessions remain open.
        assert_eq!(
            rt.request_disconnect(),
            vec![ProfileEffect::RejectDisconnect(2)]
        );
        assert_eq!(rt.core.profile_state, ProfileState::Connected);
        assert_eq!(rt.active_connection_count(), 3);

        // Close both tab sessions -> active count drops to 1 (metadata conn only).
        assert_eq!(
            rt.close_tab_session(SessionId(1)),
            vec![
                ProfileEffect::CloseDbConnection(ConnOwner::SessionConn(SessionId(1))),
                ProfileEffect::ReportActiveCount(2),
            ]
        );
        assert_eq!(
            rt.close_tab_session(SessionId(2)),
            vec![
                ProfileEffect::CloseDbConnection(ConnOwner::SessionConn(SessionId(2))),
                ProfileEffect::ReportActiveCount(1),
            ]
        );
        assert_eq!(rt.active_connection_count(), 1);

        // Disconnect now succeeds: closes metadata conn, count -> 0, then TeardownComplete -> Disconnected.
        assert_eq!(
            rt.request_disconnect(),
            vec![
                ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn),
                ProfileEffect::ReportActiveCount(0),
            ]
        );
        assert_eq!(rt.core.profile_state, ProfileState::Closing);
        assert_eq!(rt.active_connection_count(), 0);

        assert!(rt.teardown_complete().is_empty());
        assert_eq!(rt.core.profile_state, ProfileState::Disconnected);
        assert_eq!(rt.active_connection_count(), 0);
    }
}
