//! `.sql` file I/O helpers and app-state `file_path -> connection_id` persistence.
//!
//! PRD invariant:
//! - The mapping from a `.sql` file path to its bound connection profile ID is
//!   stored EXCLUSIVELY in application state (`sql_file_bindings.json` alongside
//!   `profiles.json`) and is NEVER written into the `.sql` file itself.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// App-state map from normalized canonical `.sql` file paths to connection profile IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SqlFileBindings {
    pub bindings: BTreeMap<String, String>,
}

impl SqlFileBindings {
    /// Create an empty bindings map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up the bound `profile_id` for `path`, if any.
    pub fn get(&self, path: &Path) -> Option<&str> {
        let key = normalize_sql_path(path);
        self.bindings.get(&key).map(String::as_str)
    }

    /// Record or update `path -> profile_id`.
    ///
    /// Returns `true` if the mapping was added or changed.
    pub fn set(&mut self, path: &Path, profile_id: impl Into<String>) -> bool {
        let key = normalize_sql_path(path);
        let profile_id = profile_id.into();
        if self.bindings.get(&key) == Some(&profile_id) {
            return false;
        }
        self.bindings.insert(key, profile_id);
        true
    }

    /// Remove any binding for `path`.
    pub fn remove(&mut self, path: &Path) -> Option<String> {
        let key = normalize_sql_path(path);
        self.bindings.remove(&key)
    }

    /// Number of stored file bindings.
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// `true` when no file bindings are recorded.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Read-only view of all normalized path -> profile ID entries.
    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.bindings
    }
}

/// Errors returned by [`SqlFileBindingStore`].
#[derive(Debug, Error)]
pub enum SqlFileBindingError {
    #[error("SQL file bindings I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("SQL file bindings JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// JSON file store for [`SqlFileBindings`] (`sql_file_bindings.json` alongside `profiles.json`).
#[derive(Debug, Clone)]
pub struct SqlFileBindingStore {
    path: PathBuf,
}

impl SqlFileBindingStore {
    /// Create a store targeting a specific JSON file path (ideal for tests).
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// Create a store targeting the platform default config location.
    pub fn with_default_path() -> Self {
        Self::with_path(Self::default_path())
    }

    /// Platform config path (`sql_file_bindings.json` alongside `profiles.json`).
    pub fn default_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Ok(appdata) = std::env::var("APPDATA")
                && !appdata.trim().is_empty()
            {
                return PathBuf::from(appdata)
                    .join("invoke-db")
                    .join("sql_file_bindings.json");
            }
            PathBuf::from(".invoke-db").join("sql_file_bindings.json")
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
                && !xdg.trim().is_empty()
            {
                return PathBuf::from(xdg)
                    .join("invoke-db")
                    .join("sql_file_bindings.json");
            }
            if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                return PathBuf::from(home)
                    .join(".config")
                    .join("invoke-db")
                    .join("sql_file_bindings.json");
            }
            PathBuf::from(".invoke-db").join("sql_file_bindings.json")
        }
    }

    /// Underlying JSON store path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load bindings from disk. Returns an empty [`SqlFileBindings`] if the file does not exist yet.
    pub fn load(&self) -> Result<SqlFileBindings, SqlFileBindingError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(SqlFileBindings::new());
                }
                Ok(serde_json::from_str(&raw)?)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SqlFileBindings::new()),
            Err(err) => Err(SqlFileBindingError::Io(err)),
        }
    }

    /// Persist bindings as formatted JSON, creating parent directories if missing.
    pub fn save(&self, bindings: &SqlFileBindings) -> Result<(), SqlFileBindingError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(bindings)?;
        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, json.as_bytes())?;
        if fs::rename(&tmp_path, &self.path).is_err() {
            fs::write(&self.path, json.as_bytes())?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

/// Normalize a `.sql` file path into a deterministic canonical string key.
///
/// Uses `fs::canonicalize` when the file exists on disk, falling back to lexical
/// normalization when the path does not yet exist.
pub fn normalize_sql_path(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path));
    let mut text = resolved.to_string_lossy().into_owned();

    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        text = format!("//{stripped}");
    } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
        text = stripped.to_string();
    }

    #[cfg(target_os = "windows")]
    {
        text = text.replace('\\', "/").to_ascii_lowercase();
    }

    text
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Read a `.sql` file from disk verbatim.
pub fn read_sql_file(path: &Path) -> io::Result<String> {
    fs::read_to_string(path)
}

/// Write `content` verbatim to a `.sql` file.
///
/// PRD invariant: NEVER injects connection IDs, comments, or metadata headers into the file.
pub fn write_sql_file(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_dir_for_test(tag: &str) -> PathBuf {
        let seq = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-file-bindings-{tag}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bindings_store_roundtrip_and_sql_file_never_contains_connection_metadata() {
        let dir = temp_dir_for_test("roundtrip");
        let store_path = dir.join("sql_file_bindings.json");
        let sql_path = dir.join("queries").join("daily_report.sql");

        let store = SqlFileBindingStore::with_path(store_path.clone());
        assert!(store.load().unwrap().is_empty());

        let sql_content = "SELECT id, email\nFROM users\nWHERE active = true;\n";
        write_sql_file(&sql_path, sql_content).unwrap();

        let mut bindings = SqlFileBindings::new();
        assert!(bindings.set(&sql_path, "pg-prod-ro"));
        // Setting identical mapping is a no-op returning false.
        assert!(!bindings.set(&sql_path, "pg-prod-ro"));
        store.save(&bindings).unwrap();

        // Reload from disk and verify via equivalent non-canonical path (`queries/../queries/...`).
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        let alt_path = dir
            .join("queries")
            .join("..")
            .join("queries")
            .join("daily_report.sql");
        assert_eq!(loaded.get(&alt_path), Some("pg-prod-ro"));

        // PRD invariant: `.sql` file contains ONLY exact user SQL, zero connection metadata.
        let disk_sql = read_sql_file(&sql_path).unwrap();
        assert_eq!(disk_sql, sql_content);
        assert!(!disk_sql.contains("pg-prod-ro"));
        assert!(!disk_sql.contains("profile_id"));
        assert!(!disk_sql.contains("connection_id"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_sits_alongside_profiles_json() {
        let default = SqlFileBindingStore::default_path();
        assert_eq!(
            default.file_name().and_then(|s| s.to_str()),
            Some("sql_file_bindings.json")
        );
        let profiles_default = crate::profiles::ProfileStore::default_path();
        assert_eq!(default.parent(), profiles_default.parent());
    }
}
