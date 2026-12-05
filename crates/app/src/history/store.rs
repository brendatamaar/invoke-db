//! Searchable per-connection Query History with privacy-by-default parameter stripping
//! and off-main-thread JSON persistence (`query_history.json`).
//!
//! PRD invariants:
//! - Query history is recorded per connection profile and is searchable.
//! - Storing parameter values is toggleable per connection and defaults to **OFF (`false`)**;
//!   when OFF, `parameter_values` is ALWAYS stripped to `None` before recording.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default upper bound on retained history entries (newest first).
pub const MAX_HISTORY_ENTRIES: usize = 2000;

const fn default_max_entries() -> usize {
    MAX_HISTORY_ENTRIES
}

const fn default_next_id() -> u64 {
    1
}

/// One recorded SQL execution belonging to a specific connection profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryHistoryEntry {
    pub id: u64,
    pub profile_id: String,
    pub sql: String,
    /// Bound parameter values. ALWAYS `None` unless `save_param_values[profile_id] == true`
    /// at the time the query was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameter_values: Option<BTreeMap<String, Option<String>>>,
    pub executed_at_epoch_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_rows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Bounded, searchable per-connection query history.
///
/// Entries are maintained newest-first up to `max_entries` (default [`MAX_HISTORY_ENTRIES`]).
/// Per-connection parameter saving (`save_param_values`) defaults to `false` (OFF).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryHistory {
    /// Per-connection toggle controlling whether parameter values are stored.
    /// Absent keys default to `false` (OFF).
    #[serde(default)]
    pub save_param_values: BTreeMap<String, bool>,
    /// Recorded entries ordered newest-first.
    #[serde(default)]
    entries: Vec<QueryHistoryEntry>,
    /// Next monotonic entry identifier.
    #[serde(default = "default_next_id")]
    next_id: u64,
    /// Maximum retained entries (not serialized; defaults to [`MAX_HISTORY_ENTRIES`]).
    #[serde(skip, default = "default_max_entries")]
    max_entries: usize,
}

