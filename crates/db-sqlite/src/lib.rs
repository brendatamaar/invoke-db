//! SQLite driver (`rusqlite` on a dedicated blocking thread) implementing
//! `db_core::{DbDriver, DbSession, MetadataSession}`: streaming `step`,
//! `sqlite_master` + `PRAGMA` metadata, read-only file detection, DDL, and `InterruptHandle`.

pub mod ddl;
pub mod decoder;
pub mod metadata;
pub mod params;
pub mod session;

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use db_core::driver::{
    BoxFuture, ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession,
    MetadataSession, SslMode,
};
use rusqlite::{Connection, OpenFlags};

pub use decoder::map_sqlite_error;
pub use metadata::SqliteMetadataSession;
pub use params::resolve_sqlite_params;
pub use session::{SqliteCancelHandle, SqliteSession};

pub const INITIAL_PAGE_ROWS: usize = 100;
pub const NEXT_PAGE_ROWS: usize = 500;

/// Typed SQLite configuration validation errors mapped cleanly into [`DbError::ConnectionFailed`].
#[derive(Debug, thiserror::Error)]
enum SqliteConfigError {
    #[error("expected SQLite engine in ConnectionConfig, got {0:?}")]
    WrongEngine(DbEngine),
    #[error("SQLite ConnectionConfig requires a non-empty file_path")]
    MissingFilePath,
}

impl From<SqliteConfigError> for DbError {
    fn from(err: SqliteConfigError) -> Self {
        DbError::ConnectionFailed(err.to_string())
    }
}

/// SQLite driver factory backed by bundled `rusqlite` on blocking threads.
#[derive(Debug, Clone, Default)]
pub struct SqliteDriver;

impl SqliteDriver {
    pub fn new() -> Self {
        Self
    }
}

impl DbDriver for SqliteDriver {
    fn engine(&self) -> DbEngine {
        DbEngine::Sqlite
    }

    fn open_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        _creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
        Box::pin(async move {
            let session = SqliteSession::connect(config).await?;
            Ok(Box::new(session) as Box<dyn DbSession>)
        })
    }

    fn open_metadata_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        _creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
        Box::pin(async move {
            let session = SqliteMetadataSession::connect(config).await?;
            Ok(Box::new(session) as Box<dyn MetadataSession>)
        })
    }
}

/// Build a SQLite [`ConnectionConfig`] for a file path (or `":memory:"`).
pub fn connection_config_from_path(path: impl Into<String>, read_only: bool) -> ConnectionConfig {
    let file_path = path.into();
    let database = if file_path == ":memory:" {
        "main".to_string()
    } else {
        Path::new(&file_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string()
    };
    ConnectionConfig {
        engine: DbEngine::Sqlite,
        endpoint: None,
        file_path: Some(file_path),
        database,
        username: String::new(),
        ssl_mode: SslMode::Disable,
        connect_timeout_ms: 5_000,
        read_only,
    }
}

/// Detect whether a SQLite database file is read-only on disk.
///
/// - For `":memory:"` or non-existent files (creating a new DB), returns `false`
///   unless the parent directory itself is read-only/unwritable.
/// - For an existing file, checks both `metadata.permissions().readonly()` AND
///   a write-open probe (`OpenOptions::new().write(true).open(path)`) so Unix
///   mode bits, ACLs, root-user tests, and Windows read-only attributes are all
///   handled reliably.
pub fn is_file_read_only(path: &Path) -> bool {
    if path == Path::new(":memory:") || path.as_os_str().is_empty() {
        return false;
    }

    match fs::metadata(path) {
        Ok(meta) => {
            if meta.permissions().readonly() {
                return true;
            }
            fs::OpenOptions::new().write(true).open(path).is_err()
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            match fs::metadata(parent) {
                Ok(parent_meta) => parent_meta.permissions().readonly(),
                Err(parent_err) => parent_err.kind() == io::ErrorKind::PermissionDenied,
            }
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => true,
        Err(_) => false,
    }
}

/// Open a `rusqlite::Connection` according to `config` and filesystem permissions.
///
/// Returns `(connection, effective_read_only)`.
pub(crate) fn open_connection(config: &ConnectionConfig) -> Result<(Connection, bool), DbError> {
    if config.engine != DbEngine::Sqlite {
        return Err(SqliteConfigError::WrongEngine(config.engine).into());
    }

    let path_str = config
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(SqliteConfigError::MissingFilePath)?;

    let is_memory = path_str == ":memory:" || path_str.starts_with("file::memory:");
    let effective_read_only =
        config.read_only || (!is_memory && is_file_read_only(Path::new(path_str)));

    let conn = if path_str == ":memory:" {
        Connection::open_in_memory_with_flags(
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )
    } else if effective_read_only {
        Connection::open_with_flags(
            path_str,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )
    } else {
        Connection::open_with_flags(
            path_str,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )
    }
    .map_err(|e| DbError::ConnectionFailed(format!("failed to open SQLite '{path_str}': {e}")))?;

    let timeout_ms = if config.connect_timeout_ms == 0 {
        5_000
    } else {
        config.connect_timeout_ms
    };
    conn.busy_timeout(Duration::from_millis(timeout_ms))
        .map_err(|e| DbError::ConnectionFailed(format!("failed to set SQLite busy_timeout: {e}")))?;

    if effective_read_only {
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|e| {
                DbError::ConnectionFailed(format!("failed to enforce SQLite query_only mode: {e}"))
            })?;
    }

    Ok((conn, effective_read_only))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_path_is_never_reported_read_only() {
        assert!(!is_file_read_only(Path::new(":memory:")));
    }

    #[test]
    fn connection_config_helper_sets_expected_fields() {
        let mem = connection_config_from_path(":memory:", false);
        assert_eq!(mem.engine, DbEngine::Sqlite);
        assert_eq!(mem.database, "main");
        assert_eq!(mem.file_path.as_deref(), Some(":memory:"));
        assert!(!mem.read_only);

        let file = connection_config_from_path("/tmp/demo.sqlite", true);
        assert_eq!(file.database, "demo.sqlite");
        assert!(file.read_only);
    }

    #[test]
    fn wrong_engine_rejected_cleanly() {
        let mut cfg = connection_config_from_path(":memory:", false);
        cfg.engine = DbEngine::Postgres;
        let err = open_connection(&cfg).unwrap_err();
        assert!(matches!(err, DbError::ConnectionFailed(_)));
    }
}
