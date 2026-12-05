//! EXPLAIN / query plan model + per-engine plan parsers (Phase 7, child 1).
//!
//! Pure, I/O-free:
//!
//! * [`build_explain`] turns one editor statement into the `EXPLAIN` SQL for
//!   an engine + [`ExplainMode`], plus the [`TextQueryOptions`] to run it
//!   with. `Analyze` executes the statement, so it is always run with
//!   `rollback_after: true` and is refused for statements a rollback cannot
//!   undo (DDL, MySQL implicit-commit statements, transaction control,
//!   `SELECT … INTO`, several statements at once).
//! * [`parse_plan`] turns the [`TextResult`] of that query into an
//!   engine-neutral [`QueryPlan`] (an arena tree of [`PlanNode`]s) for:
//!   Postgres `FORMAT JSON`, MySQL `FORMAT=JSON` (v1 `query_block` and v2
//!   iterator JSON), MySQL `EXPLAIN ANALYZE` / `FORMAT=TREE` text and SQLite
//!   `EXPLAIN QUERY PLAN` rows.
//! * [`QueryPlan::metrics`] derives inclusive / exclusive time (or cost when
//!   the plan was not executed), the hottest node and the estimate-vs-actual
//!   row ratio.

use std::collections::HashMap;

use db_sql::{Token, TokenKind, split_sql};
use serde_json::{Map, Value};

use crate::driver::{DbEngine, TextQueryOptions, TextResult};

/// Row cap for EXPLAIN tool queries (plans are one row on PG/MySQL; SQLite
/// returns one row per plan line).
pub const EXPLAIN_MAX_ROWS: usize = 10_000;

/// Misestimation factor from which a node is flagged (actual vs estimated
/// rows differ by at least this factor in either direction).
pub const MISESTIMATE_FLAG_FACTOR: f64 = 10.0;

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

/// Whether the plan is only estimated or the statement is really executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExplainMode {
    /// Planner estimate only; the statement is not executed.
    #[default]
    Estimate,
    /// `EXPLAIN ANALYZE`: the statement IS executed (inside a transaction
    /// that is always rolled back) and actual rows / timings are reported.
    Analyze,
}

impl ExplainMode {
    pub fn label(self) -> &'static str {
        match self {
            ExplainMode::Estimate => "Estimate",
            ExplainMode::Analyze => "Analyze",
        }
    }
}

/// Shape of the EXPLAIN output, i.e. which parser applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanFormat {
    /// `EXPLAIN (FORMAT JSON[, ANALYZE, BUFFERS])`, column `QUERY PLAN`.
    PgJson,
    /// `EXPLAIN FORMAT=JSON`, column `EXPLAIN` (v1 `query_block` or v2).
    MysqlJson,
    /// `EXPLAIN ANALYZE` / `EXPLAIN FORMAT=TREE` text, column `EXPLAIN`.
    MysqlTree,
    /// `EXPLAIN QUERY PLAN` rows `id, parent, notused, detail`.
    SqliteQueryPlan,
}

/// A ready-to-run EXPLAIN tool query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainRequest {
    pub engine: DbEngine,
    pub mode: ExplainMode,
    pub format: PlanFormat,
    /// Full SQL to send (`EXPLAIN … <statement>`).
    pub sql: String,
    /// `true` for `Analyze` on PG/MySQL: the statement runs inside a
    /// transaction that is ALWAYS rolled back.
    pub rollback_after: bool,
    /// Non-fatal caveats to show next to the plan (e.g. sequences advanced
    /// by `nextval` are not rolled back).
    pub warnings: Vec<String>,
}

impl ExplainRequest {
    /// Options for `MetadataSession::query_text` / `RunToolQuery`.
    pub fn query_options(&self) -> TextQueryOptions {
        TextQueryOptions {
            max_rows: EXPLAIN_MAX_ROWS,
            rollback_after: self.rollback_after,
        }
    }
}

/// Why a statement cannot be explained in the requested mode.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExplainRefusal {
    #[error("there is no statement to explain")]
    Empty,
    #[error("EXPLAIN works on exactly one statement, but the selection holds {0}")]
    MultipleStatements(usize),
    #[error("the statement already starts with EXPLAIN; remove it and pick Estimate or Analyze")]
    AlreadyExplain,
    #[error("the statement still contains the parameter {0}; EXPLAIN needs literal values")]
    UnboundParameter(String),
    #[error("{keyword} statements cannot be explained")]
    NotExplainable { keyword: String },
    #[error("{engine} has no EXPLAIN ANALYZE; use Estimate")]
    AnalyzeUnsupported { engine: &'static str },
    #[error("Analyze refused: {reason}")]
    UnsafeForAnalyze { reason: String },
}

/// Coarse statement class from the leading keyword.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementClass {
    /// `SELECT`, `WITH`, `VALUES`, `TABLE`, `(`.
    Query,
    /// `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `REPLACE` (verb upper-cased).
    Dml(String),
    /// Schema / privilege / maintenance statements (implicit commit on MySQL).
    Ddl(String),
    /// `BEGIN`, `COMMIT`, `LOCK`, `SET`, … .
    TransactionControl(String),
    /// `EXPLAIN` / `DESCRIBE`.
    Explain,
    /// Anything else (`CALL`, `DO`, `COPY`, `SHOW`, …).
    Other(String),
}

const DDL_KEYWORDS: &[&str] = &[
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "RENAME",
    "COMMENT",
    "GRANT",
    "REVOKE",
    "REINDEX",
    "CLUSTER",
    "VACUUM",
    "ANALYZE",
    "ANALYSE",
    "OPTIMIZE",
    "REPAIR",
    "CHECK",
    "CHECKSUM",
    "INSTALL",
    "UNINSTALL",
    "FLUSH",
    "RESET",
    "PURGE",
    "IMPORT",
    "LOAD",
    "CACHE",
    "REFRESH",
    "ATTACH",
    "DETACH",
];
const TX_KEYWORDS: &[&str] = &[
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "END",
    "ABORT",
    "LOCK",
    "UNLOCK",
    "SET",
    "XA",
    "PREPARE",
    "DEALLOCATE",
    "DISCARD",
];
const DML_VERBS: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE"];
const QUERY_VERBS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE"];

fn is_word(t: &Token) -> bool {
    matches!(t.kind, TokenKind::Keyword | TokenKind::Ident)
}

fn word_is(t: &Token, w: &str) -> bool {
    is_word(t) && t.text.eq_ignore_ascii_case(w)
}

fn significant(tokens: &[Token]) -> impl Iterator<Item = &Token> {
    tokens.iter().filter(|t| !t.kind.is_trivia())
}

/// Classifies a single statement's tokens by its leading keyword.
pub fn classify_statement(tokens: &[Token]) -> StatementClass {
    let Some(first) = significant(tokens).next() else {
        return StatementClass::Other(String::new());
    };
    if first.kind == TokenKind::LParen {
        return StatementClass::Query;
    }
    let upper = first.text.to_ascii_uppercase();
    if !is_word(first) {
        return StatementClass::Other(upper);
    }
    let w = upper.as_str();
    if w == "EXPLAIN" || w == "DESCRIBE" || w == "DESC" {
        StatementClass::Explain
    } else if QUERY_VERBS.contains(&w) {
        StatementClass::Query
    } else if DML_VERBS.contains(&w) {
        StatementClass::Dml(upper)
    } else if DDL_KEYWORDS.contains(&w) {
        StatementClass::Ddl(upper)
    } else if TX_KEYWORDS.contains(&w) {
        StatementClass::TransactionControl(upper)
    } else {
        StatementClass::Other(upper)
    }
}

/// The statement's main verb at parenthesis depth 0 (`WITH x AS (…) DELETE`
/// → `DELETE`), upper-cased.
fn main_verb(tokens: &[Token]) -> Option<String> {
    let mut depth = 0usize;
    for t in significant(tokens) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && is_word(t) => {
                let up = t.text.to_ascii_uppercase();
                if up != "WITH"
                    && (QUERY_VERBS.contains(&up.as_str()) || DML_VERBS.contains(&up.as_str()))
                {
                    return Some(up);
                }
            }
            _ => {}
        }
    }
    None
}

fn has_word_at_depth0(tokens: &[Token], word: &str) -> bool {
    let mut depth = 0usize;
    for t in significant(tokens) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && word_is(t, word) => return true,
            _ => {}
        }
    }
    false
}

fn has_word(tokens: &[Token], word: &str) -> bool {
    significant(tokens).any(|t| word_is(t, word))
}

/// `true` if `word` is followed by `(` (a function call), e.g. `nextval(`.
fn calls_function(tokens: &[Token], name: &str) -> bool {
    let sig: Vec<&Token> = significant(tokens).collect();
    sig.windows(2)
        .any(|w| word_is(w[0], name) && w[1].kind == TokenKind::LParen)
}

fn unbound_parameter(tokens: &[Token]) -> Option<String> {
    significant(tokens).find_map(|t| match t.kind {
        TokenKind::Param | TokenKind::SubstVar => Some(t.text.clone()),
        TokenKind::Unknown
            if t.text == "?"
                || (t.text.len() > 1
                    && t.text.starts_with('$')
                    && t.text[1..].bytes().all(|b| b.is_ascii_digit())) =>
        {
            Some(t.text.clone())
        }
        _ => None,
    })
}

pub fn engine_label(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PostgreSQL",
        DbEngine::MySql => "MySQL",
        DbEngine::Sqlite => "SQLite",
    }
}

/// Whether `engine` supports [`ExplainMode::Analyze`].
pub fn supports_analyze(engine: DbEngine) -> bool {
    !matches!(engine, DbEngine::Sqlite)
}

