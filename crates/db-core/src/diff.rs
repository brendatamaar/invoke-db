//! Schema diff between two `SchemaCache`s + SQL preview generator (Phase 7, child 3).
//!
//! Pure and Sans-I/O: [`diff_schemas`] compares one schema of a SOURCE cache with
//! one schema of a TARGET cache, and [`render_diff_sql`] turns the resulting
//! [`SchemaDiff`] into the migration that makes TARGET look like SOURCE.
//!
//! What is compared (limited to what the drivers load into `SchemaCache`):
//!
//! * tables added / removed / changed;
//! * per table: columns added / removed / changed (type, nullability, default),
//!   column order (optional), primary key, foreign keys (matched by structure,
//!   names optional);
//! * views / materialized views added / removed / changed (column shape only —
//!   view definitions are not part of the cache, so creating a view is always a
//!   `-- manual` step).
//!
//! The SQL is emitted in a safe order (drop FKs → drop PKs → drop views → drop /
//! alter columns → drop tables → create tables → add columns → add PKs → add
//! FKs), with dialect-correct quoting via [`db_sql::dialect::quote_ident`].
//! SQLite cannot `ALTER` most things, so changed SQLite tables are rebuilt with
//! the documented create-copy-drop-rename procedure (flagged destructive).

use std::collections::{BTreeMap, BTreeSet};

use db_sql::dialect::{Dialect, quote_ident};

