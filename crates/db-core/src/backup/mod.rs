//! Backup / restore via `pg_dump`, `pg_restore`, `psql`, `mysqldump` and the
//! `mysql` client (Phase 8).
//!
//! The module is split into a pure core and a thin blocking shell:
//!
//! * [`command`] — pure builder turning a [`BackupRequest`] / [`RestoreRequest`]
//!   into a [`ToolCommand`] (`program`, `args`, `env`, stdin/stdout plan).
//!   Passwords never appear in `args`: Postgres tools get `PGPASSWORD`, the
//!   MySQL tools get a 0600 `--defaults-extra-file` written just before spawn
//!   and deleted right after the process exits.
//! * [`discovery`] — locating the client tools (settings > `IDB_*` env > `PATH`
//!   > Windows install dirs) and parsing `--version` output.
//! * [`progress`] — pure stderr/stdout line classifiers producing phase,
//!   current object and error lines.
//! * [`runner`] — blocking runner (`std::process` + threads, no async runtime)
//!   streaming the dump to a file / the file into stdin, emitting
//!   [`BackupEvent`]s and supporting cancellation through [`CancelToken`].

pub mod command;
pub mod discovery;
pub mod progress;
pub mod runner;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::driver::{ConnectionConfig, Credentials, DbEngine, SslMode};

pub use command::{
    EnvVar, MysqlDefaultsFile, StdinPlan, StdoutPlan, ToolCommand, build_backup_command,
    build_restore_command, mysql_ssl_mode_value, pg_ssl_mode_value, quote_pg_pattern,
};
pub use discovery::{
    ClientFlavor, DiscoveredTool, DiscoveryEnv, ToolSource, ToolVersion, discover_tool,
    discover_tool_with, parse_server_version, parse_tool_version, probe_tool_version,
    version_warning,
};
pub use progress::{LineClass, LogLevel, ProgressParser};
pub use runner::{run_job, run_tool_command};

/// Errors raised before (or while setting up) a backup / restore process.
///
/// Failures of the tool itself (non-zero exit, SQL errors) are reported through
/// [`BackupReport`] instead, so the log is never lost.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("{0} is not supported for backup / restore")]
    UnsupportedEngine(String),
    #[error("connection profile has no host/port endpoint")]
    MissingEndpoint,
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("{tool} not found: {detail}")]
    ToolNotFound { tool: &'static str, detail: String },
    #[error("could not start {program}: {detail}")]
    Spawn { program: String, detail: String },
    #[error("I/O error on {path}: {detail}")]
    Io { path: String, detail: String },
}

impl BackupError {
    pub(crate) fn io(path: &Path, err: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        }
    }
}

/// External client tool used by a backup / restore job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ToolKind {
    PgDump,
    PgRestore,
    Psql,
    MySqlDump,
    MySql,
}

impl ToolKind {
    pub const ALL: [ToolKind; 5] = [
        ToolKind::PgDump,
        ToolKind::PgRestore,
        ToolKind::Psql,
        ToolKind::MySqlDump,
        ToolKind::MySql,
    ];