/// Builds the EXPLAIN tool query for `statement` (exactly one statement; a
/// trailing `;` is fine).
pub fn build_explain(
    engine: DbEngine,
    mode: ExplainMode,
    statement: &str,
) -> Result<ExplainRequest, ExplainRefusal> {
    let stmts: Vec<_> = split_sql(statement)
        .into_iter()
        .filter(|s| !s.is_blank())
        .collect();
    let stmt = match stmts.len() {
        0 => return Err(ExplainRefusal::Empty),
        1 => &stmts[0],
        n => return Err(ExplainRefusal::MultipleStatements(n)),
    };
    let text = stmt.trimmed_text(statement);
    let tokens = &stmt.tokens;

    if let Some(p) = unbound_parameter(tokens) {
        return Err(ExplainRefusal::UnboundParameter(p));
    }

    let class = classify_statement(tokens);
    match &class {
        StatementClass::Explain => return Err(ExplainRefusal::AlreadyExplain),
        StatementClass::Query | StatementClass::Dml(_) => {}
        StatementClass::Ddl(k)
        | StatementClass::TransactionControl(k)
        | StatementClass::Other(k) => {
            if mode == ExplainMode::Analyze {
                let reason = match &class {
                    StatementClass::Ddl(_) if engine == DbEngine::MySql => {
                        format!("{k} causes an implicit COMMIT on MySQL and cannot be rolled back")
                    }
                    StatementClass::Ddl(_) => {
                        format!("{k} is DDL/maintenance; only queries and DML can be analyzed")
                    }
                    StatementClass::TransactionControl(_) => format!(
                        "{k} controls the transaction/session and would escape the rollback"
                    ),
                    _ => format!("{k} statements cannot be analyzed safely"),
                };
                return Err(ExplainRefusal::UnsafeForAnalyze { reason });
            }
            return Err(ExplainRefusal::NotExplainable {
                keyword: if k.is_empty() {
                    "This".into()
                } else {
                    k.clone()
                },
            });
        }
    }

    let verb = main_verb(tokens).unwrap_or_else(|| "SELECT".into());
    // Engine-specific verbs.
    if verb == "MERGE" && engine != DbEngine::Postgres {
        return Err(ExplainRefusal::NotExplainable {
            keyword: "MERGE".into(),
        });
    }
    if verb == "REPLACE" && engine == DbEngine::Postgres {
        return Err(ExplainRefusal::NotExplainable {
            keyword: "REPLACE".into(),
        });
    }

    let mut warnings = Vec::new();
    if mode == ExplainMode::Analyze {
        if !supports_analyze(engine) {
            return Err(ExplainRefusal::AnalyzeUnsupported {
                engine: engine_label(engine),
            });
        }
        if has_word(tokens, "OUTFILE") || has_word(tokens, "DUMPFILE") {
            return Err(ExplainRefusal::UnsafeForAnalyze {
                reason:
                    "SELECT … INTO OUTFILE/DUMPFILE writes a file that a rollback cannot remove"
                        .into(),
            });
        }
        if verb == "SELECT" && has_word_at_depth0(tokens, "INTO") {
            return Err(ExplainRefusal::UnsafeForAnalyze {
                reason:
                    "SELECT … INTO creates a table or assigns variables; run it without Analyze"
                        .into(),
            });
        }
        if engine == DbEngine::MySql && matches!(verb.as_str(), "INSERT" | "REPLACE") {
            return Err(ExplainRefusal::UnsafeForAnalyze {
                reason: "MySQL EXPLAIN ANALYZE supports SELECT, TABLE, UPDATE and DELETE only"
                    .into(),
            });
        }
        for f in ["nextval", "setval"] {
            if calls_function(tokens, f) {
                warnings.push(format!(
                    "{f}() advances a sequence; sequence changes are NOT rolled back"
                ));
            }
        }
        if engine == DbEngine::MySql && matches!(verb.as_str(), "UPDATE" | "DELETE") {
            warnings.push(
                "Changes to non-transactional (MyISAM/MEMORY) tables are NOT rolled back".into(),
            );
        }
    }

    let (sql, format) = match (engine, mode) {
        (DbEngine::Postgres, ExplainMode::Estimate) => {
            (format!("EXPLAIN (FORMAT JSON) {text}"), PlanFormat::PgJson)
        }
        (DbEngine::Postgres, ExplainMode::Analyze) => (
            format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {text}"),
            PlanFormat::PgJson,
        ),
        (DbEngine::MySql, ExplainMode::Estimate) => {
            (format!("EXPLAIN FORMAT=JSON {text}"), PlanFormat::MysqlJson)
        }
        (DbEngine::MySql, ExplainMode::Analyze) => {
            (format!("EXPLAIN ANALYZE {text}"), PlanFormat::MysqlTree)
        }
        (DbEngine::Sqlite, _) => (
            format!("EXPLAIN QUERY PLAN {text}"),
            PlanFormat::SqliteQueryPlan,
        ),
    };

    Ok(ExplainRequest {
        engine,
        mode,
        format,
        sql,
        rollback_after: mode == ExplainMode::Analyze,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Plan model
// ---------------------------------------------------------------------------

/// One plan operator. Timings are milliseconds; `actual_*_ms`, `actual_rows`
/// and `est_rows` are PER LOOP (as Postgres and MySQL report them).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlanNode {
    /// Index in [`QueryPlan::nodes`] (pre-order).
    pub id: usize,
    pub parent: Option<usize>,
    pub depth: usize,
    pub children: Vec<usize>,

    /// Operator / node type (`Seq Scan`, `Nested loop inner join`, `SCAN`).
    pub operation: String,
    /// Table / relation (possibly schema-qualified).
    pub relation: Option<String>,
    /// Alias, when different from the relation.
    pub alias: Option<String>,
    /// Index used.
    pub index: Option<String>,
    /// Conditions / sort keys / free text.
    pub detail: Option<String>,

    pub startup_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub est_rows: Option<f64>,
    pub actual_rows: Option<f64>,
    pub loops: Option<f64>,
    pub actual_startup_ms: Option<f64>,
    pub actual_total_ms: Option<f64>,
    /// ANALYZE ran but this node never executed.
    pub never_executed: bool,

    /// Engine-specific key/values for the detail panel.
    pub extra: Vec<(String, String)>,
}

impl PlanNode {
    pub fn new(operation: impl Into<String>) -> Self {
        Self {
            operation: operation.into(),
            ..Default::default()
        }
    }

    /// `true` if actual (ANALYZE) figures are present.
    pub fn has_actuals(&self) -> bool {
        self.never_executed || self.actual_rows.is_some() || self.actual_total_ms.is_some()
    }

    /// Short one-line label: `Seq Scan on orders o using idx`.
    pub fn label(&self) -> String {
        let mut s = self.operation.clone();
        if let Some(rel) = &self.relation {
            s.push_str(" on ");
            s.push_str(rel);
            if let Some(alias) = &self.alias {
                s.push(' ');
                s.push_str(alias);
            }
        }
        if let Some(idx) = &self.index {
            s.push_str(" using ");
            s.push_str(idx);
        }
        s
    }

    /// `actual / estimated` rows (per loop), both floored at 1 so empty
    /// results stay finite. `> 1` = underestimated, `< 1` = overestimated.
    pub fn row_ratio(&self) -> Option<f64> {
        if self.never_executed {
            return None;
        }
        let a = self.actual_rows?;
        let e = self.est_rows?;
        Some(a.max(1.0) / e.max(1.0))
    }
}

/// Magnitude of a [`PlanNode::row_ratio`] (always `>= 1`).
pub fn misestimate_factor(ratio: f64) -> f64 {
    if ratio >= 1.0 { ratio } else { 1.0 / ratio }
}

/// Parsed plan: arena of nodes in pre-order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueryPlan {
    pub format: Option<PlanFormat>,
    pub nodes: Vec<PlanNode>,
    pub roots: Vec<usize>,
    pub planning_ms: Option<f64>,
    pub execution_ms: Option<f64>,
    /// Plan-level notes (triggers, "not executable by iterator executor"…).
    pub notes: Vec<String>,
}

impl QueryPlan {
    /// Appends `node` under `parent` (or as a root) and returns its id.
    pub fn add(&mut self, parent: Option<usize>, mut node: PlanNode) -> usize {
        let id = self.nodes.len();
        node.id = id;
        node.parent = parent;
        node.children.clear();
        node.depth = parent.map_or(0, |p| self.nodes[p].depth + 1);
        self.nodes.push(node);
        match parent {
            Some(p) => self.nodes[p].children.push(id),
            None => self.roots.push(id),
        }
        id
    }

    pub fn node(&self, id: usize) -> Option<&PlanNode> {
        self.nodes.get(id)
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// `true` if any node carries ANALYZE actuals.
    pub fn analyzed(&self) -> bool {
        self.nodes.iter().any(PlanNode::has_actuals)
    }

    /// Ids in display order (pre-order), skipping descendants of nodes for
    /// which `collapsed(id)` is true.
    pub fn visible(&self, collapsed: impl Fn(usize) -> bool) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            out.push(id);
            if !collapsed(id) {
                stack.extend(self.nodes[id].children.iter().rev().copied());
            }
        }
        out
    }

    /// Derived per-node metrics.
    pub fn metrics(&self) -> PlanMetrics {
        compute_metrics(self)
    }
}

/// What the proportional bars are based on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WeightBasis {
    /// Exclusive actual time (ANALYZE).
    Time,
    /// Exclusive estimated cost.
    Cost,
    /// No numbers (SQLite).
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NodeMetrics {
    /// Time spent in this node and its children, over all loops.
    pub inclusive_ms: Option<f64>,
    /// Time spent in this node alone (inclusive minus children, `>= 0`).
    pub exclusive_ms: Option<f64>,
    pub inclusive_cost: Option<f64>,
    pub exclusive_cost: Option<f64>,
    /// Share of the plan's total exclusive weight in `[0, 1]`.
    pub weight: f64,
    /// See [`PlanNode::row_ratio`].
    pub row_ratio: Option<f64>,
}

