//! Import CSV / JSON into a target table (Phase 8).
//!
//! Pipeline (all pure / runtime-agnostic, no tokio):
//!
//! 1. [`preview_file`] — detect the format ([`detect_format`]) and read the
//!    first rows for the dialog ([`ImportPreview`]).
//! 2. [`auto_map`] + user edits → `Vec<`[`ColumnMapping`]`>`;
//!    [`validate_mapping`] reports [`MappingIssue`]s (NOT NULL columns without
//!    default must be mapped, constants must type-check, ...).
//! 3. [`ImportPlan`] bundles file, reader options, target table, mapping and
//!    [`ImportOptions`]; [`run_import_file`] / [`run_import`] stream rows,
//!    coerce each cell against the target column type ([`TargetType`]),
//!    batch them into multi-row `INSERT`s ([`InsertBatcher`]) and execute them
//!    on a `&mut dyn DbSession` inside ONE transaction. Any failure, an
//!    invalid row under [`ErrorPolicy::Abort`], or the cancel flag rolls the
//!    whole import back. The result is an [`ImportReport`].

mod csv_source;
mod executor;
mod json_source;
mod mapping;
mod source;
mod sql;
#[cfg(test)]
mod tests;
mod types;

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::driver::DbEngine;
use crate::schema::{ColumnInfo, TableInfo};

pub use csv_source::{CsvOptions, CsvSource, decode_cp1252, detect_delimiter};
pub use executor::{run_import, run_import_file};
pub use json_source::{JsonLayout, JsonSource};
pub use mapping::{
    ColumnMapping, CompiledColumn, CompiledMapping, CompiledSource, IssueLevel, MappingIssue,
    ValueSource, auto_map, compile_mapping, normalize_name, validate_mapping,
};
pub use source::{
    FormatChoice, ImportPreview, ReadError, ResolvedFormat, RowSource, SourceOptions, SourceRow,
    TextEncoding, delimiter_label, detect_format, open_source, preview_file,
};
pub use sql::{
    BatchLimits, InsertBatcher, InsertMode, InsertStatement, delete_all_sql, insert_prefix,
    push_literal, qualified_table,
};
pub use types::{
    CoerceOptions, DateOrder, SqlValue, TargetType, coerce, parse_bool, parse_date, parse_time,
    parse_uuid,
};

/// Default cap on the number of row errors kept in an [`ImportReport`].
pub const DEFAULT_ERROR_CAP: usize = 1000;

/// What to do with a row that fails reading or type validation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ErrorPolicy {
    /// Stop at the first invalid row and roll everything back.
    #[default]
    Abort,
    /// Skip invalid rows; keep at most `max_errors_kept` of them in the report
    /// (all are counted).
    SkipInvalid { max_errors_kept: usize },
}

/// Behavioural options of one import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOptions {
    pub coerce: CoerceOptions,
    pub error_policy: ErrorPolicy,
    /// Rows per `INSERT` (`None` = engine default, see [`BatchLimits`]).
    pub batch_rows: Option<usize>,
    /// Override the SQL byte cap per statement.
    pub max_batch_bytes: Option<usize>,
    pub insert_mode: InsertMode,
    /// DESTRUCTIVE: `DELETE FROM` the target inside the same transaction
    /// before inserting. Off by default.
    pub delete_existing: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            coerce: CoerceOptions::default(),
            error_policy: ErrorPolicy::Abort,
            batch_rows: None,
            max_batch_bytes: None,
            insert_mode: InsertMode::Literals,
            delete_existing: false,
        }
    }
}

impl ImportOptions {
    /// Effective batch limits for `engine`.
    pub fn limits(&self, engine: DbEngine) -> BatchLimits {
        let mut l = BatchLimits::for_engine(engine).with_rows(self.batch_rows);
        if let Some(b) = self.max_batch_bytes {
            l.max_bytes = b.max(1024);
        }
        l
    }
}

/// The table being imported into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportTarget {
    pub engine: DbEngine,
    /// Postgres schema / MySQL database / SQLite schema (`main`); `None` or
    /// empty = unqualified.
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<ColumnInfo>,
}

impl ImportTarget {
    pub fn from_table(engine: DbEngine, table: &TableInfo) -> Self {
        Self {
            engine,
            schema: (!table.schema.is_empty()).then(|| table.schema.clone()),
            table: table.name.clone(),
            columns: table.columns.clone(),
        }
    }

    /// `schema.table` for display.
    pub fn display_name(&self) -> String {
        match self.schema.as_deref().filter(|s| !s.is_empty()) {
            Some(s) => format!("{s}.{}", self.table),
            None => self.table.clone(),
        }
    }
}

/// Everything the executor needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportPlan {
    pub path: PathBuf,
    pub source: SourceOptions,
    /// Source columns the mapping indexes refer to (from the preview). CSV
    /// headers are re-checked against this list when the run starts.
    pub source_columns: Vec<String>,
    pub target: ImportTarget,
    pub mapping: Vec<ColumnMapping>,
    pub options: ImportOptions,
}