impl Default for QueryHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryHistory {
    /// Create an empty query history bounded by [`MAX_HISTORY_ENTRIES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_entries(MAX_HISTORY_ENTRIES)
    }

    /// Create an empty query history with a custom entry cap (minimum 1).
    #[must_use]
    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            save_param_values: BTreeMap::new(),
            entries: Vec::new(),
            next_id: 1,
            max_entries: max_entries.max(1),
        }
    }

    /// Whether saving parameter values is enabled for `profile_id` (defaults to `false`).
    #[must_use]
    pub fn should_save_params(&self, profile_id: &str) -> bool {
        self.save_param_values
            .get(profile_id)
            .copied()
            .unwrap_or(false)
    }

    /// Explicitly enable or disable parameter value storage for `profile_id`.
    pub fn set_save_params(&mut self, profile_id: impl Into<String>, enabled: bool) {
        self.save_param_values.insert(profile_id.into(), enabled);
    }

    /// Toggle parameter value storage for `profile_id`, returning the new setting.
    pub fn toggle_save_params(&mut self, profile_id: impl Into<String>) -> bool {
        let profile_id = profile_id.into();
        let next = !self.should_save_params(&profile_id);
        self.save_param_values.insert(profile_id, next);
        next
    }

    /// Record a query execution for `profile_id` (inserted newest-first).
    ///
    /// Security / PRD invariant: `raw_params` is ALWAYS stripped to `None` when
    /// `!self.should_save_params(&profile_id)`.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        profile_id: impl Into<String>,
        sql: impl Into<String>,
        raw_params: Option<BTreeMap<String, Option<String>>>,
        elapsed_ms: Option<f64>,
        row_count: Option<usize>,
        affected_rows: Option<u64>,
        error: Option<String>,
    ) -> &QueryHistoryEntry {
        let profile_id = profile_id.into();
        let parameter_values = if self.should_save_params(&profile_id) {
            raw_params
        } else {
            None
        };

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let entry = QueryHistoryEntry {
            id,
            profile_id,
            sql: sql.into(),
            parameter_values,
            executed_at_epoch_ms: current_epoch_ms(),
            elapsed_ms,
            row_count,
            affected_rows,
            error,
        };

        self.entries.insert(0, entry);
        self.enforce_bounds();
        &self.entries[0]
    }

    /// Case-insensitive substring search scoped to `profile_id`, ordered newest-first.
    ///
    /// Matches against `entry.sql` and (when present) `entry.error`. An empty or
    /// whitespace-only `query` returns all entries for `profile_id`.
    #[must_use]
    pub fn search(&self, profile_id: &str, query: &str) -> Vec<&QueryHistoryEntry> {
        let needle = query.trim().to_lowercase();
        self.entries
            .iter()
            .filter(|entry| entry.profile_id == profile_id)
            .filter(|entry| {
                if needle.is_empty() {
                    return true;
                }
                entry.sql.to_lowercase().contains(&needle)
                    || entry
                        .error
                        .as_deref()
                        .is_some_and(|err| err.to_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Remove all recorded entries belonging to `profile_id` while preserving
    /// its `save_param_values` preference and other profiles' history.
    pub fn clear_profile(&mut self, profile_id: &str) {
        self.entries.retain(|entry| entry.profile_id != profile_id);
    }

    /// Read-only slice of all retained entries (newest first).
    #[must_use]
    pub fn entries(&self) -> &[QueryHistoryEntry] {
        &self.entries
    }

    /// Number of entries currently stored for `profile_id`.
    #[must_use]
    pub fn count_for_profile(&self, profile_id: &str) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.profile_id == profile_id)
            .count()
    }

    /// Total number of retained entries across all profiles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when no history entries are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Configured entry limit.
    #[must_use]
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    fn enforce_bounds(&mut self) {
        let cap = self.max_entries.max(1);
        if self.entries.len() > cap {
            self.entries.truncate(cap);
        }
    }

    fn normalize_after_load(&mut self) {
        if self.max_entries == 0 {
            self.max_entries = MAX_HISTORY_ENTRIES;
        }
        self.enforce_bounds();
        let max_id = self.entries.iter().map(|e| e.id).max().unwrap_or(0);
        if self.next_id <= max_id {
            self.next_id = max_id.saturating_add(1);
        }
        if self.next_id == 0 {
            self.next_id = 1;
        }
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Errors returned by [`QueryHistoryStore`].
#[derive(Debug, Error)]
pub enum QueryHistoryStoreError {
    #[error("query history I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("query history JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// JSON file store for [`QueryHistory`] (`query_history.json` alongside `profiles.json`).
///
/// Designed to be invoked off the GPUI main thread (e.g. inside the Tokio runtime thread).
#[derive(Debug, Clone)]
pub struct QueryHistoryStore {
    path: PathBuf,
}

impl QueryHistoryStore {
    /// Create a store targeting a specific JSON file path (ideal for tests).
    #[must_use]
    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// Create a store targeting the platform default config location.
    #[must_use]
    pub fn with_default_path() -> Self {
        Self::with_path(Self::default_path())
    }

    /// Platform config path (`query_history.json` alongside `profiles.json`).
    #[must_use]
    pub fn default_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Ok(appdata) = std::env::var("APPDATA")
                && !appdata.trim().is_empty()
            {
                return PathBuf::from(appdata)
                    .join("invoke-db")
                    .join("query_history.json");
            }
            PathBuf::from(".invoke-db").join("query_history.json")
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
                && !xdg.trim().is_empty()
            {
                return PathBuf::from(xdg)
                    .join("invoke-db")
                    .join("query_history.json");
            }
            if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                return PathBuf::from(home)
                    .join(".config")
                    .join("invoke-db")
                    .join("query_history.json");
            }
            PathBuf::from(".invoke-db").join("query_history.json")
        }
    }

    /// Underlying JSON file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load query history from disk. Returns an empty [`QueryHistory`] if missing or empty.
    pub fn load(&self) -> Result<QueryHistory, QueryHistoryStoreError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(QueryHistory::new());
                }
                let mut history: QueryHistory = serde_json::from_str(&raw)?;
                history.normalize_after_load();
                Ok(history)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(QueryHistory::new()),
            Err(err) => Err(QueryHistoryStoreError::Io(err)),
        }
    }

    /// Persist query history as formatted JSON, creating parent directories if missing.
    pub fn save(&self, history: &QueryHistory) -> Result<(), QueryHistoryStoreError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(history)?;
        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, json.as_bytes())?;
        if fs::rename(&tmp_path, &self.path).is_err() {
            fs::write(&self.path, json.as_bytes())?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_history_path(tag: &str) -> PathBuf {
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "invoke-db-query-history-{tag}-{}-{seq}.json",
            std::process::id()
        ))
    }

    fn sample_params() -> BTreeMap<String, Option<String>> {
        BTreeMap::from([
            ("email".to_string(), Some("alice@example.com".to_string())),
            ("deleted_at".to_string(), None),
        ])
    }

    #[test]
    fn save_params_defaults_off_and_strips_parameters_per_profile() {
        let mut history = QueryHistory::new();
        assert!(!history.should_save_params("pg-prod"));
        assert!(!history.should_save_params("pg-dev"));

        // Default OFF -> parameters MUST be stripped to None.
        let e1 = history.record(
            "pg-prod",
            "SELECT * FROM users WHERE email = :email",
            Some(sample_params()),
            Some(12.5),
            Some(1),
            None,
            None,
        );
        assert_eq!(e1.parameter_values, None);

        // Enable toggle for pg-dev ONLY.
        assert!(history.toggle_save_params("pg-dev"));
        assert!(history.should_save_params("pg-dev"));
        assert!(!history.should_save_params("pg-prod"));

        let e2 = history.record(
            "pg-dev",
            "SELECT * FROM users WHERE email = :email",
            Some(sample_params()),
            Some(4.2),
            Some(1),
            None,
            None,
        );
        assert_eq!(e2.parameter_values, Some(sample_params()));

        // pg-prod must STILL strip parameters.
        let e3 = history.record(
            "pg-prod",
            "UPDATE users SET active = false WHERE email = :email",
            Some(sample_params()),
            Some(8.0),
            None,
            Some(1),
            None,
        );
        assert_eq!(e3.parameter_values, None);

        // Turning pg-dev back OFF strips subsequent entries.
        history.set_save_params("pg-dev", false);
        assert!(!history.should_save_params("pg-dev"));
        let e4 = history.record(
            "pg-dev",
            "DELETE FROM tokens WHERE email = :email",
            Some(sample_params()),
            Some(3.1),
            None,
            Some(2),
            None,
        );
        assert_eq!(e4.parameter_values, None);
    }

    #[test]
    fn search_is_case_insensitive_scoped_per_profile_and_newest_first() {
        let mut history = QueryHistory::new();

        history.record(
            "pg-a",
            "SELECT id FROM orders WHERE status = 'pending'",
            None,
            Some(10.0),
            Some(5),
            None,
            None,
        );
        history.record(
            "pg-b",
            "SELECT id FROM orders WHERE status = 'shipped'",
            None,
            Some(7.0),
            Some(3),
            None,
            None,
        );
        history.record(
            "pg-a",
            "SELECT count(*) FROM invoices",
            None,
            Some(2.5),
            None,
            None,
            Some("permission denied for table invoices".to_string()),
        );
        history.record(
            "pg-a",
            "UPDATE ORDERS SET status = 'done' WHERE id = 42",
            None,
            Some(6.0),
            None,
            Some(1),
            None,
        );

        // Empty query returns all pg-a entries newest-first, never leaking pg-b.
        let all_a = history.search("pg-a", "   ");
        assert_eq!(all_a.len(), 3);
        assert!(all_a[0].sql.starts_with("UPDATE ORDERS"));
        assert!(all_a[1].sql.starts_with("SELECT count(*)"));
        assert!(all_a[2].sql.starts_with("SELECT id FROM orders"));

        // Case-insensitive SQL match scoped to pg-a.
        let orders_a = history.search("pg-a", "OrDeRs");
        assert_eq!(orders_a.len(), 2);
        assert_eq!(orders_a[0].id, all_a[0].id);
        assert_eq!(orders_a[1].id, all_a[2].id);

        // Case-insensitive match on error message.
        let err_a = history.search("pg-a", "PERMISSION DENIED");
        assert_eq!(err_a.len(), 1);
        assert_eq!(err_a[0].sql, "SELECT count(*) FROM invoices");

        // pg-b only sees its own query.
        let orders_b = history.search("pg-b", "orders");
        assert_eq!(orders_b.len(), 1);
        assert!(orders_b[0].sql.contains("shipped"));

        // clear_profile only removes pg-a entries, leaving pg-b and toggles intact.
        history.set_save_params("pg-a", true);
        history.clear_profile("pg-a");
        assert!(history.search("pg-a", "").is_empty());
        assert_eq!(history.search("pg-b", "").len(), 1);
        assert!(history.should_save_params("pg-a"));
    }

    #[test]
    fn bounded_eviction_keeps_newest_entries() {
        let mut history = QueryHistory::with_max_entries(3);
        for i in 1..=5 {
            history.record(
                "pg-1",
                format!("SELECT {i}"),
                None,
                Some(i as f64),
                Some(1),
                None,
                None,
            );
        }

        assert_eq!(history.len(), 3);
        let sqls: Vec<&str> = history
            .search("pg-1", "")
            .into_iter()
            .map(|e| e.sql.as_str())
            .collect();
        assert_eq!(sqls, vec!["SELECT 5", "SELECT 4", "SELECT 3"]);

        // Default cap is MAX_HISTORY_ENTRIES (2000).
        let default_hist = QueryHistory::new();
        assert_eq!(default_hist.max_entries(), MAX_HISTORY_ENTRIES);
        assert_eq!(MAX_HISTORY_ENTRIES, 2000);
    }

    #[test]
    fn store_json_roundtrip_and_default_path_alongside_profiles() {
        let path = temp_history_path("roundtrip");
        let store = QueryHistoryStore::with_path(path.clone());

        // Missing file returns empty history.
        let empty = store.load().unwrap();
        assert!(empty.is_empty());

        let mut history = QueryHistory::new();
        history.set_save_params("pg-dev", true);
        history.record(
            "pg-prod",
            "SELECT * FROM secrets WHERE token = :tok",
            Some(BTreeMap::from([("tok".into(), Some("top-secret".into()))])),
            Some(9.5),
            Some(0),
            None,
            None,
        );
        history.record(
            "pg-dev",
            "SELECT * FROM items WHERE id = :id",
            Some(BTreeMap::from([("id".into(), Some("42".into()))])),
            Some(3.0),
            Some(1),
            None,
            None,
        );

        store.save(&history).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        // Stripped parameter value must NEVER appear on disk!
        assert!(!raw.contains("top-secret"));
        // Saved parameter value for pg-dev IS present.
        assert!(raw.contains("\"42\""));

        let mut loaded = store.load().unwrap();
        assert_eq!(loaded, history);
        assert!(loaded.should_save_params("pg-dev"));
        assert!(!loaded.should_save_params("pg-prod"));

        // Recording after reload allocates a fresh monotonic id > previous max.
        let prev_max_id = loaded.entries().iter().map(|e| e.id).max().unwrap();
        let next = loaded.record("pg-dev", "SELECT 1", None, Some(1.0), Some(1), None, None);
        assert!(next.id > prev_max_id);

        let _ = fs::remove_file(&path);

        // Default path sits alongside profiles.json.
        let default = QueryHistoryStore::default_path();
        assert_eq!(
            default.file_name().and_then(|s| s.to_str()),
            Some("query_history.json")
        );
        assert_eq!(
            default.parent(),
            crate::profiles::ProfileStore::default_path().parent()
        );
    }
}