impl NodeMetrics {
    /// `true` if actual vs. estimated rows differ by at least
    /// [`MISESTIMATE_FLAG_FACTOR`].
    pub fn is_misestimated(&self) -> bool {
        self.row_ratio
            .is_some_and(|r| misestimate_factor(r) >= MISESTIMATE_FLAG_FACTOR)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlanMetrics {
    pub nodes: Vec<NodeMetrics>,
    pub basis: WeightBasis,
    /// Node with the largest exclusive weight (time, else cost).
    pub hottest: Option<usize>,
    /// Sum of root inclusive times.
    pub total_ms: Option<f64>,
    /// Sum of root inclusive costs.
    pub total_cost: Option<f64>,
    /// Node with the largest misestimation factor (if flagged).
    pub worst_misestimate: Option<usize>,
}

fn compute_metrics(plan: &QueryPlan) -> PlanMetrics {
    let n = plan.nodes.len();
    let mut m = vec![NodeMetrics::default(); n];
    // Children always have larger ids (pre-order), so a reverse sweep sees
    // every child before its parent.
    for id in (0..n).rev() {
        let node = &plan.nodes[id];
        let child_ms: Vec<Option<f64>> = node.children.iter().map(|&c| m[c].inclusive_ms).collect();
        let child_cost: Vec<Option<f64>> =
            node.children.iter().map(|&c| m[c].inclusive_cost).collect();
        let sum = |v: &[Option<f64>]| -> Option<f64> {
            v.iter()
                .any(Option::is_some)
                .then(|| v.iter().flatten().sum())
        };
        let own_ms = if node.never_executed {
            Some(0.0)
        } else {
            node.actual_total_ms.map(|t| t * node.loops.unwrap_or(1.0))
        };
        let inc_ms = own_ms.or_else(|| sum(&child_ms));
        let exc_ms = inc_ms.map(|i| (i - sum(&child_ms).unwrap_or(0.0)).max(0.0));
        let inc_cost = node.total_cost.or_else(|| sum(&child_cost));
        let exc_cost = inc_cost.map(|i| (i - sum(&child_cost).unwrap_or(0.0)).max(0.0));
        m[id] = NodeMetrics {
            inclusive_ms: inc_ms,
            exclusive_ms: exc_ms,
            inclusive_cost: inc_cost,
            exclusive_cost: exc_cost,
            weight: 0.0,
            row_ratio: node.row_ratio(),
        };
    }

    let basis = if m.iter().any(|x| x.exclusive_ms.is_some()) {
        WeightBasis::Time
    } else if m.iter().any(|x| x.exclusive_cost.is_some()) {
        WeightBasis::Cost
    } else {
        WeightBasis::None
    };
    let excl = |x: &NodeMetrics| match basis {
        WeightBasis::Time => x.exclusive_ms.unwrap_or(0.0),
        WeightBasis::Cost => x.exclusive_cost.unwrap_or(0.0),
        WeightBasis::None => 0.0,
    };
    let total: f64 = m.iter().map(excl).sum();
    let mut hottest = None;
    let mut best = 0.0;
    for (id, x) in m.iter_mut().enumerate() {
        let e = excl(x);
        x.weight = if total > 0.0 {
            (e / total).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if e > best {
            best = e;
            hottest = Some(id);
        }
    }
    let mut worst = None;
    let mut worst_f = MISESTIMATE_FLAG_FACTOR;
    for (id, x) in m.iter().enumerate() {
        if let Some(r) = x.row_ratio {
            let f = misestimate_factor(r);
            if f >= worst_f {
                worst_f = f;
                worst = Some(id);
            }
        }
    }
    let root_sum = |f: &dyn Fn(&NodeMetrics) -> Option<f64>| -> Option<f64> {
        let v: Vec<f64> = plan.roots.iter().filter_map(|&r| f(&m[r])).collect();
        (!v.is_empty()).then(|| v.iter().sum())
    };
    let total_ms = root_sum(&|x| x.inclusive_ms);
    let total_cost = root_sum(&|x| x.inclusive_cost);
    PlanMetrics {
        nodes: m,
        basis,
        hottest,
        total_ms,
        total_cost,
        worst_misestimate: worst,
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanParseError {
    #[error("the server returned no plan rows")]
    NoRows,
    #[error("invalid plan JSON: {0}")]
    Json(String),
    #[error("unexpected plan shape: {0}")]
    Shape(String),
}

/// Parses the result of an [`ExplainRequest`] with the matching parser.
pub fn parse_plan(format: PlanFormat, result: &TextResult) -> Result<QueryPlan, PlanParseError> {
    let mut plan = match format {
        PlanFormat::PgJson => parse_pg_json(&first_column_text(result)?),
        PlanFormat::MysqlJson => parse_mysql_json(&first_column_text(result)?),
        PlanFormat::MysqlTree => parse_mysql_tree(&first_column_text(result)?),
        PlanFormat::SqliteQueryPlan => parse_sqlite_plan(result),
    }?;
    plan.format = Some(format);
    Ok(plan)
}

/// Human-readable raw server output for the "raw" toggle.
pub fn raw_plan_text(format: PlanFormat, result: &TextResult) -> String {
    match format {
        PlanFormat::SqliteQueryPlan => {
            let mut out = String::new();
            for (i, row) in result.rows.iter().enumerate() {
                let get = |c: &str| result.get(i, c).unwrap_or("");
                let line = if result.column_index("detail").is_some() {
                    format!("{:>4} {:>4}  {}", get("id"), get("parent"), get("detail"))
                } else {
                    row.iter()
                        .map(|c| c.as_deref().unwrap_or("NULL"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                out.push_str(&line);
                out.push('\n');
            }
            out
        }
        _ => first_column_text(result).unwrap_or_default(),
    }
}

/// Every row's first cell joined with `\n` (PG text plans come as one row
/// per line; JSON/tree plans as a single cell).
fn first_column_text(result: &TextResult) -> Result<String, PlanParseError> {
    if result.rows.is_empty() {
        return Err(PlanParseError::NoRows);
    }
    Ok(result
        .rows
        .iter()
        .filter_map(|r| r.first().cloned().flatten())
        .collect::<Vec<_>>()
        .join("\n"))
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(a) if a.iter().all(|x| !x.is_object() && !x.is_array()) => Some(
            a.iter()
                .filter_map(scalar_text)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    }
}

fn str_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(scalar_text).filter(|s| !s.is_empty())
}

// --- Postgres -------------------------------------------------------------

const PG_CONSUMED: &[&str] = &[
    "Node Type",
    "Plans",
    "Relation Name",
    "Schema",
    "Alias",
    "Index Name",
    "Startup Cost",
    "Total Cost",
    "Plan Rows",
    "Actual Rows",
    "Actual Loops",
    "Actual Startup Time",
    "Actual Total Time",
];
const PG_DETAIL_KEYS: &[&str] = &[
    "Index Cond",
    "Recheck Cond",
    "Hash Cond",
    "Merge Cond",
    "Join Filter",
    "Filter",
    "TID Cond",
    "Sort Key",
    "Group Key",
    "Presorted Key",
    "One-Time Filter",
];

/// Parses `EXPLAIN (FORMAT JSON …)` output.
pub fn parse_pg_json(text: &str) -> Result<QueryPlan, PlanParseError> {
    let v: Value =
        serde_json::from_str(text.trim()).map_err(|e| PlanParseError::Json(e.to_string()))?;
    let top = match &v {
        Value::Array(a) => a.first(),
        Value::Object(_) => Some(&v),
        _ => None,
    }
    .and_then(Value::as_object)
    .ok_or_else(|| PlanParseError::Shape("expected [ { \"Plan\": … } ]".into()))?;
    let root = top
        .get("Plan")
        .and_then(Value::as_object)
        .ok_or_else(|| PlanParseError::Shape("missing \"Plan\"".into()))?;

    let mut plan = QueryPlan {
        planning_ms: num(top.get("Planning Time")),
        execution_ms: num(top.get("Execution Time")),
        ..Default::default()
    };
    pg_node(&mut plan, None, root);
    if let Some(Value::Array(trigs)) = top.get("Triggers") {
        for t in trigs.iter().filter_map(Value::as_object) {
            let name = str_field(t, "Trigger Name").unwrap_or_else(|| "trigger".into());
            let time = num(t.get("Time"))
                .map(|x| format!("{x:.3} ms"))
                .unwrap_or_default();
            let calls = num(t.get("Calls"))
                .map(|x| format!(", {x} calls"))
                .unwrap_or_default();
            plan.notes.push(format!("Trigger {name}: {time}{calls}"));
        }
    }
    Ok(plan)
}

fn pg_node(plan: &mut QueryPlan, parent: Option<usize>, obj: &Map<String, Value>) {
    let node_type = str_field(obj, "Node Type").unwrap_or_else(|| "Plan".into());
    let operation = match (node_type.as_str(), str_field(obj, "Operation")) {
        ("ModifyTable", Some(op)) => op,
        ("Aggregate", _) => match str_field(obj, "Strategy").as_deref() {
            Some("Hashed") => "HashAggregate".into(),
            Some("Sorted") => "GroupAggregate".into(),
            Some("Mixed") => "MixedAggregate".into(),
            _ => node_type.clone(),
        },
        _ => node_type.clone(),
    };
    let relation = str_field(obj, "Relation Name")
        .map(|r| match str_field(obj, "Schema") {
            Some(s) => format!("{s}.{r}"),
            None => r,
        })
        .or_else(|| str_field(obj, "CTE Name"))
        .or_else(|| str_field(obj, "Function Name"));
    let alias = str_field(obj, "Alias").filter(|a| {
        Some(a.as_str()) != str_field(obj, "Relation Name").as_deref()
            && Some(a.as_str()) != relation.as_deref()
    });
    let detail_lines: Vec<String> = PG_DETAIL_KEYS
        .iter()
        .filter_map(|k| str_field(obj, k).map(|v| format!("{k}: {v}")))
        .collect();
    let loops = num(obj.get("Actual Loops"));
    let mut extra = Vec::new();
    for (k, v) in obj {
        if PG_CONSUMED.contains(&k.as_str()) || PG_DETAIL_KEYS.contains(&k.as_str()) {
            continue;
        }
        let Some(s) = scalar_text(v) else { continue };
        if k.ends_with(" Blocks") && s == "0" {
            continue;
        }
        extra.push((k.clone(), s));
    }
    let node = PlanNode {
        operation,
        relation,
        alias,
        index: str_field(obj, "Index Name"),
        detail: (!detail_lines.is_empty()).then(|| detail_lines.join("\n")),
        startup_cost: num(obj.get("Startup Cost")),
        total_cost: num(obj.get("Total Cost")),
        est_rows: num(obj.get("Plan Rows")),
        actual_rows: num(obj.get("Actual Rows")),
        loops,
        actual_startup_ms: num(obj.get("Actual Startup Time")),
        actual_total_ms: num(obj.get("Actual Total Time")),
        never_executed: loops == Some(0.0),
        extra,
        ..Default::default()
    };
    let id = plan.add(parent, node);
    if let Some(Value::Array(children)) = obj.get("Plans") {
        for c in children.iter().filter_map(Value::as_object) {
            pg_node(plan, Some(id), c);
        }
    }
}

// --- MySQL JSON -------------------------------------------------------------

/// Parses `EXPLAIN FORMAT=JSON` output (v1 `query_block` or v2 iterator
/// JSON with `operation` / `inputs`).
pub fn parse_mysql_json(text: &str) -> Result<QueryPlan, PlanParseError> {
    let v: Value =
        serde_json::from_str(text.trim()).map_err(|e| PlanParseError::Json(e.to_string()))?;
    let obj = v
        .as_object()
        .ok_or_else(|| PlanParseError::Shape("expected a JSON object".into()))?;
    let mut plan = QueryPlan::default();
    if let Some(qb) = obj.get("query_block").and_then(Value::as_object) {
        mysql_query_block(&mut plan, None, qb);
    } else if obj.contains_key("operation") {
        mysql_v2_node(&mut plan, None, obj);
    } else {
        return Err(PlanParseError::Shape(
            "expected \"query_block\" (v1) or \"operation\" (v2)".into(),
        ));
    }
    Ok(plan)
}

fn mysql_query_block(plan: &mut QueryPlan, parent: Option<usize>, qb: &Map<String, Value>) {
    let mut node = PlanNode::new("Query Block");
    if let Some(id) = str_field(qb, "select_id") {
        node.operation = format!("Query Block #{id}");
    }
    node.total_cost = qb
        .get("cost_info")
        .and_then(Value::as_object)
        .and_then(|c| num(c.get("query_cost")));
    node.detail = str_field(qb, "message");
    let id = plan.add(parent, node);
    mysql_children(plan, id, qb);
}

const MYSQL_WRAPPERS: &[(&str, &str)] = &[
    ("ordering_operation", "Sort"),
    ("grouping_operation", "Group"),
    ("duplicates_removal", "Distinct"),
    ("windowing", "Window"),
    ("buffer_result", "Buffer Result"),
];
const MYSQL_SUBQUERY_KEYS: &[(&str, &str)] = &[
    ("select_list_subqueries", "Select-list subquery"),
    ("attached_subqueries", "Attached subquery"),
    ("optimized_away_subqueries", "Optimized-away subquery"),
    ("having_subqueries", "HAVING subquery"),
    ("order_by_subqueries", "ORDER BY subquery"),
    ("group_by_subqueries", "GROUP BY subquery"),
    ("update_value_subqueries", "SET subquery"),
];

/// Adds the plan children found in a v1 object, in a fixed key order (JSON
/// object key order is not preserved).
fn mysql_children(plan: &mut QueryPlan, parent: usize, obj: &Map<String, Value>) {
    for (key, label) in MYSQL_WRAPPERS {
        if let Some(w) = obj.get(*key).and_then(Value::as_object) {
            let mut node = PlanNode::new(*label);
            for flag in ["using_filesort", "using_temporary_table"] {
                if w.get(flag) == Some(&Value::Bool(true)) {
                    node.extra.push((flag.to_string(), "true".into()));
                }
            }
            let flags: Vec<&str> = node
                .extra
                .iter()
                .map(|(k, _)| match k.as_str() {
                    "using_filesort" => "filesort",
                    _ => "temporary table",
                })
                .collect();
            if !flags.is_empty() {
                node.detail = Some(format!("using {}", flags.join(", ")));
            }
            let id = plan.add(Some(parent), node);
            mysql_children(plan, id, w);
        }
    }
    if let Some(u) = obj.get("union_result").and_then(Value::as_object) {
        let mut node = PlanNode::new(
            if u.get("using_temporary_table") == Some(&Value::Bool(true)) {
                "Union (temporary)"
            } else {
                "Union"
            },
        );
        node.relation = str_field(u, "table_name");
        let id = plan.add(Some(parent), node);
        if let Some(Value::Array(specs)) = u.get("query_specifications") {
            for s in specs.iter().filter_map(Value::as_object) {
                mysql_children(plan, id, s);
            }
        }
    }
    if let Some(Value::Array(items)) = obj.get("nested_loop") {
        let id = plan.add(Some(parent), PlanNode::new("Nested Loop"));
        for it in items.iter().filter_map(Value::as_object) {
            mysql_children(plan, id, it);
        }
    }
    if let Some(t) = obj.get("table").and_then(Value::as_object) {
        mysql_table(plan, parent, t);
    }
    if let Some(qb) = obj.get("query_block").and_then(Value::as_object) {
        mysql_query_block(plan, Some(parent), qb);
    }
    for (key, label) in MYSQL_SUBQUERY_KEYS {
        if let Some(Value::Array(subs)) = obj.get(*key) {
            for s in subs.iter().filter_map(Value::as_object) {
                let mut node = PlanNode::new(*label);
                if s.get("dependent") == Some(&Value::Bool(true)) {
                    node.detail = Some("dependent".into());
                }
                let id = plan.add(Some(parent), node);
                mysql_children(plan, id, s);
            }
        }
    }
}

fn mysql_access_label(access: &str) -> &str {
    match access {
        "ALL" => "Full Table Scan",
        "index" => "Full Index Scan",
        "range" => "Index Range Scan",
        "ref" => "Index Lookup",
        "eq_ref" => "Unique Key Lookup",
        "ref_or_null" => "Index Lookup (or NULL)",
        "const" => "Constant Row",
        "system" => "System Row",
        "fulltext" => "Fulltext Index",
        "index_merge" => "Index Merge",
        "unique_subquery" => "Unique Subquery",
        "index_subquery" => "Index Subquery",
        other => other,
    }
}

fn mysql_table(plan: &mut QueryPlan, parent: usize, t: &Map<String, Value>) {
    let access = str_field(t, "access_type");
    let mut op = access
        .as_deref()
        .map(mysql_access_label)
        .unwrap_or("Table")
        .to_string();
    for dml in ["update", "delete", "insert"] {
        if t.get(dml) == Some(&Value::Bool(true)) {
            let mut verb = dml.to_string();
            verb[..1].make_ascii_uppercase();
            op = format!("{verb}: {op}");
        }
    }
    let cost = t.get("cost_info").and_then(Value::as_object);
    let read = cost.and_then(|c| num(c.get("read_cost")));
    let eval = cost.and_then(|c| num(c.get("eval_cost")));
    let mut node = PlanNode::new(op);
    node.relation = str_field(t, "table_name");
    node.index = str_field(t, "key");
    node.detail = str_field(t, "attached_condition").or_else(|| str_field(t, "message"));
    node.est_rows = num(t.get("rows_examined_per_scan"));
    node.total_cost = match (read, eval) {
        (None, None) => None,
        (r, e) => Some(r.unwrap_or(0.0) + e.unwrap_or(0.0)),
    };
    for k in [
        "access_type",
        "possible_keys",
        "used_key_parts",
        "key_length",
        "ref",
        "rows_produced_per_join",
        "filtered",
        "using_index",
        "using_join_buffer",
        "index_condition",
        "used_columns",
    ] {
        if let Some(s) = str_field(t, k) {
            node.extra.push((k.to_string(), s));
        }
    }
    if let Some(c) = cost {
        for k in [
            "read_cost",
            "eval_cost",
            "prefix_cost",
            "data_read_per_join",
        ] {
            if let Some(s) = str_field(c, k) {
                node.extra.push((k.to_string(), s));
            }
        }
    }
    let id = plan.add(Some(parent), node);
    if let Some(m) = t
        .get("materialized_from_subquery")
        .and_then(Value::as_object)
    {
        let mid = plan.add(Some(id), PlanNode::new("Materialize"));
        mysql_children(plan, mid, m);
    }
    // Subqueries attached to the table.
    let mut sub = Map::new();
    for (key, _) in MYSQL_SUBQUERY_KEYS {
        if let Some(v) = t.get(*key) {
            sub.insert((*key).to_string(), v.clone());
        }
    }
    if !sub.is_empty() {
        mysql_children(plan, id, &sub);
    }
}

fn mysql_v2_node(plan: &mut QueryPlan, parent: Option<usize>, obj: &Map<String, Value>) {
    let mut node = PlanNode::new(str_field(obj, "operation").unwrap_or_else(|| "Operation".into()));
    node.relation = str_field(obj, "table_name");
    node.alias = str_field(obj, "alias").filter(|a| Some(a) != node.relation.as_ref());
    node.index = str_field(obj, "index_name");
    node.detail = str_field(obj, "condition");
    node.startup_cost = num(obj.get("estimated_first_row_cost"));
    node.total_cost = num(obj.get("estimated_total_cost"));
    node.est_rows = num(obj.get("estimated_rows"));
    node.actual_rows = num(obj.get("actual_rows"));
    node.loops = num(obj.get("actual_loops"));
    node.actual_startup_ms = num(obj.get("actual_first_row_ms"));
    node.actual_total_ms = num(obj.get("actual_last_row_ms"));
    node.never_executed = node.loops == Some(0.0);
    for k in [
        "access_type",
        "join_type",
        "join_algorithm",
        "covering",
        "query",
    ] {
        if let Some(s) = str_field(obj, k) {
            node.extra.push((k.to_string(), s));
        }
    }
    let id = plan.add(parent, node);
    if let Some(Value::Array(inputs)) = obj.get("inputs") {
        for i in inputs.iter().filter_map(Value::as_object) {
            mysql_v2_node(plan, Some(id), i);
        }
    }
}

// --- MySQL tree text ----------------------------------------------------------

const MYSQL_NOT_EXECUTABLE: &str = "<not executable by iterator executor>";

/// Parses MySQL `EXPLAIN ANALYZE` / `EXPLAIN FORMAT=TREE` text:
/// `-> Op  (cost=a..b rows=n) (actual time=x..y rows=r loops=l)`, indented
/// four spaces per level.
pub fn parse_mysql_tree(text: &str) -> Result<QueryPlan, PlanParseError> {
    let mut plan = QueryPlan::default();
    // (indent, node id)
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let body = line.trim_start();
        let Some(desc_full) = body.strip_prefix("->") else {
            // Continuation of the previous node's description.
            if let Some(&(_, last)) = stack.last() {
                let n = &mut plan.nodes[last];
                let d = n.detail.get_or_insert_with(String::new);
                if !d.is_empty() {
                    d.push('\n');
                }
                d.push_str(body.trim());
            }
            continue;
        };
        let desc_full = desc_full.trim();
        if desc_full == MYSQL_NOT_EXECUTABLE {
            plan.notes.push(
                "MySQL cannot EXPLAIN ANALYZE this statement (not executable by the iterator \
                 executor, e.g. a single-table UPDATE/DELETE); nothing was executed. Use Estimate."
                    .into(),
            );
            continue;
        }
        while stack.last().is_some_and(|&(ind, _)| ind >= indent) {
            stack.pop();
        }
        let parent = stack.last().map(|&(_, id)| id);
        let node = mysql_tree_line(desc_full);
        let id = plan.add(parent, node);
        stack.push((indent, id));
    }
    if plan.nodes.is_empty() && plan.notes.is_empty() {
        return Err(PlanParseError::Shape("no `->` plan lines".into()));
    }
    Ok(plan)
}

/// Parses `k=v k=v` pairs.
fn kv_pairs(s: &str) -> Vec<(&str, &str)> {
    s.split_whitespace()
        .filter_map(|p| p.split_once('='))
        .collect()
}

/// `a..b` → `(Some(a), Some(b))`; `b` → `(None, Some(b))`.
fn range_pair(v: &str) -> (Option<f64>, Option<f64>) {
    match v.split_once("..") {
        Some((a, b)) => (a.parse().ok(), b.parse().ok()),
        None => (None, v.parse().ok()),
    }
}

/// Finds `(<prefix>…)` and returns the inside after `prefix`.
fn group_after<'a>(s: &'a str, prefix: &str) -> Option<(usize, &'a str)> {
    let start = s.rfind(prefix)?;
    let inner_start = start + prefix.len();
    let end = s[inner_start..].find(')')? + inner_start;
    Some((start, &s[inner_start..end]))
}

fn mysql_tree_line(desc_full: &str) -> PlanNode {
    let cost = group_after(desc_full, "(cost=");
    let actual = group_after(desc_full, "(actual ");
    let never = desc_full.rfind("(never executed)");
    let split = [cost.map(|c| c.0), actual.map(|a| a.0), never]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(desc_full.len());
    let desc = desc_full[..split].trim_end();

    let mut node = mysql_tree_desc(desc);
    if let Some((_, inner)) = cost {
        // inner = "0.75 rows=5" (the `cost=` prefix was consumed).
        let mut parts = inner.split_whitespace();
        if let Some(c) = parts.next() {
            let (s, t) = range_pair(c);
            node.startup_cost = s;
            node.total_cost = t;
        }
        for (k, v) in kv_pairs(inner) {
            if k == "rows" {
                node.est_rows = v.parse().ok();
            }
        }
    }
    if let Some((_, inner)) = actual {
        for (k, v) in kv_pairs(inner) {
            match k {
                "time" => {
                    let (s, t) = range_pair(v);
                    node.actual_startup_ms = s;
                    node.actual_total_ms = t;
                }
                "rows" => node.actual_rows = v.parse().ok(),
                "loops" => node.loops = v.parse().ok(),
                _ => {}
            }
        }
    }
    if never.is_some() && actual.is_none() {
        node.never_executed = true;
        node.loops = Some(0.0);
    }
    node
}

/// Splits a tree description into operation / relation / index / detail.
fn mysql_tree_desc(desc: &str) -> PlanNode {
    let mut node = PlanNode::new(desc);
    let colon = desc.find(": ");
    let on = desc.find(" on ");
    for (prefix, op) in [
        ("Delete from ", "Delete"),
        ("Update ", "Update"),
        ("Insert into ", "Insert"),
    ] {
        if let Some(rest) = desc.strip_prefix(prefix) {
            let (rel, tail) = rest.split_once(' ').unwrap_or((rest, ""));
            node.operation = op.into();
            node.relation = Some(rel.to_string());
            node.detail = (!tail.trim().is_empty()).then(|| tail.trim().to_string());
            return node;
        }
    }
    match (colon, on) {
        (Some(c), o) if o.is_none_or(|o| c < o) => {
            node.operation = desc[..c].trim().to_string();
            node.detail = Some(desc[c + 2..].trim().to_string());
        }
        (_, Some(o)) => {
            node.operation = desc[..o].trim().to_string();
            let rest = desc[o + 4..].trim();
            let (rel, mut tail) = rest.split_once(' ').unwrap_or((rest, ""));
            node.relation = Some(rel.to_string());
            tail = tail.trim();
            if let Some(after) = tail.strip_prefix("using ") {
                let (idx, t) = after.split_once(' ').unwrap_or((after, ""));
                node.index = Some(idx.trim_end_matches(',').to_string());
                tail = t.trim();
            }
            if !tail.is_empty() {
                node.detail = Some(tail.to_string());
            }
        }
        _ => {}
    }
    node
}

// --- SQLite -------------------------------------------------------------------

/// Parses `EXPLAIN QUERY PLAN` rows (`id, parent, notused, detail`) into a
/// tree by `parent`.
pub fn parse_sqlite_plan(result: &TextResult) -> Result<QueryPlan, PlanParseError> {
    if result.column_index("detail").is_none() {
        return Err(PlanParseError::Shape(
            "expected columns id, parent, notused, detail".into(),
        ));
    }
    let mut plan = QueryPlan::default();
    let mut by_id: HashMap<i64, usize> = HashMap::new();
    for i in 0..result.len() {
        let id: Option<i64> = result.get(i, "id").and_then(|s| s.parse().ok());
        let parent: Option<i64> = result.get(i, "parent").and_then(|s| s.parse().ok());
        let detail = result.get(i, "detail").unwrap_or("").trim();
        let node = sqlite_node(detail);
        let parent_idx = parent.and_then(|p| by_id.get(&p).copied());
        let idx = plan.add(parent_idx, node);
        if let Some(id) = id {
            by_id.insert(id, idx);
        }
    }
    Ok(plan)
}

fn sqlite_node(detail: &str) -> PlanNode {
    let mut node = PlanNode::new(detail);
    for verb in ["SEARCH", "SCAN"] {
        let Some(rest) = detail.strip_prefix(verb).and_then(|r| r.strip_prefix(' ')) else {
            continue;
        };
        let rest = rest.strip_prefix("TABLE ").unwrap_or(rest);
        if rest.starts_with("CONSTANT ROW") || rest.starts_with("SUBQUERY") {
            return node;
        }
        node.operation = verb.into();
        let (head, using) = match rest.find(" USING ") {
            Some(u) => (&rest[..u], Some(&rest[u + 7..])),
            None => (rest, None),
        };
        let (rel, alias) = match head.split_once(" AS ") {
            Some((r, a)) => (r.trim(), Some(a.trim())),
            None => (head.trim(), None),
        };
        node.relation = Some(rel.to_string());
        node.alias = alias.map(str::to_string);
        if let Some(u) = using {
            let (idx, tail) = if let Some(r) = u.strip_prefix("INTEGER PRIMARY KEY") {
                ("INTEGER PRIMARY KEY".to_string(), r)
            } else if let Some(r) = u.strip_prefix("COVERING INDEX ") {
                node.extra.push(("covering".into(), "true".into()));
                let (i, t) = r.split_once(' ').unwrap_or((r, ""));
                (i.to_string(), t)
            } else if let Some(r) = u
                .strip_prefix("INDEX ")
                .or_else(|| u.strip_prefix("PRIMARY KEY "))
            {
                let (i, t) = r.split_once(' ').unwrap_or((r, ""));
                (i.to_string(), t)
            } else {
                (u.to_string(), "")
            };
            node.index = Some(idx);
            let tail = tail.trim();
            if !tail.is_empty() {
                node.detail = Some(tail.to_string());
            }
        }
        return node;
    }
    node
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn one_cell(col: &str, text: &str) -> TextResult {
        TextResult {
            columns: vec![col.into()],
            rows: vec![vec![Some(text.into())]],
        }
    }

    fn ops(plan: &QueryPlan) -> Vec<(usize, String)> {
        plan.nodes
            .iter()
            .map(|n| (n.depth, n.operation.clone()))
            .collect()
    }

    // --- builders -------------------------------------------------------

    #[test]
    fn builds_pg_estimate_and_analyze() {
        let r = build_explain(
            DbEngine::Postgres,
            ExplainMode::Estimate,
            "SELECT * FROM t;\n",
        )
        .unwrap();
        assert_eq!(r.sql, "EXPLAIN (FORMAT JSON) SELECT * FROM t");
        assert_eq!(r.format, PlanFormat::PgJson);
        assert!(!r.rollback_after);
        assert!(!r.query_options().rollback_after);

        let r = build_explain(
            DbEngine::Postgres,
            ExplainMode::Analyze,
            "UPDATE t SET a = 1 WHERE id = 2",
        )
        .unwrap();
        assert_eq!(
            r.sql,
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) UPDATE t SET a = 1 WHERE id = 2"
        );
        assert!(r.rollback_after);
        assert_eq!(
            r.query_options(),
            TextQueryOptions {
                max_rows: EXPLAIN_MAX_ROWS,
                rollback_after: true
            }
        );
    }

    #[test]
    fn builds_mysql_estimate_and_analyze() {
        let r = build_explain(DbEngine::MySql, ExplainMode::Estimate, "select 1").unwrap();
        assert_eq!(r.sql, "EXPLAIN FORMAT=JSON select 1");
        assert_eq!(r.format, PlanFormat::MysqlJson);
        assert!(!r.rollback_after);

        let r = build_explain(
            DbEngine::MySql,
            ExplainMode::Analyze,
            "DELETE o FROM o JOIN c ON c.id = o.cid WHERE c.name = 'x';",
        )
        .unwrap();
        assert_eq!(
            r.sql,
            "EXPLAIN ANALYZE DELETE o FROM o JOIN c ON c.id = o.cid WHERE c.name = 'x'"
        );
        assert_eq!(r.format, PlanFormat::MysqlTree);
        assert!(r.rollback_after);
        assert!(r.warnings.iter().any(|w| w.contains("non-transactional")));
    }

    #[test]
    fn builds_sqlite_and_refuses_sqlite_analyze() {
        let r = build_explain(DbEngine::Sqlite, ExplainMode::Estimate, "-- c\nSELECT 1;").unwrap();
        assert_eq!(r.sql, "EXPLAIN QUERY PLAN -- c\nSELECT 1");
        assert_eq!(r.format, PlanFormat::SqliteQueryPlan);
        assert!(!r.rollback_after);
        assert_eq!(
            build_explain(DbEngine::Sqlite, ExplainMode::Analyze, "SELECT 1"),
            Err(ExplainRefusal::AnalyzeUnsupported { engine: "SQLite" })
        );
    }

    #[test]
    fn with_cte_and_parenthesised_queries_are_allowed() {
        for sql in [
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "(SELECT 1) UNION (SELECT 2)",
            "VALUES (1), (2)",
            "WITH d AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM d)",
        ] {
            assert!(
                build_explain(DbEngine::Postgres, ExplainMode::Analyze, sql).is_ok(),
                "{sql}"
            );
        }
    }

    #[test]
    fn refuses_multiple_empty_and_nested_explain() {
        assert_eq!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Analyze,
                "DELETE FROM t; SELECT 1"
            ),
            Err(ExplainRefusal::MultipleStatements(2))
        );
        assert_eq!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Estimate,
                "  ;  -- nothing\n"
            ),
            Err(ExplainRefusal::Empty)
        );
        assert_eq!(
            build_explain(DbEngine::MySql, ExplainMode::Estimate, "EXPLAIN SELECT 1"),
            Err(ExplainRefusal::AlreadyExplain)
        );
        // A `;` inside a string is not a separator.
        assert!(build_explain(DbEngine::Postgres, ExplainMode::Analyze, "SELECT ';' AS s").is_ok());
    }