    /// Executable base name (without `.exe`).
    pub const fn program_name(self) -> &'static str {
        match self {
            Self::PgDump => "pg_dump",
            Self::PgRestore => "pg_restore",
            Self::Psql => "psql",
            Self::MySqlDump => "mysqldump",
            Self::MySql => "mysql",
        }
    }

    /// Alternative executable names tried on `PATH` after [`Self::program_name`]
    /// (MariaDB ≥ 10.5 ships `mariadb-dump` / `mariadb`).
    pub const fn alternative_names(self) -> &'static [&'static str] {
        match self {
            Self::MySqlDump => &["mariadb-dump"],
            Self::MySql => &["mariadb"],
            _ => &[],
        }
    }

    /// Environment variable overriding the tool location.
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::PgDump => "IDB_PG_DUMP",
            Self::PgRestore => "IDB_PG_RESTORE",
            Self::Psql => "IDB_PSQL",
            Self::MySqlDump => "IDB_MYSQLDUMP",
            Self::MySql => "IDB_MYSQL",
        }
    }

    pub const fn engine(self) -> DbEngine {
        match self {
            Self::PgDump | Self::PgRestore | Self::Psql => DbEngine::Postgres,
            Self::MySqlDump | Self::MySql => DbEngine::MySql,
        }
    }

    /// Tool producing a backup for `engine`.
    pub fn for_backup(engine: DbEngine) -> Result<Self, BackupError> {
        match engine {
            DbEngine::Postgres => Ok(Self::PgDump),
            DbEngine::MySql => Ok(Self::MySqlDump),
            DbEngine::Sqlite => Err(BackupError::UnsupportedEngine("SQLite".into())),
        }
    }

    /// Tool restoring a backup for `engine` (`pg_format` selects `psql` vs `pg_restore`).
    pub fn for_restore(engine: DbEngine, pg_format: PgDumpFormat) -> Result<Self, BackupError> {
        match (engine, pg_format) {
            (DbEngine::Postgres, PgDumpFormat::Plain) => Ok(Self::Psql),
            (DbEngine::Postgres, PgDumpFormat::Custom) => Ok(Self::PgRestore),
            (DbEngine::MySql, _) => Ok(Self::MySql),
            (DbEngine::Sqlite, _) => Err(BackupError::UnsupportedEngine("SQLite".into())),
        }
    }
}

impl fmt::Display for ToolKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.program_name())
    }
}

/// Network connection parameters for a client tool.
///
/// For SSH-tunnelled profiles the coordinator passes the tunnel's local
/// forward (`127.0.0.1:<port>`) as `host`/`port`.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionTarget {
    pub engine: DbEngine,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: Option<String>,
    pub ssl_mode: SslMode,
    /// Connect timeout in whole seconds (`None` = tool default).
    pub connect_timeout_secs: Option<u64>,
}

impl fmt::Debug for ConnectionTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionTarget")
            .field("engine", &self.engine)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("ssl_mode", &self.ssl_mode)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .finish()
    }
}

impl ConnectionTarget {
    /// Build from a profile config (whose endpoint the coordinator may already
    /// have rewritten to an SSH tunnel forward) and the session credentials.
    pub fn from_config(
        config: &ConnectionConfig,
        credentials: &Credentials,
    ) -> Result<Self, BackupError> {
        if config.engine == DbEngine::Sqlite {
            return Err(BackupError::UnsupportedEngine("SQLite".into()));
        }
        let endpoint = config
            .endpoint
            .as_ref()
            .ok_or(BackupError::MissingEndpoint)?;
        let connect_timeout_secs =
            (config.connect_timeout_ms > 0).then(|| config.connect_timeout_ms.div_ceil(1000));
        Ok(Self {
            engine: config.engine,
            host: endpoint.host.clone(),
            port: endpoint.port,
            database: config.database.clone(),
            username: config.username.clone(),
            password: credentials.password.clone().filter(|p| !p.is_empty()),
            ssl_mode: config.ssl_mode,
            connect_timeout_secs,
        })
    }

    /// Same target, different database (restore into another database).
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = database.into();
        self
    }
}

/// What a backup contains.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BackupContent {
    #[default]
    SchemaAndData,
    SchemaOnly,
    DataOnly,
}

impl BackupContent {
    pub const ALL: [BackupContent; 3] = [Self::SchemaAndData, Self::SchemaOnly, Self::DataOnly];

    pub const fn label(self) -> &'static str {
        match self {
            Self::SchemaAndData => "Schema + Data",
            Self::SchemaOnly => "Schema only",
            Self::DataOnly => "Data only",
        }
    }
}

/// `pg_dump` output format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PgDumpFormat {
    /// Plain SQL script (restored with `psql`).
    #[default]
    Plain,
    /// Custom archive (`-Fc`, restored with `pg_restore`).
    Custom,
}

impl PgDumpFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain SQL",
            Self::Custom => "Custom (pg_restore)",
        }
    }

    /// Conventional file extension.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Plain => "sql",
            Self::Custom => "dump",
        }
    }
}

