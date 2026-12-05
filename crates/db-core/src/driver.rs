//! Runtime-agnostic database driver traits, connection configuration, and
//! error types. Concrete drivers (`db-pg`, `db-mysql`, `db-sqlite`) implement
//! these traits as thin interpreters for the Sans-I/O `db-core` state machines.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::schema::{DatabaseInfo, ObjectKind, SchemaInfo, TableInfo};
use crate::storage::{ColumnMeta, ResultPage};

/// Dyn-compatible boxed future used across runtime-agnostic traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Supported SQL database engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DbEngine {
    Postgres,
    MySql,
    Sqlite,
}

/// Network host + port endpoint (shared with `db-transport`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// TLS/SSL mode for network database connections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

/// Serializable connection profile configuration.
///
/// Security invariant (PRD): passwords and SSH passphrases are NEVER stored
/// inside `ConnectionConfig` — they are supplied separately via [`Credentials`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub engine: DbEngine,
    pub endpoint: Option<Endpoint>,
    pub file_path: Option<String>,
    pub database: String,
    pub username: String,
    pub ssl_mode: SslMode,
    pub connect_timeout_ms: u64,
    pub read_only: bool,
}

/// Ephemeral secret credentials retrieved at connect time from the OS credential
/// manager or user prompt. Intentionally NOT `Serialize` and redacts its `Debug`
/// output so secrets never leak into logs or config files.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub password: Option<String>,
}

impl Credentials {
    pub fn with_password(password: impl Into<String>) -> Self {
        Self {
            password: Some(password.into()),
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Unified database driver error enum.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("connection failed: {0}")]
    ConnectionFailed(String),
    #[error("authentication failed")]
    AuthenticationFailed,
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("query error: {message}")]
    QueryError {
        code: Option<String>,
        message: String,
    },
    #[error("query cancelled")]
    Cancelled,
    #[error("operation timed out")]
    Timeout,
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("internal driver error: {0}")]
    Internal(String),
}

/// Result column schema emitted at the start of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySchema {
    pub columns: Vec<ColumnMeta>,
}

/// One streamed page plus end-of-stream flag.
#[derive(Debug, Clone, PartialEq)]
pub struct PageBatch {
    pub page: ResultPage,
    pub eof: bool,
}

/// Initial response from executing a SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub struct StatementResult {
    pub affected_rows: Option<u64>,
    pub schema: Option<QuerySchema>,
    pub first_page: Option<PageBatch>,
}

/// Value bound to a named `:name` parameter (Phase 6, `B4`).
///
/// Values are carried as text exactly as the user typed them in the parameter
/// form; each driver lets the server coerce the text to the parameter type
/// (Postgres text-format bind, MySQL string value, SQLite text with affinity).
/// `Null` is the explicit NULL toggle in the form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParamValue {
    Null,
    Text(String),
}

/// One named binding: parameter name WITHOUT the leading `:` plus its value.
pub type NamedParam = (String, ParamValue);

/// Out-of-band query cancellation handle (e.g. Postgres `CancelToken`,
/// MySQL `KILL QUERY`, SQLite `InterruptHandle`).
pub trait CancelHandle: Send + Sync {
    fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>>;
}

/// Per-tab isolated database session executing queries, portals, and explicit transactions.
pub trait DbSession: Send {
    fn engine(&self) -> DbEngine;
    fn cancel_handle(&self) -> Arc<dyn CancelHandle>;
    fn execute_query<'a>(
        &'a mut self,
        sql: &'a str,
        initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>>;
    fn fetch_next_page<'a>(
        &'a mut self,
        page_size: usize,
    ) -> BoxFuture<'a, Result<PageBatch, DbError>>;
    /// Execute `sql` containing `:name` bind parameters (`B4`).
    ///
    /// `sql` is the editor text AFTER `${name}` identifier substitution but
    /// still holding `:name` placeholders; the driver rewrites them for its
    /// dialect with `db_sql::params` (`$n` for Postgres, positional `?` for
    /// MySQL/SQLite) and binds `params` by name. Every `:name` occurring in
    /// `sql` must have an entry in `params`, otherwise the driver returns
    /// [`DbError::QueryError`] without contacting the server.
    ///
    /// The default implementation only supports the parameter-free case.
    fn execute_query_with_params<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [NamedParam],
        initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        if params.is_empty() {
            self.execute_query(sql, initial_page_size)
        } else {
            Box::pin(async {
                Err(DbError::Unsupported(
                    "named parameters are not supported by this driver".into(),
                ))
            })
        }
    }
    fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>>;
    fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>>;
    fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>>;
    fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>>;
    fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>>;
    fn close<'a>(self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>>;
}

/// Materialised, text-rendered result of a small tool query (Phase 7: EXPLAIN
/// plans, session/lock monitor, cancel/terminate). Every cell is the server's
/// text rendering; `None` is SQL NULL. Only for small result sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl TextResult {
    /// Index of `name` (ASCII case-insensitive).
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.eq_ignore_ascii_case(name))
    }

    /// Cell of `row` in column `name`; `None` for NULL, missing column or row.
    pub fn get(&self, row: usize, name: &str) -> Option<&str> {
        let idx = self.column_index(name)?;
        self.rows.get(row)?.get(idx)?.as_deref()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Options for [`MetadataSession::query_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextQueryOptions {
    /// Rows beyond this are dropped (the result is truncated, not an error).
    pub max_rows: usize,
    /// Run inside a transaction that is ALWAYS rolled back afterwards (used
    /// for `EXPLAIN ANALYZE`, which executes the statement).
    pub rollback_after: bool,
}

impl Default for TextQueryOptions {
    fn default() -> Self {
        Self {
            max_rows: 10_000,
            rollback_after: false,
        }
    }
}

/// Dedicated per-profile metadata session used to populate `SchemaCache` and fetch DDL.
pub trait MetadataSession: Send {
    fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>>;
    fn load_schemas<'a>(
        &'a mut self,
        database: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>>;
    fn load_tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>>;
    fn load_ddl<'a>(
        &'a mut self,
        schema: &'a str,
        object_name: &'a str,
        kind: ObjectKind,
    ) -> BoxFuture<'a, Result<String, DbError>>;

    /// Run one tool statement on the metadata connection and return its rows
    /// as text (last result set if the server returns several). Runs on the
    /// per-profile metadata connection so it is counted by `Q3` and routed
    /// through the SSH tunnel like every other DB connection.
    fn query_text<'a>(
        &'a mut self,
        sql: &'a str,
        opts: TextQueryOptions,
    ) -> BoxFuture<'a, Result<TextResult, DbError>> {
        let _ = (sql, opts);
        Box::pin(async {
            Err(DbError::Unsupported(
                "tool queries are not supported by this driver".into(),
            ))
        })
    }
}

/// Top-level factory trait implemented by each database engine crate.
pub trait DbDriver: Send + Sync {
    fn engine(&self) -> DbEngine;
    fn open_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>>;
    fn open_metadata_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_debug_redacts_password() {
        let creds = Credentials::with_password("super-secret-123");
        let rendered = format!("{creds:?}");
        assert!(!rendered.contains("super-secret-123"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn driver_traits_are_object_safe() {
        fn _assert_driver(_: &dyn DbDriver) {}
        fn _assert_session(_: &dyn DbSession) {}
        fn _assert_metadata(_: &dyn MetadataSession) {}
        fn _assert_cancel(_: &dyn CancelHandle) {}
    }
}