    #[test]
    fn refuses_ddl_and_implicit_commit_for_analyze() {
        let e = build_explain(
            DbEngine::MySql,
            ExplainMode::Analyze,
            "ALTER TABLE t ADD c INT",
        )
        .unwrap_err();
        assert!(
            matches!(&e, ExplainRefusal::UnsafeForAnalyze { reason } if reason.contains("implicit COMMIT")),
            "{e}"
        );
        for sql in [
            "CREATE TABLE x AS SELECT 1",
            "DROP TABLE t",
            "TRUNCATE t",
            "GRANT SELECT ON t TO u",
            "RENAME TABLE a TO b",
        ] {
            assert!(
                matches!(
                    build_explain(DbEngine::MySql, ExplainMode::Analyze, sql),
                    Err(ExplainRefusal::UnsafeForAnalyze { .. })
                ),
                "{sql}"
            );
            assert!(
                matches!(
                    build_explain(DbEngine::Postgres, ExplainMode::Analyze, sql),
                    Err(ExplainRefusal::UnsafeForAnalyze { .. })
                ),
                "{sql}"
            );
            assert!(
                matches!(
                    build_explain(DbEngine::Postgres, ExplainMode::Estimate, sql),
                    Err(ExplainRefusal::NotExplainable { .. })
                ),
                "{sql}"
            );
        }
        for sql in [
            "COMMIT",
            "BEGIN",
            "LOCK TABLES t WRITE",
            "SET autocommit = 1",
            "START TRANSACTION",
        ] {
            assert!(
                matches!(
                    build_explain(DbEngine::MySql, ExplainMode::Analyze, sql),
                    Err(ExplainRefusal::UnsafeForAnalyze { .. })
                ),
                "{sql}"
            );
        }
        assert!(matches!(
            build_explain(DbEngine::Postgres, ExplainMode::Analyze, "CALL p()"),
            Err(ExplainRefusal::UnsafeForAnalyze { .. })
        ));
    }