/// Detect a Postgres custom archive by its `PGDMP` magic.
pub fn detect_pg_dump_format(path: &Path) -> std::io::Result<PgDumpFormat> {
    use std::io::Read;
    let mut magic = [0u8; 5];
    let mut file = std::fs::File::open(path)?;
    let mut read = 0;
    while read < magic.len() {
        let n = file.read(&mut magic[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    Ok(if read == 5 && &magic == b"PGDMP" {
        PgDumpFormat::Custom
    } else {
        PgDumpFormat::Plain
    })
}

/// Table reference for include / exclude filters. `schema` is ignored for
/// MySQL (the database is the schema).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableRef {
    pub schema: Option<String>,
    pub name: String,
}

impl TableRef {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema: None,
            name: name.into(),
        }
    }

    pub fn qualified(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: Some(schema.into()),
            name: name.into(),
        }
    }

    /// Parse `schema.table` or `table` (first unquoted `.` splits; the UI
    /// accepts plain names, quoting is done by the builder).
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        match raw.split_once('.') {
            Some((schema, name)) if !schema.trim().is_empty() && !name.trim().is_empty() => {
                Some(Self::qualified(schema.trim(), name.trim()))
            }
            _ => Some(Self::new(raw)),
        }
    }
}

/// Options for `pg_dump` / `mysqldump`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupOptions {
    pub content: BackupContent,
    /// Postgres only (`-n`).
    pub include_schemas: Vec<String>,
    /// Postgres only (`-N`).
    pub exclude_schemas: Vec<String>,
    pub include_tables: Vec<TableRef>,
    pub exclude_tables: Vec<TableRef>,
    pub pg_format: PgDumpFormat,
    pub pg_no_owner: bool,
    pub pg_no_privileges: bool,
    pub mysql_single_transaction: bool,
    pub mysql_routines: bool,
    pub mysql_triggers: bool,
    pub mysql_events: bool,
    pub mysql_no_tablespaces: bool,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            content: BackupContent::SchemaAndData,
            include_schemas: Vec::new(),
            exclude_schemas: Vec::new(),
            include_tables: Vec::new(),
            exclude_tables: Vec::new(),
            pg_format: PgDumpFormat::Plain,
            pg_no_owner: false,
            pg_no_privileges: false,
            mysql_single_transaction: true,
            mysql_routines: true,
            mysql_triggers: true,
            mysql_events: false,
            mysql_no_tablespaces: true,
        }
    }
}

/// A backup job: dump `target.database` into `output_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRequest {
    pub target: ConnectionTarget,
    pub options: BackupOptions,
    pub output_path: PathBuf,
    /// Number of tables expected (for "object N of M"), if the caller knows it.
    pub expected_objects: Option<u64>,
    /// Estimated dump size (e.g. `pg_database_size`), for a byte progress bar.
    pub estimated_bytes: Option<u64>,
}

/// Options for `psql` / `pg_restore` / `mysql`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOptions {
    /// Plain → `psql`, Custom → `pg_restore`. Ignored for MySQL.
    pub pg_format: PgDumpFormat,
    /// psql `ON_ERROR_STOP=1`, pg_restore `--exit-on-error`, mysql without `--force`.
    pub stop_on_error: bool,
    /// psql / pg_restore `--single-transaction`.
    pub single_transaction: bool,
    /// pg_restore `--clean`.
    pub pg_clean: bool,
    /// pg_restore `--if-exists` (only meaningful with `pg_clean`).
    pub pg_if_exists: bool,
    pub pg_no_owner: bool,
    pub pg_no_privileges: bool,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            pg_format: PgDumpFormat::Plain,
            stop_on_error: true,
            single_transaction: false,
            pg_clean: false,
            pg_if_exists: true,
            pg_no_owner: false,
            pg_no_privileges: false,
        }
    }
}

/// A restore job: load `input_path` into `target.database`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    pub target: ConnectionTarget,
    pub input_path: PathBuf,
    pub options: RestoreOptions,
    pub expected_objects: Option<u64>,
}

/// Either kind of job (what the dialog hands to the coordinator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupJob {
    Backup(BackupRequest),
    Restore(RestoreRequest),
}

impl BackupJob {
    pub fn engine(&self) -> DbEngine {
        match self {
            Self::Backup(r) => r.target.engine,
            Self::Restore(r) => r.target.engine,
        }
    }