impl ImportPlan {
    /// Mapping issues (errors block [`run_import`]).
    pub fn validate(&self) -> Vec<MappingIssue> {
        validate_mapping(
            self.target.engine,
            &self.target.columns,
            &self.source_columns,
            &self.mapping,
            &self.options.coerce,
        )
    }

    pub fn compile(&self) -> Result<CompiledMapping, Vec<MappingIssue>> {
        compile_mapping(
            self.target.engine,
            self.target.schema.as_deref(),
            &self.target.table,
            &self.target.columns,
            &self.source_columns,
            &self.mapping,
            &self.options.coerce,
        )
    }
}

/// Phase reported in [`ImportProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportPhase {
    Starting,
    DeletingExisting,
    Inserting,
    Committing,
    RollingBack,
}

/// Progress snapshot (emitted after every executed batch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportProgress {
    pub phase: ImportPhase,
    pub rows_read: u64,
    /// Rows sent to the server inside the (uncommitted) transaction.
    pub rows_inserted: u64,
    pub rows_skipped: u64,
    pub bytes_read: u64,
    pub total_bytes: Option<u64>,
}

impl ImportProgress {
    /// `0.0..=1.0` by bytes when the file size is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|t| *t > 0)?;
        Some((self.bytes_read as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// One rejected row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowError {
    /// 1-based data row (header excluded).
    pub row: u64,
    /// Target column (or `None` for whole-row read errors).
    pub column: Option<String>,
    /// Offending raw value (truncated to 200 characters).
    pub value: Option<String>,
    pub reason: String,
}

impl std::fmt::Display for RowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "row {}", self.row)?;
        if let Some(c) = &self.column {
            write!(f, ", column {c}")?;
        }
        if let Some(v) = &self.value {
            write!(f, ", value {v:?}")?;
        }
        write!(f, ": {}", self.reason)
    }
}

/// Why an import did not commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportFailure {
    /// Mapping / plan validation failed; nothing was sent to the server.
    Invalid(Vec<MappingIssue>),
    /// The file could not be opened or parsed past a point.
    Read(String),
    /// A row failed validation under [`ErrorPolicy::Abort`].
    InvalidRow(RowError),
    /// The server rejected a statement (constraint, permission, ...).
    /// `first_row..=last_row` are the data rows of the failing batch.
    Database {
        message: String,
        first_row: Option<u64>,
        last_row: Option<u64>,
    },
}

impl std::fmt::Display for ImportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(issues) => {
                let errs: Vec<String> = issues
                    .iter()
                    .filter(|i| i.level == IssueLevel::Error)
                    .map(|i| match &i.column {
                        Some(c) => format!("{c}: {}", i.message),
                        None => i.message.clone(),
                    })
                    .collect();
                write!(f, "invalid mapping: {}", errs.join("; "))
            }
            Self::Read(m) => write!(f, "read error: {m}"),
            Self::InvalidRow(e) => write!(f, "invalid row: {e}"),
            Self::Database {
                message,
                first_row: Some(a),
                last_row: Some(b),
            } => write!(f, "database error in rows {a}-{b}: {message}"),
            Self::Database { message, .. } => write!(f, "database error: {message}"),
        }
    }
}

/// Final state of an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    Committed,
    /// Cancelled by the user; rolled back.
    Cancelled,
    /// Failed and rolled back (or never started).
    Failed(ImportFailure),
}

/// Result of [`run_import`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    pub outcome: ImportOutcome,
    pub rows_read: u64,
    /// Rows inserted in the transaction; committed only when
    /// `outcome == Committed`.
    pub rows_inserted: u64,
    pub rows_skipped: u64,
    pub batches: u64,
    /// Kept row errors (capped by the policy).
    pub errors: Vec<RowError>,
    /// Total row errors, including ones beyond the cap.
    pub errors_total: u64,
    pub deleted_existing: Option<u64>,
    pub warnings: Vec<MappingIssue>,
    /// Set when `ROLLBACK` itself failed (the session should be discarded).
    pub rollback_error: Option<String>,
    pub elapsed_ms: u64,
}

impl ImportReport {
    pub fn committed(&self) -> bool {
        self.outcome == ImportOutcome::Committed
    }

    /// One-line summary for status bars.
    pub fn summary(&self) -> String {
        match &self.outcome {
            ImportOutcome::Committed => {
                let mut s = format!("Imported {} rows", self.rows_inserted);
                if self.rows_skipped > 0 {
                    s.push_str(&format!(", skipped {}", self.rows_skipped));
                }
                s
            }
            ImportOutcome::Cancelled => "Import cancelled; nothing was written".into(),
            ImportOutcome::Failed(f) => format!("Import failed; nothing was written ({f})"),
        }
    }
}

/// Setup errors of readers / preview.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ImportError {
    #[error("cannot read {path}: {message}")]
    Io { path: String, message: String },
    #[error("{}", .0.message)]
    Read(ReadError),
}

impl ImportError {
    pub(crate) fn io(path: &Path, e: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        }
    }
}