    #[test]
    fn refuses_select_into_and_outfile_for_analyze() {
        assert!(matches!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Analyze,
                "SELECT * INTO new_t FROM t"
            ),
            Err(ExplainRefusal::UnsafeForAnalyze { .. })
        ));
        assert!(matches!(
            build_explain(
                DbEngine::MySql,
                ExplainMode::Analyze,
                "SELECT * FROM t INTO OUTFILE '/tmp/x'"
            ),
            Err(ExplainRefusal::UnsafeForAnalyze { .. })
        ));
        // INSERT … SELECT INTO is the DML's own INTO; allowed on PG.
        assert!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Analyze,
                "INSERT INTO t SELECT * FROM s"
            )
            .is_ok()
        );
        // Estimate of SELECT INTO does not execute: allowed.
        assert!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Estimate,
                "SELECT * INTO n FROM t"
            )
            .is_ok()
        );
    }

    #[test]
    fn mysql_analyze_rejects_insert_and_engine_specific_verbs() {
        assert!(matches!(
            build_explain(
                DbEngine::MySql,
                ExplainMode::Analyze,
                "INSERT INTO t VALUES (1)"
            ),
            Err(ExplainRefusal::UnsafeForAnalyze { .. })
        ));
        assert!(
            build_explain(
                DbEngine::MySql,
                ExplainMode::Estimate,
                "INSERT INTO t VALUES (1)"
            )
            .is_ok()
        );
        assert!(matches!(
            build_explain(
                DbEngine::MySql,
                ExplainMode::Estimate,
                "MERGE INTO t USING s ON 1=1"
            ),
            Err(ExplainRefusal::NotExplainable { .. })
        ));
        assert!(matches!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Estimate,
                "REPLACE INTO t VALUES (1)"
            ),
            Err(ExplainRefusal::NotExplainable { .. })
        ));
    }

    #[test]
    fn refuses_unbound_parameters_and_warns_on_sequences() {
        assert_eq!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Estimate,
                "SELECT * FROM t WHERE id = :id"
            ),
            Err(ExplainRefusal::UnboundParameter(":id".into()))
        );
        assert!(matches!(
            build_explain(
                DbEngine::Postgres,
                ExplainMode::Estimate,
                "SELECT * FROM t WHERE id = $1"
            ),
            Err(ExplainRefusal::UnboundParameter(_))
        ));
        // `::` casts are not parameters.
        assert!(
            build_explain(DbEngine::Postgres, ExplainMode::Estimate, "SELECT '1'::int").is_ok()
        );
        let r = build_explain(
            DbEngine::Postgres,
            ExplainMode::Analyze,
            "INSERT INTO t (id) VALUES (nextval('s'))",
        )
        .unwrap();
        assert!(r.warnings.iter().any(|w| w.contains("nextval")));
    }

    #[test]
    fn classifies_statements() {
        let c = |s: &str| classify_statement(&db_sql::tokenize(s));
        assert_eq!(c("  select 1"), StatementClass::Query);
        assert_eq!(
            c("/* x */ update t set a=1"),
            StatementClass::Dml("UPDATE".into())
        );
        assert_eq!(
            c("create index i on t(a)"),
            StatementClass::Ddl("CREATE".into())
        );
        assert_eq!(
            c("commit"),
            StatementClass::TransactionControl("COMMIT".into())
        );
        assert_eq!(c("explain select 1"), StatementClass::Explain);
        assert_eq!(c("show tables"), StatementClass::Other("SHOW".into()));
    }

    // --- Postgres ---------------------------------------------------------

    const PG_ANALYZE: &str = r#"[
  {
    "Plan": {
      "Node Type": "Sort",
      "Startup Cost": 23.81, "Total Cost": 23.93, "Plan Rows": 50, "Plan Width": 11,
      "Actual Startup Time": 0.274, "Actual Total Time": 0.276, "Actual Rows": 4, "Actual Loops": 1,
      "Sort Key": ["(sum(o.amt)) DESC"], "Sort Method": "quicksort",
      "Shared Hit Blocks": 17, "Shared Read Blocks": 0,
      "Plans": [
        {
          "Node Type": "Aggregate", "Strategy": "Hashed", "Parent Relationship": "Outer",
          "Startup Cost": 21.90, "Total Cost": 22.40, "Plan Rows": 50, "Plan Width": 11,
          "Actual Startup Time": 0.215, "Actual Total Time": 0.217, "Actual Rows": 4, "Actual Loops": 1,
          "Group Key": ["c.name"],
          "Plans": [
            {
              "Node Type": "Hash Join", "Parent Relationship": "Outer", "Join Type": "Inner",
              "Startup Cost": 7.64, "Total Cost": 21.10, "Plan Rows": 160, "Plan Width": 7,
              "Actual Startup Time": 0.119, "Actual Total Time": 0.181, "Actual Rows": 160, "Actual Loops": 1,
              "Hash Cond": "(o.cid = c.id)",
              "Plans": [
                {
                  "Node Type": "Bitmap Heap Scan", "Parent Relationship": "Outer",
                  "Relation Name": "explain_probe_o", "Alias": "o",
                  "Startup Cost": 5.52, "Total Cost": 18.52, "Plan Rows": 160, "Plan Width": 8,
                  "Actual Startup Time": 0.063, "Actual Total Time": 0.095, "Actual Rows": 160, "Actual Loops": 1,
                  "Recheck Cond": "(cid < 5)",
                  "Plans": [
                    {
                      "Node Type": "Bitmap Index Scan", "Parent Relationship": "Outer",
                      "Index Name": "explain_probe_o_cid",
                      "Startup Cost": 0.00, "Total Cost": 5.48, "Plan Rows": 160, "Plan Width": 0,
                      "Actual Startup Time": 0.045, "Actual Total Time": 0.046, "Actual Rows": 160, "Actual Loops": 1,
                      "Index Cond": "(cid < 5)"
                    }
                  ]
                },
                {
                  "Node Type": "Hash", "Parent Relationship": "Inner",
                  "Startup Cost": 1.50, "Total Cost": 1.50, "Plan Rows": 50, "Plan Width": 7,
                  "Actual Startup Time": 0.030, "Actual Total Time": 0.030, "Actual Rows": 50, "Actual Loops": 1,
                  "Plans": [
                    {
                      "Node Type": "Seq Scan", "Parent Relationship": "Outer",
                      "Relation Name": "explain_probe_c", "Alias": "c",
                      "Startup Cost": 0.00, "Total Cost": 1.50, "Plan Rows": 50, "Plan Width": 7,
                      "Actual Startup Time": 0.009, "Actual Total Time": 0.013, "Actual Rows": 50, "Actual Loops": 1
                    }
                  ]
                }
              ]
            }
          ]
        }
      ]
    },
    "Planning Time": 3.064,
    "Triggers": [],
    "Execution Time": 0.495
  }
]"#;

    #[test]
    fn parses_pg_analyze_json() {
        let plan = parse_plan(PlanFormat::PgJson, &one_cell("QUERY PLAN", PG_ANALYZE)).unwrap();
        assert_eq!(
            ops(&plan),
            vec![
                (0, "Sort".to_string()),
                (1, "HashAggregate".to_string()),
                (2, "Hash Join".to_string()),
                (3, "Bitmap Heap Scan".to_string()),
                (4, "Bitmap Index Scan".to_string()),
                (3, "Hash".to_string()),
                (4, "Seq Scan".to_string()),
            ]
        );
        assert_eq!(plan.roots, vec![0]);
        assert_eq!(plan.planning_ms, Some(3.064));
        assert_eq!(plan.execution_ms, Some(0.495));
        assert!(plan.analyzed());
        let heap = &plan.nodes[3];
        assert_eq!(heap.relation.as_deref(), Some("explain_probe_o"));
        assert_eq!(heap.alias.as_deref(), Some("o"));
        assert_eq!(heap.detail.as_deref(), Some("Recheck Cond: (cid < 5)"));
        assert_eq!(plan.nodes[4].index.as_deref(), Some("explain_probe_o_cid"));
        assert_eq!(
            plan.nodes[0].detail.as_deref(),
            Some("Sort Key: (sum(o.amt)) DESC")
        );
        assert!(
            plan.nodes[0]
                .extra
                .iter()
                .any(|(k, v)| k == "Shared Hit Blocks" && v == "17")
        );
        // Zero-valued buffer counters are dropped.
        assert!(
            !plan.nodes[0]
                .extra
                .iter()
                .any(|(k, _)| k == "Shared Read Blocks")
        );
        assert_eq!(plan.nodes[2].children, vec![3, 5]);
        assert_eq!(plan.nodes[6].label(), "Seq Scan on explain_probe_c c");

        let m = plan.metrics();
        assert_eq!(m.basis, WeightBasis::Time);
        assert!((m.total_ms.unwrap() - 0.276).abs() < 1e-9);
        // Sort exclusive = 0.276 - 0.217
        assert!((m.nodes[0].exclusive_ms.unwrap() - 0.059).abs() < 1e-9);
        // Hash join exclusive = 0.181 - (0.095 + 0.030) = 0.056
        assert!((m.nodes[2].exclusive_ms.unwrap() - 0.056).abs() < 1e-9);
        // Hottest: Sort 0.059 (agg 0.036, join 0.056, heap 0.049, idx 0.046, hash 0.017, seq 0.013)
        assert_eq!(m.hottest, Some(0));
        let w: f64 = m.nodes.iter().map(|x| x.weight).sum();
        assert!((w - 1.0).abs() < 1e-9);
        // Sort: 4 actual vs 50 estimated → overestimate ×12.5, flagged.
        assert!((m.nodes[0].row_ratio.unwrap() - 4.0 / 50.0).abs() < 1e-9);
        assert!(m.nodes[0].is_misestimated());
        assert!(!m.nodes[2].is_misestimated());
        assert!(m.worst_misestimate.is_some());
    }

    #[test]
    fn parses_pg_estimate_json_with_cost_weights() {
        let text = r#"[{"Plan": {"Node Type": "ModifyTable", "Operation": "Update",
          "Relation Name": "explain_probe_o", "Alias": "explain_probe_o",
          "Startup Cost": 4.59, "Total Cost": 16.09, "Plan Rows": 0,
          "Plans": [{"Node Type": "Bitmap Heap Scan", "Parent Relationship": "Outer",
            "Relation Name": "explain_probe_o", "Alias": "explain_probe_o",
            "Startup Cost": 4.59, "Total Cost": 16.09, "Plan Rows": 40, "Recheck Cond": "(cid = 3)",
            "Plans": [{"Node Type": "Bitmap Index Scan", "Parent Relationship": "Outer",
              "Index Name": "explain_probe_o_cid", "Startup Cost": 0.00, "Total Cost": 4.58,
              "Plan Rows": 40, "Index Cond": "(cid = 3)"}]}]}}]"#;
        let plan = parse_pg_json(text).unwrap();
        assert_eq!(plan.nodes[0].operation, "Update");
        assert_eq!(
            plan.nodes[0].alias, None,
            "alias equal to relation is hidden"
        );
        assert!(!plan.analyzed());
        let m = plan.metrics();
        assert_eq!(m.basis, WeightBasis::Cost);
        assert_eq!(m.total_cost, Some(16.09));
        assert_eq!(m.hottest, Some(1)); // heap: 16.09 - 4.58
        assert_eq!(m.nodes[0].exclusive_cost, Some(0.0));
        assert_eq!(m.nodes[1].row_ratio, None);
    }

    #[test]
    fn pg_never_executed_and_loops() {
        let text = r#"[{"Plan": {"Node Type": "Nested Loop", "Join Type": "Inner",
          "Total Cost": 10, "Plan Rows": 1, "Actual Total Time": 5.0, "Actual Rows": 100, "Actual Loops": 1,
          "Plans": [
            {"Node Type": "Seq Scan", "Relation Name": "a", "Total Cost": 1, "Plan Rows": 10,
             "Actual Total Time": 1.0, "Actual Rows": 10, "Actual Loops": 1},
            {"Node Type": "Index Scan", "Relation Name": "b", "Index Name": "b_pk", "Total Cost": 0.3,
             "Plan Rows": 1, "Actual Total Time": 0.3, "Actual Rows": 10, "Actual Loops": 10},
            {"Node Type": "Seq Scan", "Relation Name": "z", "Total Cost": 1, "Plan Rows": 5,
             "Actual Total Time": 0.0, "Actual Rows": 0, "Actual Loops": 0}
          ]}, "Triggers": [{"Trigger Name": "trg", "Relation": "a", "Time": 0.5, "Calls": 3}]}]"#;
        let plan = parse_pg_json(text).unwrap();
        assert!(plan.nodes[3].never_executed);
        assert_eq!(plan.nodes[3].row_ratio(), None);
        assert_eq!(
            plan.notes,
            vec!["Trigger trg: 0.500 ms, 3 calls".to_string()]
        );
        let m = plan.metrics();
        // Inner index scan: 0.3 ms × 10 loops = 3 ms inclusive.
        assert!((m.nodes[2].inclusive_ms.unwrap() - 3.0).abs() < 1e-9);
        // Nested loop exclusive = 5 - (1 + 3 + 0) = 1
        assert!((m.nodes[0].exclusive_ms.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(m.hottest, Some(2));
        // Index scan: 10 actual per loop vs 1 estimated → ×10 underestimate.
        assert!(m.nodes[2].is_misestimated());
        assert_eq!(m.nodes[2].row_ratio, Some(10.0));
        // Nested loop: 100 vs 1 → worst.
        assert_eq!(m.worst_misestimate, Some(0));
    }

    #[test]
    fn pg_json_errors() {
        assert!(matches!(
            parse_pg_json("not json"),
            Err(PlanParseError::Json(_))
        ));
        assert!(matches!(
            parse_pg_json("[{}]"),
            Err(PlanParseError::Shape(_))
        ));
        assert_eq!(
            parse_plan(PlanFormat::PgJson, &TextResult::default()),
            Err(PlanParseError::NoRows)
        );
    }

    // --- MySQL JSON -------------------------------------------------------

    const MYSQL_JSON_JOIN: &str = r#"{
  "query_block": {
    "select_id": 1,
    "cost_info": { "query_cost": "1.33" },
    "ordering_operation": {
      "using_filesort": true,
      "grouping_operation": {
        "using_temporary_table": true,
        "using_filesort": false,
        "nested_loop": [
          { "table": {
              "table_name": "o", "access_type": "ALL",
              "possible_keys": ["explain_probe_o_cid"],
              "rows_examined_per_scan": 5, "rows_produced_per_join": 1, "filtered": "33.33",
              "cost_info": { "read_cost": "0.58", "eval_cost": "0.17", "prefix_cost": "0.75", "data_read_per_join": "26" },
              "used_columns": ["id", "cid", "amt"],
              "attached_condition": "((`invoke_it`.`o`.`amt` > 6) and (`invoke_it`.`o`.`cid` is not null))"
          } },
          { "table": {
              "table_name": "c", "access_type": "eq_ref", "possible_keys": ["PRIMARY"],
              "key": "PRIMARY", "used_key_parts": ["id"], "key_length": "4", "ref": ["invoke_it.o.cid"],
              "rows_examined_per_scan": 1, "rows_produced_per_join": 1, "filtered": "100.00",
              "cost_info": { "read_cost": "0.42", "eval_cost": "0.17", "prefix_cost": "1.33", "data_read_per_join": "146" },
              "used_columns": ["id", "name"]
          } }
        ]
      }
    }
  }
}"#;

    #[test]
    fn parses_mysql_json_join() {
        let plan =
            parse_plan(PlanFormat::MysqlJson, &one_cell("EXPLAIN", MYSQL_JSON_JOIN)).unwrap();
        assert_eq!(
            ops(&plan),
            vec![
                (0, "Query Block #1".to_string()),
                (1, "Sort".to_string()),
                (2, "Group".to_string()),
                (3, "Nested Loop".to_string()),
                (4, "Full Table Scan".to_string()),
                (4, "Unique Key Lookup".to_string()),
            ]
        );
        let o = &plan.nodes[4];
        assert_eq!(o.relation.as_deref(), Some("o"));
        assert_eq!(o.est_rows, Some(5.0));
        assert!((o.total_cost.unwrap() - 0.75).abs() < 1e-9);
        assert!(o.detail.as_deref().unwrap().contains("amt` > 6"));
        assert!(o.extra.iter().any(|(k, v)| k == "filtered" && v == "33.33"));
        let c = &plan.nodes[5];
        assert_eq!(c.index.as_deref(), Some("PRIMARY"));
        assert!(
            c.extra
                .iter()
                .any(|(k, v)| k == "ref" && v == "invoke_it.o.cid")
        );
        assert_eq!(plan.nodes[1].detail.as_deref(), Some("using filesort"));
        assert_eq!(
            plan.nodes[2].detail.as_deref(),
            Some("using temporary table")
        );
        assert_eq!(plan.nodes[0].total_cost, Some(1.33));

        let m = plan.metrics();
        assert_eq!(m.basis, WeightBasis::Cost);
        assert_eq!(m.hottest, Some(4));
        assert_eq!(m.total_cost, Some(1.33));
    }

    #[test]
    fn parses_mysql_json_update_and_union_with_subqueries() {
        let upd = r#"{"query_block": {"select_id": 1, "table": {"update": true,
            "table_name": "explain_probe_o", "access_type": "range",
            "possible_keys": ["explain_probe_o_cid"], "key": "explain_probe_o_cid",
            "rows_examined_per_scan": 2, "filtered": "100.00",
            "attached_condition": "(`invoke_it`.`explain_probe_o`.`cid` = 1)"}}}"#;
        let plan = parse_mysql_json(upd).unwrap();
        assert_eq!(plan.nodes[1].operation, "Update: Index Range Scan");
        assert_eq!(plan.nodes[1].index.as_deref(), Some("explain_probe_o_cid"));
        assert_eq!(plan.nodes[1].total_cost, None);

        let union = r#"{"query_block": {"union_result": {"using_temporary_table": true,
          "select_id": 4, "table_name": "<union1,3>", "access_type": "ALL",
          "query_specifications": [
            {"dependent": false, "cacheable": true, "query_block": {"select_id": 1,
              "cost_info": {"query_cost": "0.35"},
              "table": {"table_name": "explain_probe_o", "access_type": "ref", "key": "explain_probe_o_cid",
                "rows_examined_per_scan": 1, "cost_info": {"read_cost": "0.25", "eval_cost": "0.10"}},
              "optimized_away_subqueries": [{"dependent": false, "cacheable": true,
                "query_block": {"select_id": 2, "cost_info": {"query_cost": "0.55"},
                  "table": {"table_name": "explain_probe_c", "access_type": "ALL", "rows_examined_per_scan": 3,
                    "attached_condition": "(`name` = 'b')"}}}]}},
            {"dependent": false, "cacheable": true, "query_block": {"select_id": 3,
              "cost_info": {"query_cost": "1.00"},
              "table": {"table_name": "explain_probe_o", "access_type": "const", "key": "PRIMARY",
                "rows_examined_per_scan": 1}}}
          ]}}}"#;
        let plan = parse_mysql_json(union).unwrap();
        assert_eq!(
            ops(&plan),
            vec![
                (0, "Query Block".to_string()),
                (1, "Union (temporary)".to_string()),
                (2, "Query Block #1".to_string()),
                (3, "Index Lookup".to_string()),
                (3, "Optimized-away subquery".to_string()),
                (4, "Query Block #2".to_string()),
                (5, "Full Table Scan".to_string()),
                (2, "Query Block #3".to_string()),
                (3, "Constant Row".to_string()),
            ]
        );
        assert_eq!(plan.nodes[1].relation.as_deref(), Some("<union1,3>"));
    }

    #[test]
    fn parses_mysql_json_v2_and_materialized() {
        let v2 = r#"{"query": "/* select#1 */ select 1", "inputs": [
            {"operation": "Table scan on t", "table_name": "t", "access_type": "table",
             "estimated_rows": 100, "estimated_total_cost": 10.5}],
          "operation": "Filter: (t.a > 1)", "condition": "(t.a > 1)", "access_type": "filter",
          "estimated_rows": 33, "estimated_total_cost": 10.5}"#;
        let plan = parse_mysql_json(v2).unwrap();
        assert_eq!(plan.nodes.len(), 2);
        assert_eq!(plan.nodes[1].relation.as_deref(), Some("t"));
        assert_eq!(plan.nodes[1].est_rows, Some(100.0));

        let mat = r#"{"query_block": {"select_id": 1, "table": {"table_name": "d", "access_type": "ALL",
          "rows_examined_per_scan": 2, "materialized_from_subquery": {"using_temporary_table": true,
          "dependent": false, "query_block": {"select_id": 2, "table": {"table_name": "t",
          "access_type": "index", "key": "PRIMARY"}}}}}}"#;
        let plan = parse_mysql_json(mat).unwrap();
        assert_eq!(
            ops(&plan),
            vec![
                (0, "Query Block #1".to_string()),
                (1, "Full Table Scan".to_string()),
                (2, "Materialize".to_string()),
                (3, "Query Block #2".to_string()),
                (4, "Full Index Scan".to_string()),
            ]
        );
        assert!(matches!(
            parse_mysql_json("{}"),
            Err(PlanParseError::Shape(_))
        ));
    }

    // --- MySQL tree -------------------------------------------------------

    const MYSQL_TREE: &str = "-> Sort: `SUM(o.amt)` DESC  (actual time=5.89..5.89 rows=3 loops=1)
    -> Table scan on <temporary>  (actual time=3.99..3.99 rows=3 loops=1)
        -> Aggregate using temporary table  (actual time=3.99..3.99 rows=3 loops=1)
            -> Nested loop inner join  (cost=1.33 rows=1.67) (actual time=3.36..3.37 rows=4 loops=1)
                -> Filter: ((o.amt > 6) and (o.cid is not null))  (cost=0.75 rows=1.67) (actual time=1.51..1.52 rows=4 loops=1)
                    -> Table scan on o  (cost=0.75 rows=5) (actual time=1.5..1.51 rows=5 loops=1)
                -> Single-row index lookup on c using PRIMARY (id=o.cid)  (cost=0.31 rows=1) (actual time=0.00243..0.00248 rows=1 loops=4)