    pub fn tool_kind(&self) -> Result<ToolKind, BackupError> {
        match self {
            Self::Backup(r) => ToolKind::for_backup(r.target.engine),
            Self::Restore(r) => ToolKind::for_restore(r.target.engine, r.options.pg_format),
        }
    }

    /// Build the process description for an already discovered tool.
    pub fn build_command(
        &self,
        program: &Path,
        flavor: ClientFlavor,
    ) -> Result<ToolCommand, BackupError> {
        match self {
            Self::Backup(r) => build_backup_command(r, program, flavor),
            Self::Restore(r) => build_restore_command(r, program, flavor),
        }
    }

    fn expected_objects(&self) -> Option<u64> {
        match self {
            Self::Backup(r) => r.expected_objects,
            Self::Restore(r) => r.expected_objects,
        }
    }
}

/// Shared cancellation flag; cloning shares the flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Coarse phase of a running job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BackupPhase {
    #[default]
    Starting,
    Connecting,
    ReadingCatalog,
    DumpingSchema,
    DumpingData,
    Restoring,
    Finishing,
}

impl BackupPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Connecting => "Connecting",
            Self::ReadingCatalog => "Reading catalog",
            Self::DumpingSchema => "Dumping schema",
            Self::DumpingData => "Dumping data",
            Self::Restoring => "Restoring",
            Self::Finishing => "Finishing",
        }
    }
}

/// Which stream a log line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogStream {
    /// Lines produced by Invoke DB itself (command line, summary).
    Info,
    Stdout,
    Stderr,
}

/// One classified log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub stream: LogStream,
    pub level: LogLevel,
    pub text: String,
}

/// Progress snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupProgress {
    pub phase: BackupPhase,
    pub current_object: Option<String>,
    pub objects_done: u64,
    pub objects_total: Option<u64>,
    /// Bytes written to the backup file (backup) or fed to stdin (restore).
    pub bytes_done: u64,
    /// Input file size (restore) or caller estimate (backup).
    pub bytes_total: Option<u64>,
    pub elapsed: Duration,
}

impl BackupProgress {
    /// Fraction in `0.0..=1.0` when a total is known (bytes preferred).
    pub fn fraction(&self) -> Option<f32> {
        if let Some(total) = self.bytes_total.filter(|t| *t > 0) {
            return Some((self.bytes_done as f64 / total as f64).clamp(0.0, 1.0) as f32);
        }
        self.objects_total
            .filter(|t| *t > 0)
            .map(|t| (self.objects_done as f64 / t as f64).clamp(0.0, 1.0) as f32)
    }
}

/// Event streamed by the runner to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupEvent {
    Log(LogLine),
    Progress(BackupProgress),
}

/// How a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupOutcome {
    Succeeded,
    /// Exit code 0 but error lines were reported (e.g. psql without ON_ERROR_STOP).
    SucceededWithErrors,
    Failed {
        exit_code: Option<i32>,
    },
    Cancelled,
}

impl BackupOutcome {
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Succeeded | Self::SucceededWithErrors)
    }
}