use crate::driver::DbEngine;
use crate::schema::{ColumnInfo, ForeignKeyInfo, ObjectKind, SchemaCache, TableInfo};

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Knobs for [`diff_schemas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffOptions {
    /// Engine the SOURCE cache was loaded from.
    pub source_engine: DbEngine,
    /// Engine the TARGET cache was loaded from (and the SQL is generated for).
    pub target_engine: DbEngine,
    /// Match table / column names case-sensitively.
    pub case_sensitive: bool,
    /// Ignore differences in column order (default `true`).
    pub ignore_column_order: bool,
    /// Normalize type aliases (`int4` = `integer`, display widths, …).
    pub normalize_types: bool,
    /// Compare column defaults.
    pub compare_defaults: bool,
    /// Treat a foreign key whose name differs (but structure matches) as changed.
    pub compare_constraint_names: bool,
    /// Compare views / materialized views.
    pub include_views: bool,
}

impl DiffOptions {
    /// Sensible defaults for comparing `source_engine` with `target_engine`.
    pub fn new(source_engine: DbEngine, target_engine: DbEngine) -> Self {
        Self {
            source_engine,
            target_engine,
            case_sensitive: identifiers_case_sensitive(source_engine)
                && identifiers_case_sensitive(target_engine),
            ignore_column_order: true,
            normalize_types: true,
            compare_defaults: true,
            compare_constraint_names: false,
            include_views: true,
        }
    }

    /// Source and target engines differ (types are only comparable by family).
    pub fn is_cross_engine(&self) -> bool {
        self.source_engine != self.target_engine
    }
}

/// Whether identifiers of `engine` should be matched case-sensitively by default.
///
/// PostgreSQL quoted identifiers are case-sensitive. MySQL column names are
/// case-insensitive and table names depend on `lower_case_table_names`
/// (insensitive on Windows, the primary target). SQLite is case-insensitive.
pub fn identifiers_case_sensitive(engine: DbEngine) -> bool {
    matches!(engine, DbEngine::Postgres)
}

/// SQL dialect used to quote identifiers for `engine`.
pub fn dialect_for(engine: DbEngine) -> Dialect {
    match engine {
        DbEngine::Postgres => Dialect::Postgres,
        DbEngine::MySql => Dialect::MySql,
        DbEngine::Sqlite => Dialect::Sqlite,
    }
}

fn engine_name(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PostgreSQL",
        DbEngine::MySql => "MySQL",
        DbEngine::Sqlite => "SQLite",
    }
}

// ---------------------------------------------------------------------------
// Diff model
// ---------------------------------------------------------------------------

/// A column present on both sides whose definition differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnChange {
    /// Column name on the target side.
    pub name: String,
    pub source: ColumnInfo,
    pub target: ColumnInfo,
    pub type_changed: bool,
    pub nullability_changed: bool,
    pub default_changed: bool,
    /// The type change may lose data (not a known widening).
    pub narrowing: bool,
}

/// Primary-key columns (ordinal order) on each side; empty = no primary key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryKeyChange {
    pub source_columns: Vec<String>,
    pub target_columns: Vec<String>,
}

/// A foreign key matched on both sides (by name) whose definition differs,
/// or (with `compare_constraint_names`) whose name differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyChange {
    pub source: ForeignKeyInfo,
    pub target: ForeignKeyInfo,
}

/// Differences of one table present on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDiff {
    /// Table name on the target side (what the SQL refers to).
    pub name: String,
    pub source: TableInfo,
    pub target: TableInfo,
    /// In source only (source ordinal order).
    pub columns_added: Vec<ColumnInfo>,
    /// In target only (target ordinal order).
    pub columns_removed: Vec<ColumnInfo>,
    /// On both sides but different (source ordinal order).
    pub columns_changed: Vec<ColumnChange>,
    /// Common columns appear in a different relative order (only when
    /// `ignore_column_order` is off).
    pub column_order_changed: bool,
    pub primary_key: Option<PrimaryKeyChange>,
    pub foreign_keys_added: Vec<ForeignKeyInfo>,
    pub foreign_keys_removed: Vec<ForeignKeyInfo>,
    pub foreign_keys_changed: Vec<ForeignKeyChange>,
}

impl TableDiff {
    /// No difference at all.
    pub fn is_empty(&self) -> bool {
        self.columns_added.is_empty()
            && self.columns_removed.is_empty()
            && self.columns_changed.is_empty()
            && !self.column_order_changed
            && self.primary_key.is_none()
            && self.foreign_keys_added.is_empty()
            && self.foreign_keys_removed.is_empty()
            && self.foreign_keys_changed.is_empty()
    }

    /// Number of individual changes (for badges).
    pub fn change_count(&self) -> usize {
        self.columns_added.len()
            + self.columns_removed.len()
            + self.columns_changed.len()
            + usize::from(self.column_order_changed)
            + usize::from(self.primary_key.is_some())
            + self.foreign_keys_added.len()
            + self.foreign_keys_removed.len()
            + self.foreign_keys_changed.len()
    }
}

/// A view on both sides whose column shape differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewChange {
    pub name: String,
    pub source: TableInfo,
    pub target: TableInfo,
}

/// Result of [`diff_schemas`]. All lists are deterministically ordered by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiff {
    pub options: DiffOptions,
    pub source_schema: String,
    pub target_schema: String,
    /// Source and target engines differ (types compared by family).
    pub cross_engine: bool,
    /// Tables only in source (→ `CREATE TABLE`).
    pub tables_added: Vec<TableInfo>,
    /// Tables only in target (→ `DROP TABLE`).
    pub tables_removed: Vec<TableInfo>,
    pub tables_changed: Vec<TableDiff>,
    /// Target-side names of tables that are identical.
    pub tables_unchanged: Vec<String>,
    pub views_added: Vec<TableInfo>,
    pub views_removed: Vec<TableInfo>,
    pub views_changed: Vec<ViewChange>,
    /// Target-side foreign keys that match the source exactly (needed to
    /// temporarily drop / re-add FKs around column type changes).
    pub retained_foreign_keys: Vec<ForeignKeyInfo>,
    pub warnings: Vec<String>,
}

impl SchemaDiff {
    pub fn source_engine(&self) -> DbEngine {
        self.options.source_engine
    }

    pub fn target_engine(&self) -> DbEngine {
        self.options.target_engine
    }

    /// No structural difference (warnings and unchanged tables are ignored).
    pub fn is_empty(&self) -> bool {
        self.tables_added.is_empty()
            && self.tables_removed.is_empty()
            && self.tables_changed.is_empty()
            && self.views_added.is_empty()
            && self.views_removed.is_empty()
            && self.views_changed.is_empty()
    }

    /// Counts for summary badges.
    pub fn summary(&self) -> DiffSummary {
        DiffSummary {
            tables_added: self.tables_added.len(),
            tables_removed: self.tables_removed.len(),
            tables_changed: self.tables_changed.len(),
            tables_unchanged: self.tables_unchanged.len(),
            views_added: self.views_added.len(),
            views_removed: self.views_removed.len(),
            views_changed: self.views_changed.len(),
        }
    }

    /// Find a changed table by its target-side name (case-insensitive).
    pub fn changed_table(&self, name: &str) -> Option<&TableDiff> {
        self.tables_changed
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }
}

/// Counts of a [`SchemaDiff`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub tables_added: usize,
    pub tables_removed: usize,
    pub tables_changed: usize,
    pub tables_unchanged: usize,
    pub views_added: usize,
    pub views_removed: usize,
    pub views_changed: usize,
}

// ---------------------------------------------------------------------------
// Type normalization
// ---------------------------------------------------------------------------

/// Canonical (normalized) form of a column type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonType {
    pub base: String,
    pub args: Vec<String>,
    pub unsigned: bool,
    pub array_dims: usize,
}

impl std::fmt::Display for CanonType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.base)?;
        if !self.args.is_empty() {
            write!(f, "({})", self.args.join(","))?;
        }
        if self.unsigned {
            f.write_str(" unsigned")?;
        }
        for _ in 0..self.array_dims {
            f.write_str("[]")?;
        }
        Ok(())
    }
}

fn parse_type(raw: &str) -> CanonType {
    let lower = raw.trim().to_ascii_lowercase();
    let mut s = lower.as_str();
    let mut array_dims = 0;
    loop {
        let t = s.trim_end();
        if let Some(rest) = t.strip_suffix("[]") {
            s = rest;
            array_dims += 1;
        } else {
            s = t;
            break;
        }
    }
    let (base_text, args) = match s.find('(') {
        Some(open) => match s[open..].rfind(')') {
            Some(rel) => {
                let close = open + rel;
                let inner = &s[open + 1..close];
                let args = split_type_args(inner);
                (format!("{} {}", &s[..open], &s[close + 1..]), args)
            }
            None => (s.to_string(), Vec::new()),
        },
        None => (s.to_string(), Vec::new()),
    };
    let mut unsigned = false;
    let words: Vec<&str> = base_text
        .split_whitespace()
        .filter(|w| match *w {
            "unsigned" => {
                unsigned = true;
                false
            }
            // ZEROFILL is display-only (and implies UNSIGNED in MySQL).
            "zerofill" => {
                unsigned = true;
                false
            }
            "signed" => false,
            _ => true,
        })
        .collect();
    CanonType {
        base: words.join(" "),
        args,
        unsigned,
        array_dims,
    }
}

/// Split `a, b` type arguments on top-level commas (quotes respected).
fn split_type_args(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in inner.chars() {
        match c {
            '\'' => {
                in_quote = !in_quote;
                cur.push(c);
            }
            ',' if !in_quote => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() || !out.is_empty() {
        out.push(cur.trim().to_string());
    }
    out.retain(|a| !a.is_empty());
    out
}

fn alias_base(engine: DbEngine, base: &str) -> String {
    let mapped = match base {
        "int" | "integer" | "int4" => "integer",
        "int8" | "bigint" => "bigint",
        "int2" | "smallint" => "smallint",
        "character varying" | "varchar" => "varchar",
        "character" | "char" | "bpchar" => "char",
        "bool" | "boolean" => "boolean",
        "float8" | "double precision" | "double" => "double precision",
        "float4" => "real",
        "real" => match engine {
            // MySQL REAL is DOUBLE unless REAL_AS_FLOAT.
            DbEngine::MySql => "double precision",
            _ => "real",
        },
        "float" => match engine {
            DbEngine::Postgres => "double precision",
            _ => "real",
        },
        "decimal" | "numeric" | "dec" | "fixed" => "numeric",
        "timestamp without time zone" | "timestamp" => "timestamp",
        "timestamp with time zone" | "timestamptz" => "timestamptz",
        "time without time zone" | "time" => "time",
        "time with time zone" | "timetz" => "timetz",
        "bit varying" | "varbit" => "varbit",
        "serial" | "serial4" if engine == DbEngine::Postgres => "integer",
        "bigserial" | "serial8" if engine == DbEngine::Postgres => "bigint",
        "smallserial" | "serial2" if engine == DbEngine::Postgres => "smallint",
        other => other,
    };
    mapped.to_string()
}

fn is_int_base(base: &str) -> bool {
    matches!(
        base,
        "tinyint" | "smallint" | "mediumint" | "integer" | "bigint"
    )
}

fn canonical_type(engine: DbEngine, raw: &str, family: bool) -> CanonType {
    let mut t = parse_type(raw);
    if engine == DbEngine::Sqlite && !family {
        // SQLite declared types are free-form; `INT` and `INTEGER` differ
        // semantically (`INTEGER PRIMARY KEY` aliases the rowid), so only
        // case / whitespace are normalized.
        return t;
    }
    t.base = alias_base(engine, &t.base);
    if engine == DbEngine::MySql {
        if t.base == "boolean" && !family {
            t.base = "tinyint".into();
            t.args = vec!["1".into()];
        }
        if is_int_base(&t.base) && !(t.base == "tinyint" && t.args == ["1"]) {
            // Display widths (`int(11)`) carry no storage meaning.
            t.args.clear();
        }
        if t.base == "numeric" && t.args.is_empty() {
            t.args = vec!["10".into(), "0".into()];
        }
        if matches!(t.base.as_str(), "datetime" | "timestamp" | "time") && t.args == ["0"] {
            t.args.clear();
        }
    }
    if engine == DbEngine::Postgres
        && matches!(
            t.base.as_str(),
            "timestamp" | "timestamptz" | "time" | "timetz"
        )
        && t.args == ["6"]
    {
        t.args.clear();
    }
    if t.base == "numeric" && t.args.len() == 1 {
        t.args.push("0".into());
    }
    if t.base == "char" && t.args.is_empty() && engine != DbEngine::Sqlite {
        t.args.push("1".into());
    }
    if family {
        t.unsigned = false;
        if t.base == "tinyint" && t.args == ["1"] {
            t.base = "boolean".into();
            t.args.clear();
        }
        let folded = match t.base.as_str() {
            "datetime" => Some("timestamp"),
            "tinytext" | "mediumtext" | "longtext" | "text" | "clob" => Some("text"),
            "tinyblob" | "mediumblob" | "longblob" | "blob" | "bytea" => Some("blob"),
            "jsonb" | "json" => Some("json"),
            "tinyint" => Some("smallint"),
            "mediumint" => Some("integer"),
            _ => None,
        };
        if let Some(f) = folded {
            t.base = f.into();
        }
        if is_int_base(&t.base)
            || matches!(
                t.base.as_str(),
                "text" | "blob" | "json" | "double precision" | "real" | "boolean"
            )
        {
            t.args.clear();
        }
    }
    t
}

/// Normalized type string for same-engine comparison
/// (`int4` → `integer`, `character varying(255)` → `varchar(255)`,
/// MySQL `int(11)` → `integer`, …).
pub fn normalize_type(engine: DbEngine, raw: &str) -> String {
    canonical_type(engine, raw, false).to_string()
}

/// Engine-neutral type family used for cross-engine comparison
/// (`datetime` ≈ `timestamp`, `tinyint(1)` ≈ `boolean`, `longtext` ≈ `text`, …).
pub fn type_family(engine: DbEngine, raw: &str) -> String {
    canonical_type(engine, raw, true).to_string()
}

fn int_rank(base: &str) -> u8 {
    match base {
        "tinyint" => 1,
        "smallint" => 2,
        "mediumint" => 3,
        "integer" => 4,
        "bigint" => 5,
        _ => 0,
    }
}

fn int_digits(base: &str) -> u32 {
    match base {
        "tinyint" => 3,
        "smallint" => 5,
        "mediumint" => 8,
        "integer" => 10,
        "bigint" => 20,
        _ => u32::MAX,
    }
}

/// Character capacity; `None` = unbounded, `Some(None)` = not a string type.
fn string_capacity(t: &CanonType) -> Option<Option<u64>> {
    let n = t.args.first().and_then(|a| a.parse::<u64>().ok());
    match t.base.as_str() {
        "varchar" | "char" | "character varying" | "nvarchar" | "nchar" => Some(n),
        "text" | "longtext" | "clob" => Some(None),
        "tinytext" => Some(Some(255)),
        "mediumtext" => Some(Some(16_777_215)),
        _ => None,
    }
}

fn numeric_ps(t: &CanonType) -> Option<(u32, u32)> {
    let p = t.args.first()?.parse().ok()?;
    let s = t.args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((p, s))
}

/// Whether changing `from` → `to` is a known lossless widening.
fn is_widening(from: &CanonType, to: &CanonType) -> bool {
    if from == to {
        return true;
    }
    if from.array_dims != to.array_dims {
        return false;
    }
    let (rf, rt) = (int_rank(&from.base), int_rank(&to.base));
    if rf > 0 && rt > 0 {
        return match (from.unsigned, to.unsigned) {
            (a, b) if a == b => rt >= rf,
            // unsigned → strictly larger signed type keeps every value.
            (true, false) => rt > rf,
            // signed → unsigned loses negatives.
            _ => false,
        };
    }
    if rf > 0 && to.base == "numeric" {
        return match numeric_ps(to) {
            Some((p, s)) => p.saturating_sub(s) >= int_digits(&from.base),
            None => true,
        };
    }
    if let (Some(cf), Some(ct)) = (string_capacity(from), string_capacity(to)) {
        return match (cf, ct) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => b >= a,
        };
    }
    if from.base == "numeric" && to.base == "numeric" {
        return match (numeric_ps(from), numeric_ps(to)) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some((p1, s1)), Some((p2, s2))) => s2 >= s1 && p2 - s2.min(p2) >= p1 - s1.min(p1),
        };
    }
    if from.base == "real" && to.base == "double precision" {
        return true;
    }
    if from.base == "date" && matches!(to.base.as_str(), "timestamp" | "datetime") {
        return true;
    }
    false
}

/// Engine-aware type equality following `opts`.
fn types_equal(opts: &DiffOptions, source: &str, target: &str) -> bool {
    if !opts.normalize_types {
        return source.trim().eq_ignore_ascii_case(target.trim());
    }
    if opts.is_cross_engine() {
        type_family(opts.source_engine, source) == type_family(opts.target_engine, target)
    } else {
        normalize_type(opts.source_engine, source) == normalize_type(opts.target_engine, target)
    }
}

/// `target` (existing) → `source` (wanted) may lose data.
fn type_change_narrows(opts: &DiffOptions, source: &str, target: &str) -> bool {
    let family = opts.is_cross_engine();
    let from = canonical_type(opts.target_engine, target, family);
    let to = canonical_type(opts.source_engine, source, family);
    !is_widening(&from, &to)
}

/// Translate a source type spelling to the target engine.
/// Returns `(type, exact)`; `exact == false` means review is advisable.
pub fn translate_type(from: DbEngine, to: DbEngine, raw: &str) -> (String, bool) {
    if from == to {
        return (raw.trim().to_string(), true);
    }
    let fam = canonical_type(from, raw, true);
    let args = |t: &CanonType| {
        if t.args.is_empty() {
            String::new()
        } else {
            format!("({})", t.args.join(","))
        }
    };
    let src = parse_type(raw);
    let unsigned = src.unsigned || raw.to_ascii_lowercase().contains("unsigned");
    let a = args(&fam);
    let (ty, exact): (String, bool) = match (fam.base.as_str(), to) {
        ("integer", DbEngine::Postgres) if unsigned => ("bigint".into(), false),
        ("integer", DbEngine::Postgres) => ("integer".into(), true),
        ("integer", DbEngine::MySql) => ("int".into(), true),
        ("integer", DbEngine::Sqlite) => ("INTEGER".into(), true),
        ("bigint", DbEngine::Sqlite) => ("INTEGER".into(), true),
        ("bigint", _) => ("bigint".into(), !unsigned),
        ("smallint", DbEngine::Sqlite) => ("INTEGER".into(), true),
        ("smallint", _) => ("smallint".into(), true),
        ("varchar", DbEngine::MySql) if fam.args.is_empty() => ("longtext".into(), false),
        ("varchar", DbEngine::Sqlite) => (format!("VARCHAR{a}"), true),
        ("varchar", _) => (format!("varchar{a}"), true),
        ("char", DbEngine::Sqlite) => (format!("CHAR{a}"), true),
        ("char", _) => (format!("char{a}"), true),
        ("text", DbEngine::Postgres) => ("text".into(), true),
        ("text", DbEngine::MySql) => ("longtext".into(), true),
        ("text", DbEngine::Sqlite) => ("TEXT".into(), true),
        ("boolean", DbEngine::Postgres) => ("boolean".into(), true),
        ("boolean", DbEngine::MySql) => ("tinyint(1)".into(), true),
        ("boolean", DbEngine::Sqlite) => ("BOOLEAN".into(), true),
        ("double precision", DbEngine::Postgres) => ("double precision".into(), true),
        ("double precision", DbEngine::MySql) => ("double".into(), true),
        ("real", DbEngine::Postgres) => ("real".into(), true),
        ("real", DbEngine::MySql) => ("float".into(), true),
        ("double precision" | "real", DbEngine::Sqlite) => ("REAL".into(), true),
        ("numeric", DbEngine::MySql) => (format!("decimal{a}"), true),
        ("numeric", DbEngine::Sqlite) => (format!("NUMERIC{a}"), true),
        ("numeric", _) => (format!("numeric{a}"), true),
        ("timestamp", DbEngine::Postgres) => (format!("timestamp{a}"), true),
        ("timestamp", DbEngine::MySql) => (format!("datetime{a}"), true),
        ("timestamptz", DbEngine::Postgres) => (format!("timestamptz{a}"), true),
        ("timestamptz", DbEngine::MySql) => (format!("timestamp{a}"), false),
        ("timestamp" | "timestamptz", DbEngine::Sqlite) => ("TIMESTAMP".into(), true),
        ("date", DbEngine::Sqlite) => ("DATE".into(), true),
        ("date", _) => ("date".into(), true),
        ("time" | "timetz", DbEngine::Sqlite) => ("TIME".into(), true),
        ("time" | "timetz", _) => (format!("time{a}"), fam.base == "time"),
        ("json", DbEngine::Postgres) => ("jsonb".into(), true),
        ("json", DbEngine::MySql) => ("json".into(), true),
        ("json", DbEngine::Sqlite) => ("TEXT".into(), false),
        ("blob", DbEngine::Postgres) => ("bytea".into(), true),
        ("blob", DbEngine::MySql) => ("longblob".into(), true),
        ("blob", DbEngine::Sqlite) => ("BLOB".into(), true),
        ("uuid", DbEngine::Postgres) => ("uuid".into(), true),
        ("uuid", DbEngine::MySql) => ("char(36)".into(), false),
        ("uuid", DbEngine::Sqlite) => ("TEXT".into(), false),
        _ => (raw.trim().to_string(), false),
    };
    (ty, exact && fam.array_dims == 0)
}

// ---------------------------------------------------------------------------
// Default normalization
// ---------------------------------------------------------------------------

/// Classified column default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultValue {
    /// Sequence / auto-increment default (`nextval(...)`).
    AutoIncrement,
    /// `CURRENT_TIMESTAMP`-style keyword (canonical lower case).
    Keyword(String),
    /// Numeric literal.
    Number(String),
    Bool(bool),
    /// String literal (unescaped).
    Str(String),
    /// Anything else, verbatim.
    Expr(String),
}

fn is_number_literal(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut dots = 0;
    let mut digits = 0;
    for c in mantissa.chars() {
        match c {
            '0'..='9' => digits += 1,
            '.' => dots += 1,
            _ => return false,
        }
    }
    if digits == 0 || dots > 1 {
        return false;
    }
    match exp {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['-', '+']).unwrap_or(e);
            !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
        }
    }
}

fn canonical_number(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix('+').unwrap_or(s);
    if s.contains('.') && !s.contains(['e', 'E']) {
        let t = s.trim_end_matches('0').trim_end_matches('.');
        if t.is_empty() || t == "-" {
            return "0".into();
        }
        return t.to_string();
    }
    s.to_string()
}

/// Parse a single `'...'` literal (with `''` escapes) spanning the whole input.
fn parse_quoted_literal(s: &str) -> Option<String> {
    let inner = s.strip_prefix('\'')?.strip_suffix('\'')?;
    if s.len() < 2 {
        return None;
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn keyword_default(s: &str) -> Option<String> {
    let l = s.trim().to_ascii_lowercase();
    let l = l.split_whitespace().collect::<String>();
    let canon = match l.as_str() {
        "now()" | "current_timestamp" | "current_timestamp()" | "transaction_timestamp()" => {
            "current_timestamp".to_string()
        }
        "current_date" | "curdate()" | "current_date()" => "current_date".to_string(),
        "current_time" | "curtime()" | "current_time()" => "current_time".to_string(),
        "localtimestamp" | "localtimestamp()" => "localtimestamp".to_string(),
        "localtime" | "localtime()" => "localtime".to_string(),
        other => {
            let base = other.split('(').next().unwrap_or("");
            let rest = &other[base.len()..];
            let is_precision = rest.len() > 2
                && rest.starts_with('(')
                && rest.ends_with(')')
                && rest[1..rest.len() - 1].chars().all(|c| c.is_ascii_digit());
            if is_precision
                && matches!(
                    base,
                    "current_timestamp" | "now" | "localtimestamp" | "current_time" | "localtime"
                )
            {
                let base = if base == "now" {
                    "current_timestamp"
                } else {
                    base
                };
                format!("{base}{rest}")
            } else {
                return None;
            }
        }
    };
    Some(canon)
}

/// Position of the last top-level `::` cast outside quotes/parentheses.
fn last_top_level_cast(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut found = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote {
            if b == b'\'' {
                in_quote = false;
            }
        } else {
            match b {
                b'\'' => in_quote = true,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b':' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                    found = Some(i);
                    i += 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    found
}

fn strip_wrapping_parens(s: &str) -> &str {
    let mut s = s.trim();
    loop {
        if !(s.starts_with('(') && s.ends_with(')')) {
            return s;
        }
        // Only strip when the first '(' closes at the very end.
        let mut depth = 0i32;
        let mut in_quote = false;
        let mut closes_at_end = true;
        for (i, c) in s.char_indices() {
            if in_quote {
                if c == '\'' {
                    in_quote = false;
                }
                continue;
            }
            match c {
                '\'' => in_quote = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i != s.len() - 1 {
                        closes_at_end = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !closes_at_end {
            return s;
        }
        s = s[1..s.len() - 1].trim();
    }
}

fn strip_pg_casts(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(i) = last_top_level_cast(s) {
        s = s[..i].trim();
        s = strip_wrapping_parens(s);
    }
    s
}

fn is_function_call(s: &str) -> bool {
    let Some(open) = s.find('(') else {
        return false;
    };
    let name = &s[..open];
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && s.ends_with(')')
}

/// MySQL types whose `COLUMN_DEFAULT` is reported as an unquoted string.
fn mysql_string_like(data_type: &str) -> bool {
    let base = parse_type(data_type).base;
    let first = base.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "char"
            | "varchar"
            | "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
            | "enum"
            | "set"
            | "date"
            | "datetime"
            | "timestamp"
            | "time"
            | "year"
            | "binary"
            | "varbinary"
            | "tinyblob"
            | "blob"
            | "mediumblob"
            | "longblob"
            | "json"
    )
}

/// Classify a raw default as reported by `engine`'s metadata loader.
pub fn parse_default(engine: DbEngine, raw: Option<&str>, data_type: &str) -> Option<DefaultValue> {
    let raw = raw?;
    let trimmed = raw.trim();
    if engine == DbEngine::MySql {
        // MySQL 8 reports string defaults unquoted (an empty string is `""`).
        if let Some(k) = keyword_default(trimmed) {
            return Some(DefaultValue::Keyword(k));
        }
        if let Some(s) = parse_quoted_literal(trimmed) {
            return Some(DefaultValue::Str(s));
        }
        if mysql_string_like(data_type) {
            if is_function_call(trimmed) {
                return Some(DefaultValue::Expr(trimmed.to_string()));
            }
            return Some(DefaultValue::Str(raw.to_string()));
        }
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
            return None;
        }
        if is_number_literal(trimmed) {
            return Some(DefaultValue::Number(canonical_number(trimmed)));
        }
        return Some(DefaultValue::Expr(trimmed.to_string()));
    }
    if trimmed.is_empty() {
        return None;
    }
    let value = if engine == DbEngine::Postgres {
        if trimmed.to_ascii_lowercase().starts_with("nextval(") {
            return Some(DefaultValue::AutoIncrement);
        }
        strip_pg_casts(trimmed)
    } else {
        trimmed
    };
    if value.eq_ignore_ascii_case("null") {
        return None;
    }
    if let Some(s) = parse_quoted_literal(value) {
        return Some(DefaultValue::Str(s));
    }
    if value.eq_ignore_ascii_case("true") {
        return Some(DefaultValue::Bool(true));
    }
    if value.eq_ignore_ascii_case("false") {
        return Some(DefaultValue::Bool(false));
    }
    let unwrapped = strip_wrapping_parens(value);
    if is_number_literal(unwrapped) {
        return Some(DefaultValue::Number(canonical_number(unwrapped)));
    }
    if let Some(k) = keyword_default(unwrapped) {
        return Some(DefaultValue::Keyword(k));
    }
    Some(DefaultValue::Expr(trimmed.to_string()))
}

/// Canonical comparison key of a default (`None` = no default).
pub fn default_key(value: Option<&DefaultValue>) -> Option<String> {
    Some(match value? {
        DefaultValue::AutoIncrement => "<auto-increment>".into(),
        DefaultValue::Keyword(k) => k.clone(),
        DefaultValue::Number(n) => canonical_number(n),
        DefaultValue::Bool(b) => if *b { "1" } else { "0" }.into(),
        DefaultValue::Str(s) if is_number_literal(s.trim()) => canonical_number(s),
        DefaultValue::Str(s) => format!("'{s}'"),
        DefaultValue::Expr(e) => e.split_whitespace().collect::<Vec<_>>().join(" "),
    })
}

fn column_default(engine: DbEngine, col: &ColumnInfo) -> Option<DefaultValue> {
    parse_default(engine, col.default_expr.as_deref(), &col.data_type)
}

fn quote_string_literal(engine: DbEngine, s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' if engine == DbEngine::MySql => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Render a default for `target`. `target_type` is the type the column will
/// have on the target. Returns `None` for no `DEFAULT` clause.
fn render_default(
    target: DbEngine,
    source: DbEngine,
    value: &DefaultValue,
    target_type: &str,
) -> Option<String> {
    let target_is_bool = canonical_type(target, target_type, true).base == "boolean";
    Some(match value {
        DefaultValue::AutoIncrement => return None,
        DefaultValue::Keyword(k) => {
            let up = k.to_ascii_uppercase();
            match target {
                DbEngine::MySql
                    if !(k.starts_with("current_timestamp")
                        || k.starts_with("localtimestamp")
                        || k.starts_with("localtime")) =>
                {
                    format!("({up})")
                }
                DbEngine::Sqlite if k.starts_with("current_timestamp") => {
                    "CURRENT_TIMESTAMP".into()
                }
                _ => up,
            }
        }
        DefaultValue::Number(n) => {
            if target == DbEngine::Postgres && target_is_bool && (n == "0" || n == "1") {
                if n == "1" { "true" } else { "false" }.into()
            } else {
                n.clone()
            }
        }
        DefaultValue::Bool(b) => {
            if target == DbEngine::Postgres && target_is_bool {
                if *b { "true" } else { "false" }.into()
            } else {
                if *b { "1" } else { "0" }.into()
            }
        }
        DefaultValue::Str(s) => quote_string_literal(target, s),
        DefaultValue::Expr(e) => {
            if target == DbEngine::MySql && source == DbEngine::MySql && !e.starts_with('(') {
                format!("({e})")
            } else {
                e.clone()
            }
        }
    })
}

// ---------------------------------------------------------------------------
// diff_schemas
// ---------------------------------------------------------------------------

struct Keyer {
    case_sensitive: bool,
}

impl Keyer {
    fn key(&self, s: &str) -> String {
        if self.case_sensitive {
            s.to_string()
        } else {
            s.to_ascii_lowercase()
        }
    }

    fn keys(&self, v: &[String]) -> Vec<String> {
        v.iter().map(|s| self.key(s)).collect()
    }
}

fn is_local_schema(fk_schema: &str, side_schema: &str) -> bool {
    fk_schema.is_empty() || fk_schema.eq_ignore_ascii_case(side_schema)
}

type FkSignature = (Vec<String>, String, String, Vec<String>);

fn fk_signature(k: &Keyer, fk: &ForeignKeyInfo, side_schema: &str) -> FkSignature {
    let schema = if is_local_schema(&fk.target_schema, side_schema) {
        String::new()
    } else {
        k.key(&fk.target_schema)
    };
    (
        k.keys(&fk.source_columns),
        schema,
        k.key(&fk.target_table),
        k.keys(&fk.target_columns),
    )
}

fn pk_columns(table: &TableInfo) -> Vec<String> {
    let mut cols: Vec<&ColumnInfo> = table.columns.iter().filter(|c| c.is_primary_key).collect();
    cols.sort_by_key(|c| c.ordinal);
    cols.into_iter().map(|c| c.name.clone()).collect()
}

fn sorted_columns(table: &TableInfo) -> Vec<&ColumnInfo> {
    let mut cols: Vec<&ColumnInfo> = table.columns.iter().collect();
    cols.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.name.cmp(&b.name)));
    cols
}

/// Compare `source_schema` of `source` with `target_schema` of `target`.
///
/// The result describes how TARGET differs from SOURCE: "added" = present in
/// source only (to be created on the target), "removed" = present in target
/// only (to be dropped).
pub fn diff_schemas(
    source: &SchemaCache,
    source_schema: &str,
    target: &SchemaCache,
    target_schema: &str,
    options: &DiffOptions,
) -> SchemaDiff {
    let k = Keyer {
        case_sensitive: options.case_sensitive,
    };
    let mut diff = SchemaDiff {
        options: *options,
        source_schema: source_schema.to_string(),
        target_schema: target_schema.to_string(),
        cross_engine: options.is_cross_engine(),
        tables_added: Vec::new(),
        tables_removed: Vec::new(),
        tables_changed: Vec::new(),
        tables_unchanged: Vec::new(),
        views_added: Vec::new(),
        views_removed: Vec::new(),
        views_changed: Vec::new(),
        retained_foreign_keys: Vec::new(),
        warnings: Vec::new(),
    };
    if diff.cross_engine {
        diff.warnings.push(format!(
            "Cross-engine comparison ({} → {}): types are compared by family and translated; \
             review the generated SQL carefully.",
            engine_name(options.source_engine),
            engine_name(options.target_engine)
        ));
    }

    let src_tables: BTreeMap<String, &TableInfo> = source
        .list_tables(source_schema)
        .into_iter()
        .map(|t| (k.key(&t.name), t))
        .collect();
    let tgt_tables: BTreeMap<String, &TableInfo> = target
        .list_tables(target_schema)
        .into_iter()
        .map(|t| (k.key(&t.name), t))
        .collect();

    for (key, s) in &src_tables {
        match tgt_tables.get(key) {
            None => diff.tables_added.push((*s).clone()),
            Some(t) => {
                let (td, retained) = diff_table(&k, options, s, source_schema, t, target_schema);
                diff.retained_foreign_keys.extend(retained);
                if td.is_empty() {
                    diff.tables_unchanged.push(t.name.clone());
                } else {
                    diff.tables_changed.push(td);
                }
            }
        }
    }
    for (key, t) in &tgt_tables {
        if !src_tables.contains_key(key) {
            diff.tables_removed.push((*t).clone());
        }
    }

    if options.include_views {
        let src_views: BTreeMap<String, &TableInfo> = source
            .list_views(source_schema)
            .into_iter()
            .map(|t| (k.key(&t.name), t))
            .collect();
        let tgt_views: BTreeMap<String, &TableInfo> = target
            .list_views(target_schema)
            .into_iter()
            .map(|t| (k.key(&t.name), t))
            .collect();
        for (key, s) in &src_views {
            match tgt_views.get(key) {
                None => diff.views_added.push((*s).clone()),
                Some(t) => {
                    if view_shape_differs(&k, options, s, t) {
                        diff.views_changed.push(ViewChange {
                            name: t.name.clone(),
                            source: (*s).clone(),
                            target: (*t).clone(),
                        });
                    }
                }
            }
        }
        for (key, t) in &tgt_views {
            if !src_views.contains_key(key) {
                diff.views_removed.push((*t).clone());
            }
        }
    }

    if src_tables.is_empty() && source.list_views(source_schema).is_empty() {
        diff.warnings.push(format!(
            "Source schema \"{source_schema}\" has no tables or views (not loaded?)."
        ));
    }
    diff
}

fn view_shape_differs(k: &Keyer, opts: &DiffOptions, s: &TableInfo, t: &TableInfo) -> bool {
    let sc = sorted_columns(s);
    let tc = sorted_columns(t);
    sc.len() != tc.len()
        || sc.iter().zip(tc.iter()).any(|(a, b)| {
            k.key(&a.name) != k.key(&b.name) || !types_equal(opts, &a.data_type, &b.data_type)
        })
}

fn diff_table(
    k: &Keyer,
    opts: &DiffOptions,
    s: &TableInfo,
    source_schema: &str,
    t: &TableInfo,
    target_schema: &str,
) -> (TableDiff, Vec<ForeignKeyInfo>) {
    let s_cols = sorted_columns(s);
    let t_cols = sorted_columns(t);
    let t_by_key: BTreeMap<String, &ColumnInfo> =
        t_cols.iter().map(|c| (k.key(&c.name), *c)).collect();
    let s_keys: BTreeSet<String> = s_cols.iter().map(|c| k.key(&c.name)).collect();

    let mut td = TableDiff {
        name: t.name.clone(),
        source: s.clone(),
        target: t.clone(),
        columns_added: Vec::new(),
        columns_removed: Vec::new(),
        columns_changed: Vec::new(),
        column_order_changed: false,
        primary_key: None,
        foreign_keys_added: Vec::new(),
        foreign_keys_removed: Vec::new(),
        foreign_keys_changed: Vec::new(),
    };

    for sc in &s_cols {
        let Some(tc) = t_by_key.get(&k.key(&sc.name)) else {
            td.columns_added.push((*sc).clone());
            continue;
        };
        let type_changed = !types_equal(opts, &sc.data_type, &tc.data_type);
        let nullability_changed = sc.nullable != tc.nullable;
        let default_changed = opts.compare_defaults
            && default_key(column_default(opts.source_engine, sc).as_ref())
                != default_key(column_default(opts.target_engine, tc).as_ref());
        if type_changed || nullability_changed || default_changed {
            td.columns_changed.push(ColumnChange {
                name: tc.name.clone(),
                source: (*sc).clone(),
                target: (*tc).clone(),
                type_changed,
                nullability_changed,
                default_changed,
                narrowing: type_changed && type_change_narrows(opts, &sc.data_type, &tc.data_type),
            });
        }
    }
    for tc in &t_cols {
        if !s_keys.contains(&k.key(&tc.name)) {
            td.columns_removed.push((*tc).clone());
        }
    }

    if !opts.ignore_column_order {
        let common_s: Vec<String> = s_cols
            .iter()
            .map(|c| k.key(&c.name))
            .filter(|n| t_by_key.contains_key(n))
            .collect();
        let common_t: Vec<String> = t_cols
            .iter()
            .map(|c| k.key(&c.name))
            .filter(|n| s_keys.contains(n))
            .collect();
        td.column_order_changed = common_s != common_t;
    }

    let s_pk = pk_columns(s);
    let t_pk = pk_columns(t);
    if k.keys(&s_pk) != k.keys(&t_pk) {
        td.primary_key = Some(PrimaryKeyChange {
            source_columns: s_pk,
            target_columns: t_pk,
        });
    }

    // Foreign keys: 1) exact structural match (+ name when compared),
    // 2) same name → changed, 3) same structure, different name → changed
    // (only reachable with `compare_constraint_names`), 4) leftovers.
    let mut s_fks: Vec<&ForeignKeyInfo> = s.foreign_keys.iter().collect();
    let mut t_fks: Vec<&ForeignKeyInfo> = t.foreign_keys.iter().collect();
    let sort_key =
        |fk: &&ForeignKeyInfo, schema: &str| (fk_signature(k, fk, schema), k.key(&fk.name));
    s_fks.sort_by_key(|fk| sort_key(fk, source_schema));
    t_fks.sort_by_key(|fk| sort_key(fk, target_schema));
    let mut t_used = vec![false; t_fks.len()];
    let mut s_left = Vec::new();
    let mut retained = Vec::new();
    for sfk in &s_fks {
        let sig = fk_signature(k, sfk, source_schema);
        let hit = t_fks.iter().enumerate().position(|(i, tfk)| {
            !t_used[i]
                && fk_signature(k, tfk, target_schema) == sig
                && (!opts.compare_constraint_names || k.key(&tfk.name) == k.key(&sfk.name))
        });
        match hit {
            Some(i) => {
                t_used[i] = true;
                retained.push(t_fks[i].clone());
            }
            None => s_left.push(*sfk),
        }
    }
    let mut s_unmatched = Vec::new();
    for sfk in s_left {
        let by_name = t_fks.iter().enumerate().position(|(i, tfk)| {
            !t_used[i] && !sfk.name.is_empty() && k.key(&tfk.name) == k.key(&sfk.name)
        });
        let by_sig = || {
            let sig = fk_signature(k, sfk, source_schema);
            t_fks
                .iter()
                .enumerate()
                .position(|(i, tfk)| !t_used[i] && fk_signature(k, tfk, target_schema) == sig)
        };
        match by_name.or_else(by_sig) {
            Some(i) => {
                t_used[i] = true;
                td.foreign_keys_changed.push(ForeignKeyChange {
                    source: sfk.clone(),
                    target: t_fks[i].clone(),
                });
            }
            None => s_unmatched.push(sfk.clone()),
        }
    }
    td.foreign_keys_added = s_unmatched;
    td.foreign_keys_removed = t_fks
        .iter()
        .zip(&t_used)
        .filter(|(_, used)| !**used)
        .map(|(fk, _)| (*fk).clone())
        .collect();

    (td, retained)
}

// ---------------------------------------------------------------------------
// SQL rendering
// ---------------------------------------------------------------------------

/// Category of a generated statement (also its phase in the script).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiffStatementKind {
    /// Session setting (SQLite `PRAGMA`s around table rebuilds).
    Pragma,
    DropForeignKey,
    DropPrimaryKey,
    DropView,
    DropColumn,
    AlterColumn,
    DropTable,
    CreateTable,
    AddColumn,
    AddPrimaryKey,
    AddForeignKey,
    /// One step of a SQLite create-copy-drop-rename table rebuild.
    RebuildTable,
    /// Comment-only step the user has to do by hand (`sql` is a `--` comment).
    Manual,
}

impl DiffStatementKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pragma => "pragma",
            Self::DropForeignKey => "drop fk",
            Self::DropPrimaryKey => "drop pk",
            Self::DropView => "drop view",
            Self::DropColumn => "drop column",
            Self::AlterColumn => "alter column",
            Self::DropTable => "drop table",
            Self::CreateTable => "create table",
            Self::AddColumn => "add column",
            Self::AddPrimaryKey => "add pk",
            Self::AddForeignKey => "add fk",
            Self::RebuildTable => "rebuild",
            Self::Manual => "manual",
        }
    }
}

/// One generated migration step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStatement {
    /// SQL without trailing `;` (for `Manual`, a `-- manual: …` comment).
    pub sql: String,
    pub kind: DiffStatementKind,
    /// Drops data or objects (DROP TABLE/COLUMN/VIEW, narrowing type change,
    /// SQLite rebuild).
    pub destructive: bool,
    /// Human note (limitations, preconditions).
    pub comment: Option<String>,
    /// Target-side table / view this statement belongs to.
    pub table: Option<String>,
}

impl DiffStatement {
    /// Whether this statement should be sent to the server.
    pub fn is_executable(&self) -> bool {
        self.kind != DiffStatementKind::Manual
    }
}

/// Knobs for [`render_diff_sql`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderOptions {
    /// Emit destructive statements (default `false`: they are omitted).
    pub include_destructive: bool,
}

impl RenderOptions {
    pub fn with_destructive(include_destructive: bool) -> Self {
        Self {
            include_destructive,
        }
    }
}

/// Join statements into an editor-ready script (`;`-terminated, comments
/// and `-- [DESTRUCTIVE]` markers included).
pub fn render_script(statements: &[DiffStatement]) -> String {
    let mut out = String::new();
    for st in statements {
        if let Some(c) = &st.comment {
            for line in c.lines() {
                out.push_str("-- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        if st.destructive {
            out.push_str("-- [DESTRUCTIVE]\n");
        }
        out.push_str(&st.sql);
        if st.is_executable() {
            out.push(';');
        }
        out.push_str("\n\n");
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

struct Renderer<'a> {
    diff: &'a SchemaDiff,
    engine: DbEngine,
    dialect: Dialect,
    src_engine: DbEngine,
    keyer: Keyer,
}

fn st(
    kind: DiffStatementKind,
    sql: String,
    destructive: bool,
    comment: Option<String>,
    table: &str,
) -> DiffStatement {
    DiffStatement {
        sql,
        kind,
        destructive,
        comment,
        table: (!table.is_empty()).then(|| table.to_string()),
    }
}

fn manual(text: String, table: &str) -> DiffStatement {
    let sql = text
        .lines()
        .map(|l| format!("-- manual: {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    st(DiffStatementKind::Manual, sql, false, None, table)
}

impl<'a> Renderer<'a> {
    fn q(&self, name: &str) -> String {
        quote_ident(self.dialect, name).unwrap_or_else(|_| {
            let q = self.dialect.ident_quote();
            format!("{q}?{q}")
        })
    }

    fn tref(&self, name: &str) -> String {
        if self.diff.target_schema.is_empty() {
            self.q(name)
        } else {
            format!("{}.{}", self.q(&self.diff.target_schema), self.q(name))
        }
    }

    fn col_list(&self, cols: &[String]) -> String {
        cols.iter()
            .map(|c| self.q(c))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `REFERENCES` target for `fk`; `from_source` selects which schema is "local".
    fn fk_ref(&self, fk: &ForeignKeyInfo, from_source: bool) -> String {
        if self.engine == DbEngine::Sqlite {
            return self.q(&fk.target_table);
        }
        let side_schema = if from_source {
            &self.diff.source_schema
        } else {
            &self.diff.target_schema
        };
        if is_local_schema(&fk.target_schema, side_schema) {
            self.tref(&fk.target_table)
        } else {
            format!("{}.{}", self.q(&fk.target_schema), self.q(&fk.target_table))
        }
    }

    fn fk_clause(&self, fk: &ForeignKeyInfo, from_source: bool) -> String {
        format!(
            "FOREIGN KEY ({}) REFERENCES {} ({})",
            self.col_list(&fk.source_columns),
            self.fk_ref(fk, from_source),
            self.col_list(&fk.target_columns)
        )
    }

    fn same_engine(&self) -> bool {
        self.src_engine == self.engine
    }

    /// Target type spelling for a source column (+ note when translated).
    fn source_type(&self, col: &ColumnInfo) -> (String, Option<String>) {
        let (ty, exact) = translate_type(self.src_engine, self.engine, &col.data_type);
        let note = (!exact).then(|| {
            format!(
                "type of {} translated from {} `{}` to `{}`; review",
                col.name,
                engine_name(self.src_engine),
                col.data_type.trim(),
                ty
            )
        });
        (ty, note)
    }

    /// Column definition built from a SOURCE column.
    fn column_def(&self, col: &ColumnInfo, notes: &mut Vec<String>) -> String {
        let (mut ty, note) = self.source_type(col);
        notes.extend(note);
        let dv = column_default(self.src_engine, col);
        let auto = matches!(dv, Some(DefaultValue::AutoIncrement));
        if auto {
            match self.engine {
                DbEngine::Postgres => {
                    let base = canonical_type(DbEngine::Postgres, &ty, false).base;
                    ty = match base.as_str() {
                        "integer" => "serial".into(),
                        "bigint" => "bigserial".into(),
                        "smallint" => "smallserial".into(),
                        _ => {
                            notes.push(format!(
                                "{}: sequence default not reproducible for type {ty}",
                                col.name
                            ));
                            ty
                        }
                    };
                }
                DbEngine::MySql => {}
                DbEngine::Sqlite => notes.push(format!(
                    "{}: auto-increment default dropped (use INTEGER PRIMARY KEY)",
                    col.name
                )),
            }
        }
        let mut def = format!("{} {}", self.q(&col.name), ty);
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(dv) = &dv
            && let Some(rendered) = render_default(self.engine, self.src_engine, dv, &ty)
        {
            if matches!(dv, DefaultValue::Expr(_)) && !self.same_engine() {
                notes.push(format!(
                    "{}: default expression copied verbatim from {}; review",
                    col.name,
                    engine_name(self.src_engine)
                ));
            }
            def.push_str(" DEFAULT ");
            def.push_str(&rendered);
        }
        if auto && self.engine == DbEngine::MySql {
            def.push_str(" AUTO_INCREMENT");
        }
        def
    }

    fn create_table_sql(
        &self,
        t: &TableInfo,
        name: &str,
        inline_fks: bool,
        notes: &mut Vec<String>,
    ) -> String {
        let mut parts: Vec<String> = sorted_columns(t)
            .into_iter()
            .map(|c| self.column_def(c, notes))
            .collect();
        let pk = pk_columns(t);
        if !pk.is_empty() {
            parts.push(format!("PRIMARY KEY ({})", self.col_list(&pk)));
        }
        if inline_fks {
            let mut fks: Vec<&ForeignKeyInfo> = t.foreign_keys.iter().collect();
            fks.sort_by_key(|fk| fk_signature(&self.keyer, fk, &self.diff.source_schema));
            for fk in fks {
                parts.push(self.fk_clause(fk, true));
            }
        }
        format!(
            "CREATE TABLE {} (\n  {}\n)",
            self.tref(name),
            parts.join(",\n  ")
        )
    }

    fn notes_comment(notes: Vec<String>) -> Option<String> {
        (!notes.is_empty()).then(|| notes.join("\n"))
    }

    fn drop_fk(
        &self,
        table: &str,
        fk: &ForeignKeyInfo,
        destructive: bool,
        why: Option<String>,
    ) -> DiffStatement {
        let sql = match self.engine {
            DbEngine::MySql => format!(
                "ALTER TABLE {} DROP FOREIGN KEY {}",
                self.tref(table),
                self.q(&fk.name)
            ),
            _ => format!(
                "ALTER TABLE {} DROP CONSTRAINT {}",
                self.tref(table),
                self.q(&fk.name)
            ),
        };
        st(
            DiffStatementKind::DropForeignKey,
            sql,
            destructive,
            why,
            table,
        )
    }

    fn add_fk(
        &self,
        table: &str,
        fk: &ForeignKeyInfo,
        from_source: bool,
        why: Option<String>,
    ) -> DiffStatement {
        let name = if fk.name.is_empty() {
            String::new()
        } else {
            format!("CONSTRAINT {} ", self.q(&fk.name))
        };
        let sql = format!(
            "ALTER TABLE {} ADD {name}{}",
            self.tref(table),
            self.fk_clause(fk, from_source)
        );
        st(DiffStatementKind::AddForeignKey, sql, false, why, table)
    }

    fn drop_view(&self, v: &TableInfo) -> DiffStatement {
        let what = if v.kind == ObjectKind::MaterializedView && self.engine == DbEngine::Postgres {
            "MATERIALIZED VIEW"
        } else {
            "VIEW"
        };
        st(
            DiffStatementKind::DropView,
            format!("DROP {what} {}", self.tref(&v.name)),
            true,
            None,
            &v.name,
        )
    }

    fn header_and_manual_notes(&self) -> (Vec<DiffStatement>, Vec<DiffStatement>) {
        let header: Vec<DiffStatement> = self
            .diff
            .warnings
            .iter()
            .map(|w| manual(w.clone(), ""))
            .collect();
        let mut tail = Vec::new();
        for v in &self.diff.views_added {
            tail.push(manual(
                format!(
                    "view {} exists only in the source; view definitions are not part of the \
                     schema cache — copy it with Show DDL on the source.",
                    v.name
                ),
                &v.name,
            ));
        }
        for v in &self.diff.views_changed {
            tail.push(manual(
                format!(
                    "view {} has different columns; recreate it from the source definition.",
                    v.name
                ),
                &v.name,
            ));
        }
        for td in &self.diff.tables_changed {
            if td.column_order_changed {
                tail.push(manual(
                    format!(
                        "column order of {} differs from the source; {} cannot reorder columns \
                         in place (rebuild the table if the order matters).",
                        td.name,
                        engine_name(self.engine)
                    ),
                    &td.name,
                ));
            }
        }
        (header, tail)
    }

    /// Per target table: column keys whose type changes or that lose PK status.
    fn touched_columns(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for td in &self.diff.tables_changed {
            let entry = out.entry(self.keyer.key(&td.name)).or_default();
            for c in td.columns_changed.iter().filter(|c| c.type_changed) {
                entry.insert(self.keyer.key(&c.name));
            }
            if let Some(pk) = &td.primary_key {
                entry.extend(pk.target_columns.iter().map(|c| self.keyer.key(c)));
            }
        }
        out
    }

    /// Retained FKs that must be dropped / re-added around column changes.
    fn fks_to_bounce(&self) -> Vec<&'a ForeignKeyInfo> {
        let touched = self.touched_columns();
        let hits = |table: &str, cols: &[String]| {
            touched
                .get(&self.keyer.key(table))
                .is_some_and(|set| cols.iter().any(|c| set.contains(&self.keyer.key(c))))
        };
        self.diff
            .retained_foreign_keys
            .iter()
            .filter(|fk| {
                hits(&fk.source_table, &fk.source_columns)
                    || (is_local_schema(&fk.target_schema, &self.diff.target_schema)
                        && hits(&fk.target_table, &fk.target_columns))
            })
            .collect()
    }

    fn render_server(&self) -> Vec<DiffStatement> {
        let d = self.diff;
        let mut drop_fks = Vec::new();
        let mut drop_pks = Vec::new();
        let mut drop_views = Vec::new();
        let mut drop_cols = Vec::new();
        let mut alter_cols = Vec::new();
        let mut drop_tables = Vec::new();
        let mut create_tables = Vec::new();
        let mut add_cols = Vec::new();
        let mut add_pks = Vec::new();
        let mut add_fks = Vec::new();

        for t in &d.tables_removed {
            let mut fks: Vec<&ForeignKeyInfo> = t.foreign_keys.iter().collect();
            fks.sort_by(|a, b| a.name.cmp(&b.name));
            for fk in fks.into_iter().filter(|fk| !fk.name.is_empty()) {
                drop_fks.push(self.drop_fk(
                    &t.name,
                    fk,
                    true,
                    Some(format!("part of dropping table {}", t.name)),
                ));
            }
            drop_tables.push(st(
                DiffStatementKind::DropTable,
                format!("DROP TABLE {}", self.tref(&t.name)),
                true,
                None,
                &t.name,
            ));
        }

        let bounced = self.fks_to_bounce();
        for fk in &bounced {
            drop_fks.push(self.drop_fk(
                &fk.source_table,
                fk,
                false,
                Some("temporarily dropped around a column type / primary-key change".into()),
            ));
        }

        for td in &d.tables_changed {
            let name = &td.name;
            for fk in &td.foreign_keys_removed {
                drop_fks.push(self.drop_fk(name, fk, false, None));
            }
            for ch in &td.foreign_keys_changed {
                drop_fks.push(self.drop_fk(
                    name,
                    &ch.target,
                    false,
                    Some("foreign key changed".into()),
                ));
                add_fks.push(self.add_fk(
                    name,
                    &ch.source,
                    true,
                    Some("foreign key changed".into()),
                ));
            }
            for fk in &td.foreign_keys_added {
                add_fks.push(self.add_fk(name, fk, true, None));
            }
            if let Some(pk) = &td.primary_key {
                if !pk.target_columns.is_empty() {
                    drop_pks.push(match self.engine {
                        DbEngine::MySql => st(
                            DiffStatementKind::DropPrimaryKey,
                            format!("ALTER TABLE {} DROP PRIMARY KEY", self.tref(name)),
                            false,
                            None,
                            name,
                        ),
                        _ => st(
                            DiffStatementKind::DropPrimaryKey,
                            format!(
                                "ALTER TABLE {} DROP CONSTRAINT {}",
                                self.tref(name),
                                self.q(&format!("{name}_pkey"))
                            ),
                            false,
                            Some(
                                "assumes PostgreSQL's default primary-key constraint name \
                                 (<table>_pkey); adjust if it was named differently"
                                    .into(),
                            ),
                            name,
                        ),
                    });
                }
                if !pk.source_columns.is_empty() {
                    add_pks.push(st(
                        DiffStatementKind::AddPrimaryKey,
                        format!(
                            "ALTER TABLE {} ADD PRIMARY KEY ({})",
                            self.tref(name),
                            self.col_list(&pk.source_columns)
                        ),
                        false,
                        None,
                        name,
                    ));
                }
            }
            for c in &td.columns_removed {
                drop_cols.push(st(
                    DiffStatementKind::DropColumn,
                    format!(
                        "ALTER TABLE {} DROP COLUMN {}",
                        self.tref(name),
                        self.q(&c.name)
                    ),
                    true,
                    None,
                    name,
                ));
            }
            for ch in &td.columns_changed {
                alter_cols.extend(self.alter_column(name, ch));
            }
            for c in &td.columns_added {
                let mut notes = Vec::new();
                let def = self.column_def(c, &mut notes);
                let auto = matches!(
                    column_default(self.src_engine, c),
                    Some(DefaultValue::AutoIncrement)
                );
                if !c.nullable && c.default_expr.is_none() && !auto {
                    notes.push(format!(
                        "{}: NOT NULL without DEFAULT fails if the table already has rows",
                        c.name
                    ));
                }
                if auto && self.engine == DbEngine::MySql {
                    notes.push(format!(
                        "{}: AUTO_INCREMENT requires the column to be a key",
                        c.name
                    ));
                }
                add_cols.push(st(
                    DiffStatementKind::AddColumn,
                    format!("ALTER TABLE {} ADD COLUMN {def}", self.tref(name)),
                    false,
                    Self::notes_comment(notes),
                    name,
                ));
            }
        }

        for fk in &bounced {
            add_fks.push(self.add_fk(
                &fk.source_table,
                fk,
                false,
                Some("re-added after a column type / primary-key change".into()),
            ));
        }

        for t in &d.tables_added {
            let mut notes = Vec::new();
            let sql = self.create_table_sql(t, &t.name, false, &mut notes);
            create_tables.push(st(
                DiffStatementKind::CreateTable,
                sql,
                false,
                Self::notes_comment(notes),
                &t.name,
            ));
            let mut fks: Vec<&ForeignKeyInfo> = t.foreign_keys.iter().collect();
            fks.sort_by_key(|fk| fk_signature(&self.keyer, fk, &d.source_schema));
            for fk in fks {
                add_fks.push(self.add_fk(&t.name, fk, true, None));
            }
        }

        for v in &d.views_removed {
            drop_views.push(self.drop_view(v));
        }

        let (mut out, tail) = self.header_and_manual_notes();
        for phase in [
            drop_fks,
            drop_pks,
            drop_views,
            drop_cols,
            alter_cols,
            drop_tables,
            create_tables,
            add_cols,
            add_pks,
            add_fks,
            tail,
        ] {
            out.extend(phase);
        }
        out
    }

    fn alter_column(&self, table: &str, ch: &ColumnChange) -> Vec<DiffStatement> {
        let mut out = Vec::new();
        let col = self.q(&ch.name);
        let tref = self.tref(table);
        let src_default = column_default(self.src_engine, &ch.source);
        let tgt_default = column_default(self.engine, &ch.target);
        match self.engine {
            DbEngine::MySql => {
                let mut notes = Vec::new();
                let def = self.column_def(
                    &ColumnInfo {
                        name: ch.name.clone(),
                        ..ch.source.clone()
                    },
                    &mut notes,
                );
                notes.push(
                    "MODIFY redefines the whole column: AUTO_INCREMENT, ON UPDATE, COMMENT and \
                     collation are not tracked by the schema cache and must be re-added by hand"
                        .into(),
                );
                if ch.narrowing {
                    notes.push(format!(
                        "type change {} → {} may truncate or reject existing data",
                        ch.target.data_type, ch.source.data_type
                    ));
                }
                out.push(st(
                    DiffStatementKind::AlterColumn,
                    format!("ALTER TABLE {tref} MODIFY COLUMN {def}"),
                    ch.narrowing,
                    Self::notes_comment(notes),
                    table,
                ));
            }
            _ => {
                // A non-sequence default may not cast to the new type: drop it
                // first and set the source default afterwards. `nextval(...)`
                // defaults survive integer type changes untouched.
                let (ty, note) = self.source_type(&ch.source);
                let reset_default = ch.type_changed
                    && tgt_default.is_some()
                    && !matches!(tgt_default, Some(DefaultValue::AutoIncrement));
                if reset_default {
                    out.push(st(
                        DiffStatementKind::AlterColumn,
                        format!("ALTER TABLE {tref} ALTER COLUMN {col} DROP DEFAULT"),
                        false,
                        Some("default dropped before the type change".into()),
                        table,
                    ));
                }
                if ch.type_changed {
                    let mut notes: Vec<String> = note.into_iter().collect();
                    if ch.narrowing {
                        notes.push(format!(
                            "type change {} → {} may truncate or reject existing data",
                            ch.target.data_type, ty
                        ));
                    }
                    out.push(st(
                        DiffStatementKind::AlterColumn,
                        format!(
                            "ALTER TABLE {tref} ALTER COLUMN {col} TYPE {ty} USING {col}::{ty}"
                        ),
                        ch.narrowing,
                        Self::notes_comment(notes),
                        table,
                    ));
                }
                if ch.nullability_changed {
                    out.push(if ch.source.nullable {
                        st(
                            DiffStatementKind::AlterColumn,
                            format!("ALTER TABLE {tref} ALTER COLUMN {col} DROP NOT NULL"),
                            false,
                            None,
                            table,
                        )
                    } else {
                        st(
                            DiffStatementKind::AlterColumn,
                            format!("ALTER TABLE {tref} ALTER COLUMN {col} SET NOT NULL"),
                            false,
                            Some("fails if the column currently contains NULLs".into()),
                            table,
                        )
                    });
                }
                if ch.default_changed || reset_default {
                    match &src_default {
                        Some(DefaultValue::AutoIncrement) => {
                            out.push(manual(
                                format!(
                                    "{table}.{}: source uses a sequence default; create / attach a \
                                     sequence (or identity) on the target by hand.",
                                    ch.name
                                ),
                                table,
                            ));
                        }
                        Some(dv) => {
                            if let Some(r) = render_default(self.engine, self.src_engine, dv, &ty) {
                                out.push(st(
                                    DiffStatementKind::AlterColumn,
                                    format!(
                                        "ALTER TABLE {tref} ALTER COLUMN {col} SET DEFAULT {r}"
                                    ),
                                    false,
                                    None,
                                    table,
                                ));
                            }
                        }
                        None if !reset_default => out.push(st(
                            DiffStatementKind::AlterColumn,
                            format!("ALTER TABLE {tref} ALTER COLUMN {col} DROP DEFAULT"),
                            false,
                            None,
                            table,
                        )),
                        None => {}
                    }
                }
            }
        }
        out
    }

    /// SQLite can `ADD COLUMN` / `DROP COLUMN` only in simple cases; everything
    /// else needs a rebuild.
    fn sqlite_needs_rebuild(&self, td: &TableDiff) -> bool {
        if !td.columns_changed.is_empty()
            || td.primary_key.is_some()
            || !td.foreign_keys_added.is_empty()
            || !td.foreign_keys_removed.is_empty()
            || !td.foreign_keys_changed.is_empty()
        {
            return true;
        }
        let addable = td.columns_added.iter().all(|c| {
            let dv = column_default(self.src_engine, c);
            let default_ok = match &dv {
                None => c.nullable,
                Some(
                    DefaultValue::Keyword(_) | DefaultValue::Expr(_) | DefaultValue::AutoIncrement,
                ) => false,
                Some(_) => true,
            };
            !c.is_primary_key && default_ok
        });
        let k = &self.keyer;
        let in_fk = |col: &str| {
            let ck = k.key(col);
            td.target
                .foreign_keys
                .iter()
                .any(|fk| fk.source_columns.iter().any(|c| k.key(c) == ck))
                || self.diff.retained_foreign_keys.iter().any(|fk| {
                    k.key(&fk.target_table) == k.key(&td.name)
                        && fk.target_columns.iter().any(|c| k.key(c) == ck)
                })
        };
        let droppable = td
            .columns_removed
            .iter()
            .all(|c| !c.is_primary_key && !in_fk(&c.name));
        !(addable && droppable)
    }

    fn render_sqlite(&self) -> Vec<DiffStatement> {
        let d = self.diff;
        let mut drop_views = Vec::new();
        let mut drop_cols = Vec::new();
        let mut drop_tables = Vec::new();
        let mut create_tables = Vec::new();
        let mut add_cols = Vec::new();
        let mut rebuilds = Vec::new();

        for v in &d.views_removed {
            drop_views.push(self.drop_view(v));
        }
        for t in &d.tables_removed {
            drop_tables.push(st(
                DiffStatementKind::DropTable,
                format!("DROP TABLE {}", self.tref(&t.name)),
                true,
                None,
                &t.name,
            ));
        }
        for t in &d.tables_added {
            let mut notes = Vec::new();
            let sql = self.create_table_sql(t, &t.name, true, &mut notes);
            create_tables.push(st(
                DiffStatementKind::CreateTable,
                sql,
                false,
                Self::notes_comment(notes),
                &t.name,
            ));
        }
        for td in &d.tables_changed {
            let name = &td.name;
            if self.sqlite_needs_rebuild(td) {
                rebuilds.extend(self.sqlite_rebuild(td));
                continue;
            }
            for c in &td.columns_removed {
                drop_cols.push(st(
                    DiffStatementKind::DropColumn,
                    format!(
                        "ALTER TABLE {} DROP COLUMN {}",
                        self.tref(name),
                        self.q(&c.name)
                    ),
                    true,
                    Some(
                        "fails if the column is indexed or UNIQUE (indexes are not tracked)".into(),
                    ),
                    name,
                ));
            }
            for c in &td.columns_added {
                let mut notes = Vec::new();
                let def = self.column_def(c, &mut notes);
                add_cols.push(st(
                    DiffStatementKind::AddColumn,
                    format!("ALTER TABLE {} ADD COLUMN {def}", self.tref(name)),
                    false,
                    Self::notes_comment(notes),
                    name,
                ));
            }
        }

        let (mut out, tail) = self.header_and_manual_notes();
        out.push(st(
            DiffStatementKind::Pragma,
            "PRAGMA foreign_keys = OFF".into(),
            false,
            Some("table drops / rebuilds run with FK enforcement off (SQLite procedure)".into()),
            "",
        ));
        out.push(st(
            DiffStatementKind::Pragma,
            "PRAGMA legacy_alter_table = ON".into(),
            false,
            None,
            "",
        ));
        for phase in [
            drop_views,
            drop_cols,
            drop_tables,
            create_tables,
            add_cols,
            rebuilds,
        ] {
            out.extend(phase);
        }
        out.push(st(
            DiffStatementKind::Pragma,
            "PRAGMA legacy_alter_table = OFF".into(),
            false,
            None,
            "",
        ));
        out.push(st(
            DiffStatementKind::Pragma,
            "PRAGMA foreign_keys = ON".into(),
            false,
            None,
            "",
        ));
        out.extend(tail);
        out
    }

    fn sqlite_rebuild(&self, td: &TableDiff) -> Vec<DiffStatement> {
        let k = &self.keyer;
        let name = &td.name;
        let tmp = format!("_diff_new_{}", td.source.name);
        let mut notes = vec![format!(
            "SQLite cannot ALTER this change: {name} is rebuilt (create new → copy common \
             columns → drop old → rename). Indexes and triggers on {name} are not tracked and \
             must be recreated by hand."
        )];
        let create = self.create_table_sql(&td.source, &tmp, true, &mut notes);
        for c in &td.columns_added {
            if !c.nullable && c.default_expr.is_none() {
                notes.push(format!(
                    "{}: NOT NULL without DEFAULT — the copy fails if {name} has rows",
                    c.name
                ));
            }
        }
        let mut out = vec![st(
            DiffStatementKind::RebuildTable,
            create,
            true,
            Self::notes_comment(notes),
            name,
        )];
        let target_by_key: BTreeMap<String, &ColumnInfo> = td
            .target
            .columns
            .iter()
            .map(|c| (k.key(&c.name), c))
            .collect();
        let mut ins = Vec::new();
        let mut sel = Vec::new();
        for c in sorted_columns(&td.source) {
            if let Some(tc) = target_by_key.get(&k.key(&c.name)) {
                ins.push(self.q(&c.name));
                sel.push(self.q(&tc.name));
            }
        }
        if !ins.is_empty() {
            out.push(st(
                DiffStatementKind::RebuildTable,
                format!(
                    "INSERT INTO {} ({}) SELECT {} FROM {}",
                    self.tref(&tmp),
                    ins.join(", "),
                    sel.join(", "),
                    self.tref(name)
                ),
                true,
                None,
                name,
            ));
        }
        out.push(st(
            DiffStatementKind::RebuildTable,
            format!("DROP TABLE {}", self.tref(name)),
            true,
            None,
            name,
        ));
        out.push(st(
            DiffStatementKind::RebuildTable,
            format!(
                "ALTER TABLE {} RENAME TO {}",
                self.tref(&tmp),
                self.q(&td.source.name)
            ),
            true,
            None,
            name,
        ));
        out
    }
}

/// Generate the migration that makes TARGET look like SOURCE, for `target`
/// engine, in a safe execution order. Destructive statements are omitted
/// unless `opts.include_destructive`.
pub fn render_diff_sql(
    diff: &SchemaDiff,
    target: DbEngine,
    opts: &RenderOptions,
) -> Vec<DiffStatement> {
    let r = Renderer {
        diff,
        engine: target,
        dialect: dialect_for(target),
        src_engine: diff.options.source_engine,
        keyer: Keyer {
            case_sensitive: diff.options.case_sensitive,
        },
    };
    let mut out = match target {
        DbEngine::Sqlite => r.render_sqlite(),
        DbEngine::Postgres | DbEngine::MySql => r.render_server(),
    };
    if !opts.include_destructive {
        out.retain(|s| !s.destructive);
    }
    let needs_pragmas = out.iter().any(|s| {
        matches!(
            s.kind,
            DiffStatementKind::RebuildTable | DiffStatementKind::DropTable
        )
    });
    if !needs_pragmas {
        out.retain(|s| s.kind != DiffStatementKind::Pragma);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::TablePrivileges;

    fn col(name: &str, ty: &str, nullable: bool, ordinal: u32) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable,
            default_expr: None,
            is_primary_key: false,
            ordinal,
            privileges: None,
        }
    }

    fn pk(name: &str, ty: &str, ordinal: u32) -> ColumnInfo {
        ColumnInfo {
            is_primary_key: true,
            ..col(name, ty, false, ordinal)
        }
    }

    fn with_default(mut c: ColumnInfo, d: &str) -> ColumnInfo {
        c.default_expr = Some(d.into());
        c
    }

    fn table(schema: &str, name: &str, columns: Vec<ColumnInfo>) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind: ObjectKind::Table,
            columns,
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        }
    }

    fn view(schema: &str, name: &str, columns: Vec<ColumnInfo>) -> TableInfo {
        TableInfo {
            kind: ObjectKind::View,
            ..table(schema, name, columns)
        }
    }

    fn fk(
        name: &str,
        schema: &str,
        table: &str,
        cols: &[&str],
        target: &str,
        tcols: &[&str],
    ) -> ForeignKeyInfo {
        ForeignKeyInfo {
            name: name.into(),
            source_schema: schema.into(),
            source_table: table.into(),
            source_columns: cols.iter().map(|s| s.to_string()).collect(),
            target_schema: schema.into(),
            target_table: target.into(),
            target_columns: tcols.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn cache(tables: Vec<TableInfo>) -> SchemaCache {
        let mut c = SchemaCache::new();
        c.upsert_tables_batch(tables);
        c
    }

    fn pg() -> DiffOptions {
        DiffOptions::new(DbEngine::Postgres, DbEngine::Postgres)
    }

    fn all(diff: &SchemaDiff, engine: DbEngine) -> Vec<DiffStatement> {
        render_diff_sql(diff, engine, &RenderOptions::with_destructive(true))
    }

    fn sqls(stmts: &[DiffStatement]) -> Vec<&str> {
        stmts
            .iter()
            .filter(|s| s.is_executable())
            .map(|s| s.sql.as_str())
            .collect()
    }

    fn users(schema: &str) -> TableInfo {
        table(
            schema,
            "users",
            vec![pk("id", "integer", 1), col("email", "text", false, 2)],
        )
    }

    // ---------------- diff categories ----------------

    #[test]
    fn identical_schemas_produce_empty_diff() {
        let s = cache(vec![users("a")]);
        let t = cache(vec![users("b")]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        assert!(d.is_empty(), "{d:#?}");
        assert_eq!(d.tables_unchanged, vec!["users".to_string()]);
        assert!(all(&d, DbEngine::Postgres).is_empty());
    }

    #[test]
    fn tables_added_and_removed_are_sorted() {
        let s = cache(vec![
            users("a"),
            table("a", "zeta", vec![col("x", "int4", true, 1)]),
            table("a", "alpha", vec![col("x", "int4", true, 1)]),
        ]);
        let t = cache(vec![
            users("b"),
            table("b", "old", vec![col("x", "int4", true, 1)]),
        ]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        let added: Vec<_> = d.tables_added.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(added, ["alpha", "zeta"]);
        assert_eq!(d.tables_removed[0].name, "old");
        let s = d.summary();
        assert_eq!(
            (s.tables_added, s.tables_removed, s.tables_unchanged),
            (2, 1, 1)
        );
    }

    #[test]
    fn column_added_removed_changed() {
        let s = cache(vec![table(
            "a",
            "t",
            vec![
                pk("id", "integer", 1),
                col("name", "character varying(100)", false, 2),
                with_default(col("n", "integer", true, 3), "0"),
                col("new_col", "text", true, 4),
            ],
        )]);
        let t = cache(vec![table(
            "b",
            "t",
            vec![
                pk("id", "integer", 1),
                col("name", "character varying(50)", true, 2),
                with_default(col("n", "integer", true, 3), "1"),
                col("gone", "text", true, 4),
            ],
        )]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        let td = &d.tables_changed[0];
        assert_eq!(td.columns_added[0].name, "new_col");
        assert_eq!(td.columns_removed[0].name, "gone");
        assert_eq!(td.columns_changed.len(), 2);
        let name = &td.columns_changed[0];
        assert_eq!(name.name, "name");
        assert!(name.type_changed && name.nullability_changed && !name.default_changed);
        // varchar(50) → varchar(100) widens.
        assert!(!name.narrowing);
        let n = &td.columns_changed[1];
        assert!(n.default_changed && !n.type_changed);
        assert_eq!(td.change_count(), 4);
    }

    #[test]
    fn defaults_can_be_ignored() {
        let s = cache(vec![table(
            "a",
            "t",
            vec![with_default(col("n", "integer", true, 1), "0")],
        )]);
        let t = cache(vec![table("b", "t", vec![col("n", "integer", true, 1)])]);
        let mut o = pg();
        assert!(!diff_schemas(&s, "a", &t, "b", &o).is_empty());
        o.compare_defaults = false;
        assert!(diff_schemas(&s, "a", &t, "b", &o).is_empty());
    }

    #[test]
    fn primary_key_change_detected() {
        let s = cache(vec![table(
            "a",
            "t",
            vec![pk("a", "integer", 1), pk("b", "integer", 2)],
        )]);
        let t = cache(vec![table(
            "b",
            "t",
            vec![pk("a", "integer", 1), col("b", "integer", false, 2)],
        )]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        let pkc = d.tables_changed[0].primary_key.clone().unwrap();
        assert_eq!(pkc.source_columns, ["a", "b"]);
        assert_eq!(pkc.target_columns, ["a"]);
    }

    #[test]
    fn foreign_keys_added_removed_changed_and_name_insensitive() {
        let mut s_orders = table(
            "a",
            "orders",
            vec![
                pk("id", "integer", 1),
                col("user_id", "integer", true, 2),
                col("org_id", "integer", true, 3),
            ],
        );
        s_orders.foreign_keys = vec![
            fk(
                "orders_user_fk",
                "a",
                "orders",
                &["user_id"],
                "users",
                &["id"],
            ),
            fk("orders_org_fk", "a", "orders", &["org_id"], "orgs", &["id"]),
            fk(
                "same_shape_other_name",
                "a",
                "orders",
                &["id"],
                "users",
                &["id"],
            ),
        ];
        let mut t_orders = s_orders.clone();
        t_orders.schema = "b".into();
        t_orders.foreign_keys = vec![
            // Same name, different target column → changed.
            fk(
                "orders_user_fk",
                "b",
                "orders",
                &["user_id"],
                "users",
                &["email"],
            ),
            // Only in target → removed.
            fk(
                "orders_legacy_fk",
                "b",
                "orders",
                &["org_id"],
                "legacy",
                &["id"],
            ),
            // Same structure, different name → retained (names not compared).
            fk("auto_name_1", "b", "orders", &["id"], "users", &["id"]),
        ];
        let s = cache(vec![s_orders.clone()]);
        let t = cache(vec![t_orders.clone()]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        let td = &d.tables_changed[0];
        assert_eq!(td.foreign_keys_added.len(), 1);
        assert_eq!(td.foreign_keys_added[0].name, "orders_org_fk");
        assert_eq!(td.foreign_keys_removed[0].name, "orders_legacy_fk");
        assert_eq!(td.foreign_keys_changed[0].source.name, "orders_user_fk");
        assert_eq!(d.retained_foreign_keys[0].name, "auto_name_1");

        let mut o = pg();
        o.compare_constraint_names = true;
        let d = diff_schemas(&s, "a", &t, "b", &o);
        let td = &d.tables_changed[0];
        assert!(
            td.foreign_keys_changed
                .iter()
                .any(|c| c.source.name == "same_shape_other_name" && c.target.name == "auto_name_1")
        );
    }

    #[test]
    fn cross_schema_fk_targets_compare_literally() {
        let mut s_t = table("a", "t", vec![col("x", "integer", true, 1)]);
        s_t.foreign_keys = vec![ForeignKeyInfo {
            target_schema: "shared".into(),
            ..fk("f", "a", "t", &["x"], "ref", &["id"])
        }];
        let mut t_t = s_t.clone();
        t_t.schema = "b".into();
        t_t.foreign_keys[0].source_schema = "b".into();
        let d = diff_schemas(
            &cache(vec![s_t.clone()]),
            "a",
            &cache(vec![t_t]),
            "b",
            &pg(),
        );
        assert!(d.is_empty());
        let stmts = all(
            &diff_schemas(&cache(vec![s_t]), "a", &SchemaCache::new(), "b", &pg()),
            DbEngine::Postgres,
        );
        assert!(
            stmts
                .iter()
                .any(|s| s.sql.contains(r#"REFERENCES "shared"."ref" ("id")"#))
        );
    }

    #[test]
    fn views_added_removed_changed() {
        let s = cache(vec![
            view("a", "v_new", vec![col("x", "integer", true, 1)]),
            view("a", "v_same", vec![col("x", "integer", true, 1)]),
            view("a", "v_shape", vec![col("x", "integer", true, 1)]),
        ]);
        let t = cache(vec![
            view("b", "v_old", vec![col("x", "integer", true, 1)]),
            view("b", "v_same", vec![col("x", "int4", true, 1)]),
            view("b", "v_shape", vec![col("y", "integer", true, 1)]),
        ]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        assert_eq!(d.views_added[0].name, "v_new");
        assert_eq!(d.views_removed[0].name, "v_old");
        assert_eq!(d.views_changed[0].name, "v_shape");
        let stmts = all(&d, DbEngine::Postgres);
        let drop = stmts
            .iter()
            .find(|s| s.kind == DiffStatementKind::DropView)
            .unwrap();
        assert_eq!(drop.sql, r#"DROP VIEW "b"."v_old""#);
        assert!(drop.destructive);
        assert_eq!(
            stmts
                .iter()
                .filter(|s| s.kind == DiffStatementKind::Manual)
                .count(),
            2
        );
        let mut o = pg();
        o.include_views = false;
        assert!(diff_schemas(&s, "a", &t, "b", &o).is_empty());
    }

    #[test]
    fn identifier_case_sensitivity_option() {
        let s = cache(vec![table(
            "a",
            "Users",
            vec![col("ID", "integer", true, 1)],
        )]);
        let t = cache(vec![table(
            "b",
            "users",
            vec![col("id", "integer", true, 1)],
        )]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        assert_eq!((d.tables_added.len(), d.tables_removed.len()), (1, 1));
        let mut o = pg();
        o.case_sensitive = false;
        assert!(diff_schemas(&s, "a", &t, "b", &o).is_empty());
        assert!(!DiffOptions::new(DbEngine::MySql, DbEngine::MySql).case_sensitive);
        assert!(!DiffOptions::new(DbEngine::Postgres, DbEngine::Sqlite).case_sensitive);
    }

    #[test]
    fn column_order_only_when_requested() {
        let s = cache(vec![table(
            "a",
            "t",
            vec![col("a", "integer", true, 1), col("b", "integer", true, 2)],
        )]);
        let t = cache(vec![table(
            "b",
            "t",
            vec![col("b", "integer", true, 1), col("a", "integer", true, 2)],
        )]);
        assert!(diff_schemas(&s, "a", &t, "b", &pg()).is_empty());
        let mut o = pg();
        o.ignore_column_order = false;
        let d = diff_schemas(&s, "a", &t, "b", &o);
        assert!(d.tables_changed[0].column_order_changed);
        let stmts = all(&d, DbEngine::Postgres);
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].kind, DiffStatementKind::Manual);
    }

    #[test]
    fn cross_engine_is_flagged_and_compares_families() {
        let s = cache(vec![table(
            "public",
            "t",
            vec![
                col("a", "character varying(20)", true, 1),
                col("b", "timestamp without time zone", true, 2),
                col("c", "boolean", true, 3),
                col("d", "text", true, 4),
            ],
        )]);
        let t = cache(vec![table(
            "app",
            "t",
            vec![
                col("a", "varchar(20)", true, 1),
                col("b", "datetime", true, 2),
                col("c", "tinyint(1)", true, 3),
                col("d", "longtext", true, 4),
            ],
        )]);
        let o = DiffOptions::new(DbEngine::Postgres, DbEngine::MySql);
        let d = diff_schemas(&s, "public", &t, "app", &o);
        assert!(d.cross_engine);
        assert!(d.is_empty(), "{d:#?}");
        assert!(d.warnings[0].contains("Cross-engine"));
    }

    // ---------------- normalization ----------------

    #[test]
    fn pg_type_aliases_normalize() {
        let n = |s| normalize_type(DbEngine::Postgres, s);
        assert_eq!(n("int4"), n("integer"));
        assert_eq!(n("INT"), "integer");
        assert_eq!(n("int8"), "bigint");
        assert_eq!(n("character varying(255)"), n("varchar(255)"));
        assert_eq!(n("character varying ( 255 )"), "varchar(255)");
        assert_eq!(n("timestamp without time zone"), "timestamp");
        assert_eq!(n("timestamp(6) with time zone"), "timestamptz");
        assert_eq!(n("timestamp(3) with time zone"), "timestamptz(3)");
        assert_eq!(n("numeric(10, 2)"), "numeric(10,2)");
        assert_eq!(n("decimal(10)"), "numeric(10,0)");
        assert_eq!(n("float8"), "double precision");
        assert_eq!(n("bool"), "boolean");
        assert_eq!(n("int4[]"), "integer[]");
        assert_eq!(n("character(1)"), n("bpchar"));
        assert_ne!(n("varchar(10)"), n("varchar(20)"));
    }

    #[test]
    fn mysql_display_widths_and_aliases() {
        let n = |s| normalize_type(DbEngine::MySql, s);
        assert_eq!(n("int(11)"), "integer");
        assert_eq!(n("INT"), "integer");
        assert_eq!(n("int(10) unsigned"), "integer unsigned");
        assert_eq!(n("int unsigned zerofill"), "integer unsigned");
        assert_eq!(n("bigint(20)"), "bigint");
        assert_eq!(n("tinyint(1)"), "tinyint(1)");
        assert_eq!(n("boolean"), "tinyint(1)");
        assert_eq!(n("tinyint(4)"), "tinyint");
        assert_eq!(n("decimal"), "numeric(10,0)");
        assert_eq!(n("double"), "double precision");
        assert_eq!(n("datetime(0)"), "datetime");
        assert_eq!(n("enum('a','b')"), "enum('a','b')");
        assert_ne!(n("int"), n("int unsigned"));
    }

    #[test]
    fn sqlite_types_only_case_and_whitespace() {
        let n = |s| normalize_type(DbEngine::Sqlite, s);
        assert_eq!(n("VARCHAR (20)"), "varchar(20)");
        assert_ne!(n("INT"), n("INTEGER"));
        assert_eq!(
            type_family(DbEngine::Sqlite, "INT"),
            type_family(DbEngine::Sqlite, "INTEGER")
        );
    }

    #[test]
    fn normalize_types_off_compares_verbatim() {
        let s = cache(vec![table("a", "t", vec![col("x", "int4", true, 1)])]);
        let t = cache(vec![table("b", "t", vec![col("x", "integer", true, 1)])]);
        assert!(diff_schemas(&s, "a", &t, "b", &pg()).is_empty());
        let mut o = pg();
        o.normalize_types = false;
        assert!(!diff_schemas(&s, "a", &t, "b", &o).is_empty());
    }

    #[test]
    fn widening_and_narrowing() {
        let w = |from: &str, to: &str| {
            is_widening(
                &canonical_type(DbEngine::Postgres, from, false),
                &canonical_type(DbEngine::Postgres, to, false),
            )
        };
        assert!(w("smallint", "integer"));
        assert!(w("integer", "bigint"));
        assert!(!w("bigint", "integer"));
        assert!(w("varchar(10)", "varchar(20)"));
        assert!(!w("varchar(20)", "varchar(10)"));
        assert!(w("varchar(20)", "text"));
        assert!(!w("text", "varchar(20)"));
        assert!(w("numeric(10,2)", "numeric(12,2)"));
        assert!(!w("numeric(10,2)", "numeric(10,3)"));
        assert!(w("integer", "numeric(12,0)"));
        assert!(w("real", "double precision"));
        assert!(!w("text", "integer"));
        let m = |from: &str, to: &str| {
            is_widening(
                &canonical_type(DbEngine::MySql, from, false),
                &canonical_type(DbEngine::MySql, to, false),
            )
        };
        assert!(!m("int", "int unsigned"));
        assert!(m("int unsigned", "bigint"));
        assert!(!m("int unsigned", "int"));
    }

    #[test]
    fn default_parsing_per_engine() {
        use DefaultValue::*;
        let p = |e, raw: &str, ty| parse_default(e, Some(raw), ty);
        let pgd = DbEngine::Postgres;
        assert_eq!(
            p(pgd, "nextval('s.t_id_seq'::regclass)", "integer"),
            Some(AutoIncrement)
        );
        assert_eq!(
            p(pgd, "'abc'::character varying", "varchar"),
            Some(Str("abc".into()))
        );
        assert_eq!(p(pgd, "'it''s'::text", "text"), Some(Str("it's".into())));
        assert_eq!(p(pgd, "'-1'::integer", "integer"), Some(Str("-1".into())));
        assert_eq!(p(pgd, "(-1)", "integer"), Some(Number("-1".into())));
        assert_eq!(p(pgd, "0", "integer"), Some(Number("0".into())));
        assert_eq!(p(pgd, "1.50", "numeric"), Some(Number("1.5".into())));
        assert_eq!(p(pgd, "true", "boolean"), Some(Bool(true)));
        assert_eq!(
            p(pgd, "now()", "timestamp"),
            Some(Keyword("current_timestamp".into()))
        );
        assert_eq!(
            p(pgd, "CURRENT_TIMESTAMP", "timestamp"),
            Some(Keyword("current_timestamp".into()))
        );
        assert_eq!(p(pgd, "NULL::text", "text"), None);
        assert_eq!(
            p(pgd, "gen_random_uuid()", "uuid"),
            Some(Expr("gen_random_uuid()".into()))
        );
        let my = DbEngine::MySql;
        assert_eq!(p(my, "abc", "varchar(10)"), Some(Str("abc".into())));
        assert_eq!(p(my, "", "varchar(10)"), Some(Str(String::new())));
        assert_eq!(p(my, "007", "varchar(10)"), Some(Str("007".into())));
        assert_eq!(p(my, "0", "int"), Some(Number("0".into())));
        assert_eq!(
            p(my, "CURRENT_TIMESTAMP", "timestamp"),
            Some(Keyword("current_timestamp".into()))
        );
        assert_eq!(p(my, "uuid()", "char(36)"), Some(Expr("uuid()".into())));
        assert_eq!(p(my, "'x'", "varchar(3)"), Some(Str("x".into())));
        let sq = DbEngine::Sqlite;
        assert_eq!(p(sq, "'hi'", "TEXT"), Some(Str("hi".into())));
        assert_eq!(p(sq, "42", "INTEGER"), Some(Number("42".into())));
        assert_eq!(
            p(sq, "CURRENT_TIMESTAMP", "TEXT"),
            Some(Keyword("current_timestamp".into()))
        );
        assert_eq!(
            p(sq, "(datetime('now'))", "TEXT"),
            Some(Expr("(datetime('now'))".into()))
        );
        assert_eq!(parse_default(sq, None, "TEXT"), None);
    }

    #[test]
    fn default_keys_match_across_spellings() {
        let key = |e, raw: &str, ty| default_key(parse_default(e, Some(raw), ty).as_ref());
        assert_eq!(
            key(DbEngine::Postgres, "nextval('a.s'::regclass)", "integer"),
            key(DbEngine::Postgres, "nextval('b.s'::regclass)", "integer")
        );
        assert_eq!(
            key(DbEngine::Postgres, "'-1'::integer", "integer"),
            key(DbEngine::MySql, "-1", "int")
        );
        assert_eq!(
            key(DbEngine::Postgres, "true", "boolean"),
            key(DbEngine::MySql, "1", "tinyint(1)")
        );
        assert_ne!(
            key(DbEngine::MySql, "abc", "varchar(3)"),
            key(DbEngine::MySql, "abd", "varchar(3)")
        );
    }

    // ---------------- SQL rendering ----------------

    fn pg_change_fixture() -> SchemaDiff {
        let mut s_orders = table(
            "src",
            "orders",
            vec![
                pk("id", "integer", 1),
                col("user_id", "bigint", false, 2),
                with_default(
                    col("status", "character varying(10)", false, 3),
                    "'new'::character varying",
                ),
                col("note", "text", true, 4),
            ],
        );
        s_orders.foreign_keys = vec![fk(
            "orders_user_fk",
            "src",
            "orders",
            &["user_id"],
            "users",
            &["id"],
        )];
        let s_users = table("src", "users", vec![pk("id", "bigint", 1)]);
        let mut s_items = table(
            "src",
            "items",
            vec![
                with_default(
                    pk("id", "integer", 1),
                    "nextval('src.items_id_seq'::regclass)",
                ),
                col("order_id", "integer", false, 2),
            ],
        );
        s_items.foreign_keys = vec![fk(
            "items_order_fk",
            "src",
            "items",
            &["order_id"],
            "orders",
            &["id"],
        )];

        let t_orders = table(
            "dst",
            "orders",
            vec![
                pk("id", "integer", 1),
                col("user_id", "integer", true, 2),
                col("status", "character varying(20)", false, 3),
                col("legacy", "text", true, 4),
            ],
        );
        let t_users = table("dst", "users", vec![pk("id", "bigint", 1)]);
        let mut t_old = table(
            "dst",
            "old_stuff",
            vec![pk("id", "integer", 1), col("user_id", "bigint", true, 2)],
        );
        t_old.foreign_keys = vec![fk(
            "old_user_fk",
            "dst",
            "old_stuff",
            &["user_id"],
            "users",
            &["id"],
        )];
        diff_schemas(
            &cache(vec![s_orders, s_users, s_items]),
            "src",
            &cache(vec![t_orders, t_users, t_old]),
            "dst",
            &pg(),
        )
    }

    #[test]
    fn postgres_sql_and_safe_order() {
        let d = pg_change_fixture();
        let stmts = all(&d, DbEngine::Postgres);
        let s = sqls(&stmts);
        let expected = [
            r#"ALTER TABLE "dst"."old_stuff" DROP CONSTRAINT "old_user_fk""#,
            r#"ALTER TABLE "dst"."orders" DROP COLUMN "legacy""#,
            r#"ALTER TABLE "dst"."orders" ALTER COLUMN "user_id" TYPE bigint USING "user_id"::bigint"#,
            r#"ALTER TABLE "dst"."orders" ALTER COLUMN "user_id" SET NOT NULL"#,
            r#"ALTER TABLE "dst"."orders" ALTER COLUMN "status" TYPE character varying(10) USING "status"::character varying(10)"#,
            r#"ALTER TABLE "dst"."orders" ALTER COLUMN "status" SET DEFAULT 'new'"#,
            r#"DROP TABLE "dst"."old_stuff""#,
            "CREATE TABLE \"dst\".\"items\" (\n  \"id\" serial NOT NULL,\n  \"order_id\" integer NOT NULL,\n  PRIMARY KEY (\"id\")\n)",
            r#"ALTER TABLE "dst"."orders" ADD COLUMN "note" text"#,
            r#"ALTER TABLE "dst"."orders" ADD CONSTRAINT "orders_user_fk" FOREIGN KEY ("user_id") REFERENCES "dst"."users" ("id")"#,
            r#"ALTER TABLE "dst"."items" ADD CONSTRAINT "items_order_fk" FOREIGN KEY ("order_id") REFERENCES "dst"."orders" ("id")"#,
        ];
        assert_eq!(s, expected);
        // Destructive flags.
        let destructive: Vec<_> = stmts
            .iter()
            .filter(|s| s.destructive)
            .map(|s| s.kind)
            .collect();
        assert_eq!(
            destructive,
            [
                DiffStatementKind::DropForeignKey,
                DiffStatementKind::DropColumn,
                DiffStatementKind::AlterColumn, // varchar(20) → varchar(10)
                DiffStatementKind::DropTable,
            ]
        );
        let narrowing = stmts
            .iter()
            .find(|s| s.sql.contains("character varying(10)"))
            .unwrap();
        assert!(narrowing.comment.as_deref().unwrap().contains("truncate"));
    }

    #[test]
    fn destructive_statements_are_omitted_by_default() {
        let d = pg_change_fixture();
        let safe = render_diff_sql(&d, DbEngine::Postgres, &RenderOptions::default());
        assert!(safe.iter().all(|s| !s.destructive));
        assert!(!safe.iter().any(|s| s.sql.starts_with("DROP TABLE")));
        assert!(
            safe.iter()
                .any(|s| s.kind == DiffStatementKind::CreateTable)
        );
        let script = render_script(&all(&d, DbEngine::Postgres));
        assert!(script.contains("-- [DESTRUCTIVE]\nDROP TABLE \"dst\".\"old_stuff\";"));
    }

    #[test]
    fn postgres_pk_change_bounces_referencing_fks() {
        let mut s_parent = table("s", "parent", vec![pk("id", "bigint", 1)]);
        let mut t_parent = table("t", "parent", vec![pk("id", "integer", 1)]);
        let mut s_child = table("s", "child", vec![col("pid", "bigint", true, 1)]);
        s_child.foreign_keys = vec![fk("child_fk", "s", "child", &["pid"], "parent", &["id"])];
        let mut t_child = table("t", "child", vec![col("pid", "bigint", true, 1)]);
        t_child.foreign_keys = vec![fk("child_fk", "t", "child", &["pid"], "parent", &["id"])];
        s_parent.columns.push(col("extra", "integer", true, 2));
        t_parent.columns.push(col("extra", "integer", true, 2));
        let d = diff_schemas(
            &cache(vec![s_parent, s_child]),
            "s",
            &cache(vec![t_parent, t_child]),
            "t",
            &pg(),
        );
        let s = sqls(&all(&d, DbEngine::Postgres))
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(
            s[0],
            r#"ALTER TABLE "t"."child" DROP CONSTRAINT "child_fk""#
        );
        assert!(s[1].contains(r#"ALTER COLUMN "id" TYPE bigint"#));
        assert_eq!(
            s.last().unwrap(),
            r#"ALTER TABLE "t"."child" ADD CONSTRAINT "child_fk" FOREIGN KEY ("pid") REFERENCES "t"."parent" ("id")"#
        );
    }

    #[test]
    fn postgres_primary_key_statements() {
        let s = cache(vec![table(
            "a",
            "t",
            vec![pk("a", "integer", 1), pk("b", "integer", 2)],
        )]);
        let t = cache(vec![table(
            "b",
            "t",
            vec![pk("a", "integer", 1), col("b", "integer", false, 2)],
        )]);
        let d = diff_schemas(&s, "a", &t, "b", &pg());
        let stmts = all(&d, DbEngine::Postgres);
        assert_eq!(
            sqls(&stmts),
            [
                r#"ALTER TABLE "b"."t" DROP CONSTRAINT "t_pkey""#,
                r#"ALTER TABLE "b"."t" ADD PRIMARY KEY ("a", "b")"#,
            ]
        );
        assert!(stmts[0].comment.as_deref().unwrap().contains("_pkey"));
    }

    #[test]
    fn mysql_sql_uses_modify_and_backticks() {
        let my = DiffOptions::new(DbEngine::MySql, DbEngine::MySql);
        let mut s_t = table(
            "app",
            "t",
            vec![
                pk("id", "int", 1),
                with_default(col("name", "varchar(20)", false, 2), "it's"),
                col("ref_id", "int", true, 3),
                with_default(col("created", "timestamp", true, 4), "CURRENT_TIMESTAMP"),
            ],
        );
        s_t.foreign_keys = vec![fk("t_ref_fk", "app", "t", &["ref_id"], "r", &["id"])];
        let mut t_t = table(
            "app",
            "t",
            vec![
                pk("id", "int(11)", 1),
                col("name", "varchar(40)", true, 2),
                col("ref_id", "int", true, 3),
            ],
        );
        t_t.foreign_keys = vec![fk("t_old_fk", "app", "t", &["ref_id"], "r2", &["id"])];
        let r = table("app", "r", vec![pk("id", "int", 1)]);
        let r2 = table("app", "r2", vec![pk("id", "int", 1)]);
        let d = diff_schemas(
            &cache(vec![s_t, r.clone()]),
            "app",
            &cache(vec![t_t, r, r2]),
            "app",
            &my,
        );
        let stmts = all(&d, DbEngine::MySql);
        assert_eq!(
            sqls(&stmts),
            [
                "ALTER TABLE `app`.`t` DROP FOREIGN KEY `t_old_fk`",
                "ALTER TABLE `app`.`t` MODIFY COLUMN `name` varchar(20) NOT NULL DEFAULT 'it''s'",
                "DROP TABLE `app`.`r2`",
                "ALTER TABLE `app`.`t` ADD COLUMN `created` timestamp DEFAULT CURRENT_TIMESTAMP",
                "ALTER TABLE `app`.`t` ADD CONSTRAINT `t_ref_fk` FOREIGN KEY (`ref_id`) REFERENCES `app`.`r` (`id`)",
            ]
        );
        let modify = &stmts[1];
        assert!(modify.destructive, "varchar(40) → varchar(20) narrows");
        assert!(
            modify
                .comment
                .as_deref()
                .unwrap()
                .contains("AUTO_INCREMENT")
        );
    }

    #[test]
    fn mysql_pk_and_string_default_escaping() {
        let my = DiffOptions::new(DbEngine::MySql, DbEngine::MySql);
        let s = cache(vec![table(
            "d",
            "t",
            vec![
                pk("a", "int", 1),
                with_default(col("p", "varchar(9)", true, 2), r"C:\x"),
            ],
        )]);
        let t = cache(vec![table("d", "t", vec![col("a", "int", false, 1)])]);
        let d = diff_schemas(&s, "d", &t, "d", &my);
        assert_eq!(
            sqls(&all(&d, DbEngine::MySql)),
            [
                r"ALTER TABLE `d`.`t` ADD COLUMN `p` varchar(9) DEFAULT 'C:\\x'",
                "ALTER TABLE `d`.`t` ADD PRIMARY KEY (`a`)",
            ]
        );
    }

    #[test]
    fn odd_identifiers_are_quoted_per_dialect() {
        let weird = r#"we"ird`name"#;
        let s = cache(vec![table(
            "s",
            weird,
            vec![col("col \"x\"", "integer", true, 1)],
        )]);
        let pg_d = diff_schemas(&s, "s", &SchemaCache::new(), "my schema", &pg());
        let sql = &all(&pg_d, DbEngine::Postgres)[0].sql;
        assert!(
            sql.starts_with(r#"CREATE TABLE "my schema"."we""ird`name" ("#),
            "{sql}"
        );
        assert!(sql.contains(r#""col ""x""" integer"#));

        let my = DiffOptions::new(DbEngine::MySql, DbEngine::MySql);
        let s = cache(vec![table("s", weird, vec![col("c`1", "int", true, 1)])]);
        let my_d = diff_schemas(&s, "s", &SchemaCache::new(), "db", &my);
        let sql = &all(&my_d, DbEngine::MySql)[0].sql;
        assert!(
            sql.starts_with("CREATE TABLE `db`.`we\"ird``name` ("),
            "{sql}"
        );
        assert!(sql.contains("`c``1` int"));
    }

    fn sqlite() -> DiffOptions {
        DiffOptions::new(DbEngine::Sqlite, DbEngine::Sqlite)
    }

    #[test]
    fn sqlite_simple_add_and_drop_column() {
        let s = cache(vec![table(
            "main",
            "t",
            vec![
                pk("id", "INTEGER", 1),
                with_default(col("flag", "INTEGER", false, 2), "0"),
            ],
        )]);
        let t = cache(vec![table(
            "main",
            "t",
            vec![pk("id", "INTEGER", 1), col("old", "TEXT", true, 2)],
        )]);
        let d = diff_schemas(&s, "main", &t, "main", &sqlite());
        let stmts = all(&d, DbEngine::Sqlite);
        assert_eq!(
            sqls(&stmts),
            [
                r#"ALTER TABLE "main"."t" DROP COLUMN "old""#,
                r#"ALTER TABLE "main"."t" ADD COLUMN "flag" INTEGER NOT NULL DEFAULT 0"#,
            ]
        );
        assert!(stmts.iter().all(|s| s.kind != DiffStatementKind::Pragma));
    }

    #[test]
    fn sqlite_rebuilds_tables_it_cannot_alter() {
        let mut s_t = table(
            "main",
            "t",
            vec![
                pk("id", "INTEGER", 1),
                col("name", "VARCHAR(10)", false, 2),
                col("pid", "INTEGER", true, 3),
            ],
        );
        s_t.foreign_keys = vec![fk("fk_t_0", "main", "t", &["pid"], "p", &["id"])];
        let t_t = table(
            "main",
            "t",
            vec![
                pk("id", "INTEGER", 1),
                col("name", "TEXT", true, 2),
                col("gone", "TEXT", true, 3),
            ],
        );
        let p = table("main", "p", vec![pk("id", "INTEGER", 1)]);
        let d = diff_schemas(
            &cache(vec![s_t, p.clone()]),
            "main",
            &cache(vec![t_t, p]),
            "main",
            &sqlite(),
        );
        let stmts = all(&d, DbEngine::Sqlite);
        assert_eq!(
            sqls(&stmts),
            [
                "PRAGMA foreign_keys = OFF",
                "PRAGMA legacy_alter_table = ON",
                "CREATE TABLE \"main\".\"_diff_new_t\" (\n  \"id\" INTEGER NOT NULL,\n  \"name\" VARCHAR(10) NOT NULL,\n  \"pid\" INTEGER,\n  PRIMARY KEY (\"id\"),\n  FOREIGN KEY (\"pid\") REFERENCES \"p\" (\"id\")\n)",
                r#"INSERT INTO "main"."_diff_new_t" ("id", "name") SELECT "id", "name" FROM "main"."t""#,
                r#"DROP TABLE "main"."t""#,
                r#"ALTER TABLE "main"."_diff_new_t" RENAME TO "t""#,
                "PRAGMA legacy_alter_table = OFF",
                "PRAGMA foreign_keys = ON",
            ]
        );
        assert!(
            stmts
                .iter()
                .filter(|s| s.kind == DiffStatementKind::RebuildTable)
                .all(|s| s.destructive)
        );
        // Without destructive statements the rebuild (and its pragmas) disappear.
        let safe = render_diff_sql(&d, DbEngine::Sqlite, &RenderOptions::default());
        assert!(safe.is_empty(), "{safe:#?}");
    }

    #[test]
    fn sqlite_create_table_inlines_fks() {
        let mut c = table("main", "c", vec![col("pid", "INTEGER", true, 1)]);
        c.foreign_keys = vec![fk("fk_c_0", "main", "c", &["pid"], "p", &["id"])];
        let d = diff_schemas(
            &cache(vec![c]),
            "main",
            &SchemaCache::new(),
            "main",
            &sqlite(),
        );
        let s = sqls(&render_diff_sql(
            &d,
            DbEngine::Sqlite,
            &RenderOptions::default(),
        ))
        .join("\n");
        assert_eq!(
            s,
            "CREATE TABLE \"main\".\"c\" (\n  \"pid\" INTEGER,\n  FOREIGN KEY (\"pid\") REFERENCES \"p\" (\"id\")\n)"
        );
    }

    #[test]
    fn cross_engine_translation_pg_to_mysql_and_sqlite() {
        let s = cache(vec![table(
            "public",
            "t",
            vec![
                with_default(
                    pk("id", "integer", 1),
                    "nextval('public.t_id_seq'::regclass)",
                ),
                with_default(col("ok", "boolean", false, 2), "true"),
                col("at", "timestamp without time zone", true, 3),
                col("doc", "jsonb", true, 4),
            ],
        )]);
        let o = DiffOptions::new(DbEngine::Postgres, DbEngine::MySql);
        let d = diff_schemas(&s, "public", &SchemaCache::new(), "app", &o);
        let stmts = all(&d, DbEngine::MySql);
        assert_eq!(
            stmts[0].kind,
            DiffStatementKind::Manual,
            "cross-engine warning first"
        );
        assert_eq!(
            sqls(&stmts),
            [
                "CREATE TABLE `app`.`t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `ok` tinyint(1) NOT NULL DEFAULT 1,\n  `at` datetime,\n  `doc` json,\n  PRIMARY KEY (`id`)\n)"
            ]
        );

        let o = DiffOptions::new(DbEngine::Postgres, DbEngine::Sqlite);
        let d = diff_schemas(&s, "public", &SchemaCache::new(), "main", &o);
        let stmts = all(&d, DbEngine::Sqlite);
        let create = stmts
            .iter()
            .find(|s| s.kind == DiffStatementKind::CreateTable)
            .unwrap();
        assert!(create.sql.contains(r#""doc" TEXT"#));
        assert!(
            create
                .comment
                .as_deref()
                .unwrap()
                .contains("auto-increment")
        );
    }

    #[test]
    fn translate_type_table() {
        assert_eq!(
            translate_type(DbEngine::MySql, DbEngine::Postgres, "int(11)"),
            ("integer".into(), true)
        );
        assert_eq!(
            translate_type(DbEngine::MySql, DbEngine::Postgres, "int unsigned").0,
            "bigint"
        );
        assert_eq!(
            translate_type(DbEngine::MySql, DbEngine::Postgres, "datetime"),
            ("timestamp".into(), true)
        );
        assert_eq!(
            translate_type(DbEngine::Postgres, DbEngine::MySql, "character varying(30)"),
            ("varchar(30)".into(), true)
        );
        assert_eq!(
            translate_type(DbEngine::Postgres, DbEngine::MySql, "uuid"),
            ("char(36)".into(), false)
        );
        assert_eq!(
            translate_type(DbEngine::Sqlite, DbEngine::Postgres, "BLOB"),
            ("bytea".into(), true)
        );
        assert_eq!(
            translate_type(DbEngine::Postgres, DbEngine::Postgres, " int4 "),
            ("int4".into(), true)
        );
    }

    #[test]
    fn script_rendering_handles_manual_and_comments() {
        let stmts = vec![
            manual("first\nsecond".into(), "t"),
            st(
                DiffStatementKind::DropTable,
                "DROP TABLE x".into(),
                true,
                Some("why".into()),
                "x",
            ),
        ];
        assert_eq!(
            render_script(&stmts),
            "-- manual: first\n-- manual: second\n\n-- why\n-- [DESTRUCTIVE]\nDROP TABLE x;\n"
        );
    }

    #[test]
    fn diff_is_deterministic() {
        let a = pg_change_fixture();
        let b = pg_change_fixture();
        assert_eq!(a, b);
        assert_eq!(all(&a, DbEngine::Postgres), all(&b, DbEngine::Postgres));
    }
}