";

    #[test]
    fn parses_mysql_explain_analyze_tree() {
        let plan = parse_plan(PlanFormat::MysqlTree, &one_cell("EXPLAIN", MYSQL_TREE)).unwrap();
        assert_eq!(
            ops(&plan),
            vec![
                (0, "Sort".to_string()),
                (1, "Table scan".to_string()),
                (2, "Aggregate using temporary table".to_string()),
                (3, "Nested loop inner join".to_string()),
                (4, "Filter".to_string()),
                (5, "Table scan".to_string()),
                (4, "Single-row index lookup".to_string()),
            ]
        );
        assert_eq!(plan.nodes[0].detail.as_deref(), Some("`SUM(o.amt)` DESC"));
        assert_eq!(plan.nodes[1].relation.as_deref(), Some("<temporary>"));
        let nl = &plan.nodes[3];
        assert_eq!(nl.total_cost, Some(1.33));
        assert_eq!(nl.est_rows, Some(1.67));
        assert_eq!(nl.actual_rows, Some(4.0));
        assert_eq!(nl.actual_startup_ms, Some(3.36));
        assert_eq!(nl.actual_total_ms, Some(3.37));
        assert_eq!(
            plan.nodes[4].detail.as_deref(),
            Some("((o.amt > 6) and (o.cid is not null))")
        );
        let look = &plan.nodes[6];
        assert_eq!(look.relation.as_deref(), Some("c"));
        assert_eq!(look.index.as_deref(), Some("PRIMARY"));
        assert_eq!(look.detail.as_deref(), Some("(id=o.cid)"));
        assert_eq!(look.loops, Some(4.0));
        assert_eq!(plan.nodes[3].children, vec![4, 6]);

        let m = plan.metrics();
        assert_eq!(m.basis, WeightBasis::Time);
        assert!((m.total_ms.unwrap() - 5.89).abs() < 1e-9);
        // Sort exclusive: 5.89 - 3.99 = 1.90; nested loop: 3.37 - (1.52 + 0.00992) ≈ 1.84;
        // table scan on o: 1.51 → sort is hottest.
        assert_eq!(m.hottest, Some(0));
        assert!((m.nodes[6].inclusive_ms.unwrap() - 0.00992).abs() < 1e-9);
        // Filter: 4 actual vs 1.67 estimated → ×2.4 under, not flagged.
        assert!(!m.nodes[4].is_misestimated());
    }

    #[test]
    fn parses_mysql_tree_dml_never_executed_and_not_executable() {
        let del = "-> Delete from explain_probe_o (buffered)  (cost=1 rows=1) (actual time=0.669..0.669 rows=0 loops=1)
    -> Nested loop inner join  (cost=0.9 rows=1) (actual time=0.0196..0.0243 rows=1 loops=1)
        -> Filter: (explain_probe_c.`name` = 'a')  (cost=0.55 rows=1) (actual time=0.0105..0.0149 rows=1 loops=1)
            -> Table scan on explain_probe_c  (cost=0.55 rows=3) (actual time=0.00919..0.0126 rows=3 loops=1)
        -> Single-row index lookup on explain_probe_o using PRIMARY (id=explain_probe_c.id)  (cost=0.35 rows=1) (never executed)
";
        let plan = parse_mysql_tree(del).unwrap();
        assert_eq!(plan.nodes[0].operation, "Delete");
        assert_eq!(plan.nodes[0].relation.as_deref(), Some("explain_probe_o"));
        assert_eq!(plan.nodes[0].detail.as_deref(), Some("(buffered)"));
        assert_eq!(plan.nodes[0].total_cost, Some(1.0));
        assert_eq!(plan.nodes[3].relation.as_deref(), Some("explain_probe_c"));
        assert_eq!(plan.nodes[3].depth, 3);
        let last = &plan.nodes[4];
        assert!(last.never_executed);
        assert_eq!(last.depth, 2);
        assert_eq!(last.parent, Some(1));
        assert_eq!(last.est_rows, Some(1.0));
        assert_eq!(plan.metrics().nodes[4].inclusive_ms, Some(0.0));

        let ne = parse_mysql_tree("-> <not executable by iterator executor>\n").unwrap();
        assert!(ne.nodes.is_empty());
        assert_eq!(ne.notes.len(), 1);
        assert!(ne.notes[0].contains("nothing was executed"));

        // FORMAT=TREE estimate: cost only, startup..total range.
        let est = parse_mysql_tree(
            "-> Index range scan on t using idx over (5 < a)  (cost=0.1..2.5 rows=10)",
        )
        .unwrap();
        assert_eq!(est.nodes[0].operation, "Index range scan");
        assert_eq!(est.nodes[0].index.as_deref(), Some("idx"));
        assert_eq!(est.nodes[0].detail.as_deref(), Some("over (5 < a)"));
        assert_eq!(est.nodes[0].startup_cost, Some(0.1));
        assert_eq!(est.nodes[0].total_cost, Some(2.5));
        assert!(!est.analyzed());

        assert!(matches!(
            parse_mysql_tree("garbage"),
            Err(PlanParseError::Shape(_))
        ));
    }

    // --- SQLite -----------------------------------------------------------

    fn sqlite_rows(rows: &[(i64, i64, &str)]) -> TextResult {
        TextResult {
            columns: vec![
                "id".into(),
                "parent".into(),
                "notused".into(),
                "detail".into(),
            ],
            rows: rows
                .iter()
                .map(|(i, p, d)| {
                    vec![
                        Some(i.to_string()),
                        Some(p.to_string()),
                        Some("0".into()),
                        Some((*d).into()),
                    ]
                })
                .collect(),
        }
    }

    #[test]
    fn parses_sqlite_query_plan() {
        let r = sqlite_rows(&[
            (3, 0, "SCAN o"),
            (5, 0, "SEARCH c USING INTEGER PRIMARY KEY (rowid=?)"),
            (8, 0, "CORRELATED SCALAR SUBQUERY 1"),
            (12, 8, "SEARCH x USING COVERING INDEX explain_x_cid (cid=?)"),
            (20, 0, "USE TEMP B-TREE FOR ORDER BY"),
            (
                25,
                0,
                "SEARCH TABLE legacy AS l USING INDEX legacy_idx (a>?)",
            ),
        ]);
        let plan = parse_plan(PlanFormat::SqliteQueryPlan, &r).unwrap();
        assert_eq!(plan.roots, vec![0, 1, 2, 4, 5]);
        assert_eq!(plan.nodes[0].operation, "SCAN");
        assert_eq!(plan.nodes[0].relation.as_deref(), Some("o"));
        assert_eq!(plan.nodes[1].index.as_deref(), Some("INTEGER PRIMARY KEY"));
        assert_eq!(plan.nodes[1].detail.as_deref(), Some("(rowid=?)"));
        assert_eq!(plan.nodes[3].parent, Some(2));
        assert_eq!(plan.nodes[3].index.as_deref(), Some("explain_x_cid"));
        assert!(plan.nodes[3].extra.iter().any(|(k, _)| k == "covering"));
        assert_eq!(plan.nodes[4].operation, "USE TEMP B-TREE FOR ORDER BY");
        assert_eq!(plan.nodes[5].relation.as_deref(), Some("legacy"));
        assert_eq!(plan.nodes[5].alias.as_deref(), Some("l"));
        assert_eq!(plan.nodes[5].index.as_deref(), Some("legacy_idx"));
        let m = plan.metrics();
        assert_eq!(m.basis, WeightBasis::None);
        assert_eq!(m.hottest, None);

        let raw = raw_plan_text(PlanFormat::SqliteQueryPlan, &r);
        assert!(raw.contains("SCAN o"));
        assert!(matches!(
            parse_sqlite_plan(&one_cell("x", "y")),
            Err(PlanParseError::Shape(_))
        ));
    }

    #[test]
    fn visible_respects_collapsed() {
        let plan = parse_pg_json(PG_ANALYZE).unwrap();
        assert_eq!(plan.visible(|_| false), vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(plan.visible(|id| id == 2), vec![0, 1, 2]);
        assert_eq!(plan.visible(|id| id == 3), vec![0, 1, 2, 3, 5, 6]);
    }
}