/// Final report of a finished job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub tool: ToolKind,
    pub outcome: BackupOutcome,
    pub exit_code: Option<i32>,
    pub duration: Duration,
    /// Bytes written (backup) or read from the input file (restore).
    pub bytes: u64,
    pub objects_done: u64,
    /// The final backup file (only for a successful backup).
    pub output_path: Option<PathBuf>,
    pub log: Vec<LogLine>,
    /// Lines dropped because the log exceeded [`runner::MAX_LOG_LINES`].
    pub log_truncated: usize,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Endpoint;

    fn config(engine: DbEngine) -> ConnectionConfig {
        ConnectionConfig {
            engine,
            endpoint: Some(Endpoint::new("127.0.0.1", 6543)),
            file_path: None,
            database: "app".into(),
            username: "alice".into(),
            ssl_mode: SslMode::Require,
            connect_timeout_ms: 2500,
            read_only: false,
        }
    }

    #[test]
    fn backup_target_from_config_redacts_password_and_rounds_timeout() {
        let t = ConnectionTarget::from_config(
            &config(DbEngine::Postgres),
            &Credentials::with_password("s3cr3t"),
        )
        .unwrap();
        assert_eq!(t.host, "127.0.0.1");
        assert_eq!(t.port, 6543);
        assert_eq!(t.connect_timeout_secs, Some(3));
        assert_eq!(t.password.as_deref(), Some("s3cr3t"));
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("s3cr3t"), "{dbg}");
        assert!(dbg.contains("REDACTED"));

        let empty = ConnectionTarget::from_config(
            &config(DbEngine::MySql),
            &Credentials::with_password(""),
        )
        .unwrap();
        assert_eq!(empty.password, None);
    }

    #[test]
    fn backup_target_rejects_sqlite_and_missing_endpoint() {
        let mut c = config(DbEngine::Sqlite);
        assert!(matches!(
            ConnectionTarget::from_config(&c, &Credentials::default()),
            Err(BackupError::UnsupportedEngine(_))
        ));
        c.engine = DbEngine::Postgres;
        c.endpoint = None;
        assert!(matches!(
            ConnectionTarget::from_config(&c, &Credentials::default()),
            Err(BackupError::MissingEndpoint)
        ));
    }

    #[test]
    fn backup_tool_kind_selection() {
        assert_eq!(
            ToolKind::for_backup(DbEngine::Postgres).unwrap(),
            ToolKind::PgDump
        );
        assert_eq!(
            ToolKind::for_backup(DbEngine::MySql).unwrap(),
            ToolKind::MySqlDump
        );
        assert_eq!(
            ToolKind::for_restore(DbEngine::Postgres, PgDumpFormat::Plain).unwrap(),
            ToolKind::Psql
        );
        assert_eq!(
            ToolKind::for_restore(DbEngine::Postgres, PgDumpFormat::Custom).unwrap(),
            ToolKind::PgRestore
        );
        assert_eq!(
            ToolKind::for_restore(DbEngine::MySql, PgDumpFormat::Custom).unwrap(),
            ToolKind::MySql
        );
        assert!(ToolKind::for_backup(DbEngine::Sqlite).is_err());
    }

    #[test]
    fn backup_table_ref_parse() {
        assert_eq!(TableRef::parse("  "), None);
        assert_eq!(TableRef::parse("users"), Some(TableRef::new("users")));
        assert_eq!(
            TableRef::parse("app.users"),
            Some(TableRef::qualified("app", "users"))
        );
        assert_eq!(TableRef::parse(".x"), Some(TableRef::new(".x")));
    }

    #[test]
    fn backup_detect_pg_dump_format_by_magic() {
        let dir = std::env::temp_dir().join(format!("idb-backup-magic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let custom = dir.join("a.dump");
        std::fs::write(&custom, b"PGDMP\x01\x0e\x00").unwrap();
        let plain = dir.join("a.sql");
        std::fs::write(&plain, b"--\n-- PostgreSQL database dump\n").unwrap();
        let tiny = dir.join("tiny");
        std::fs::write(&tiny, b"PG").unwrap();
        assert_eq!(
            detect_pg_dump_format(&custom).unwrap(),
            PgDumpFormat::Custom
        );
        assert_eq!(detect_pg_dump_format(&plain).unwrap(), PgDumpFormat::Plain);
        assert_eq!(detect_pg_dump_format(&tiny).unwrap(), PgDumpFormat::Plain);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backup_progress_fraction_prefers_bytes() {
        let mut p = BackupProgress {
            objects_done: 1,
            objects_total: Some(4),
            ..Default::default()
        };
        assert_eq!(p.fraction(), Some(0.25));
        p.bytes_done = 50;
        p.bytes_total = Some(100);
        assert_eq!(p.fraction(), Some(0.5));
        p.bytes_done = 500;
        assert_eq!(p.fraction(), Some(1.0));
        assert_eq!(BackupProgress::default().fraction(), None);
    }

    #[test]
    fn backup_cancel_token_is_shared() {
        let a = CancelToken::new();
        let b = a.clone();
        assert!(!b.is_cancelled());
        a.cancel();
        assert!(b.is_cancelled());
    }
}
