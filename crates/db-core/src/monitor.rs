//! Session & lock monitor model, per-engine SQL and row parsers (Phase 7, child 2).
//!
//! Everything here is pure: the app sends the SQL from [`MonitorQueryKind::sql`]
//! through `MetadataSession::query_text` (one statement per request), feeds each
//! [`TextResult`] (or the error text) into a [`SnapshotBuilder`] and renders the
//! resulting [`MonitorSnapshot`].
//!
//! * Postgres: `pg_stat_activity` + `pg_blocking_pids(pid)` (required) and
//!   `pg_locks` details for waiting sessions (optional).
//! * MySQL 8: `information_schema.PROCESSLIST` (required),
//!   `information_schema.INNODB_TRX` (optional, needs `PROCESS`) and
//!   `performance_schema.data_lock_waits`/`data_locks`/`threads` (optional,
//!   needs `SELECT` on `performance_schema`). Optional stages that fail
//!   degrade into a [`MonitorSnapshot::warnings`] entry instead of an error.
//! * SQLite: no server sessions → [`MonitorUnsupported`].
//!
//! Cancel/terminate SQL is built only from a validated numeric [`SessionId`]
//! (no text is ever interpolated) and the monitor's own connection is refused.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::driver::{DbEngine, TextQueryOptions, TextResult};

/// Max rows any monitor statement returns.
pub const MONITOR_MAX_ROWS: usize = 5_000;

/// Options for every monitor tool query (never wrapped in a rolled-back tx).
pub fn monitor_query_options() -> TextQueryOptions {
    TextQueryOptions {
        max_rows: MONITOR_MAX_ROWS,
        rollback_after: false,
    }
}

// =============================================================================
// Identifiers & model
// =============================================================================

/// Server session identifier: Postgres backend pid / MySQL connection id.
/// Always a strictly positive integer; constructing one is the only way to
/// get an id into action SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

impl SessionId {
    /// `None` for 0.
    pub fn new(raw: u64) -> Option<Self> {
        (raw > 0).then_some(Self(raw))
    }

    /// Strict parse: optional surrounding whitespace, ASCII digits only,
    /// non-zero, fits in `u64`. Signs, decimals, exponents and anything else
    /// are rejected.
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.is_empty() || t.len() > 20 || !t.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        t.parse::<u64>().ok().and_then(Self::new)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Normalised session state across engines.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionState {
    Active,
    Idle,
    IdleInTransaction,
    IdleInTransactionAborted,
    FastPathCall,
    Disabled,
    /// Server-internal thread (MySQL daemon / replication / event scheduler).
    Background,
    /// State hidden (insufficient privilege) or unknown to us; raw text kept.
    Unknown(String),
}

impl SessionState {
    pub fn label(&self) -> &str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::IdleInTransaction => "idle in tx",
            Self::IdleInTransactionAborted => "idle in tx (aborted)",
            Self::FastPathCall => "fastpath",
            Self::Disabled => "disabled",
            Self::Background => "background",
            Self::Unknown(raw) if raw.is_empty() => "unknown",
            Self::Unknown(raw) => raw,
        }
    }

    /// Plain idle (no open transaction). Idle-in-transaction is NOT idle:
    /// it may hold locks.
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub fn in_transaction(&self) -> bool {
        matches!(
            self,
            Self::IdleInTransaction | Self::IdleInTransactionAborted
        )
    }

    fn from_pg(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("active") => Self::Active,
            Some("idle") => Self::Idle,
            Some("idle in transaction") => Self::IdleInTransaction,
            Some("idle in transaction (aborted)") => Self::IdleInTransactionAborted,
            Some("fastpath function call") => Self::FastPathCall,
            Some("disabled") => Self::Disabled,
            Some(other) => Self::Unknown(other.to_string()),
            None => Self::Unknown(String::new()),
        }
    }
}

/// One lock held or requested by a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockDetail {
    /// `relation`, `transactionid`, `tuple`, `advisory`, `RECORD`, `TABLE`…
    pub lock_type: String,
    /// `ShareLock`, `RowExclusiveLock`, `X,REC_NOT_GAP`…
    pub mode: String,
    pub granted: bool,
    /// Qualified object (`public.accounts`, `shop.orders (PRIMARY)`).
    pub object: Option<String>,
    /// Extra detail (`transaction 1234`, `page 0 tuple 3`, MySQL lock data).
    pub detail: Option<String>,
}

impl LockDetail {
    /// One-line human description, e.g.
    /// `waiting ShareLock on transactionid (transaction 812)`.
    pub fn describe(&self) -> String {
        let mut s = String::new();
        s.push_str(if self.granted { "holds " } else { "waiting " });
        s.push_str(&self.mode);
        s.push_str(" on ");
        match &self.object {
            Some(obj) => {
                s.push_str(obj);
                s.push_str(" [");
                s.push_str(&self.lock_type);
                s.push(']');
            }
            None => s.push_str(&self.lock_type),
        }
        if let Some(d) = &self.detail {
            s.push_str(" (");
            s.push_str(d);
            s.push(')');
        }
        s
    }
}

/// One server session as shown by the monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub user: Option<String>,
    pub database: Option<String>,
    pub client_addr: Option<String>,
    pub application: Option<String>,
    pub state: SessionState,
    /// Current (active) or last (idle) statement; `None` when hidden/empty.
    pub query: Option<String>,
    /// Time since the current/last statement started.
    pub query_ms: Option<u64>,
    /// Time since the open transaction started.
    pub xact_ms: Option<u64>,
    /// Time since the last state change.
    pub state_ms: Option<u64>,
    /// Connection age.
    pub backend_ms: Option<u64>,
    /// Wait description (`Lock: transactionid`, MySQL thread state…).
    pub wait: Option<String>,
    /// Sessions this one is directly waiting on (sorted, deduplicated).
    pub blocked_by: Vec<SessionId>,
    /// The monitor's own metadata connection.
    pub is_self: bool,
    /// Lock details (only for sessions involved in waits).
    pub locks: Vec<LockDetail>,
}

impl SessionInfo {
    pub fn new(id: SessionId, state: SessionState) -> Self {
        Self {
            id,
            user: None,
            database: None,
            client_addr: None,
            application: None,
            state,
            query: None,
            query_ms: None,
            xact_ms: None,
            state_ms: None,
            backend_ms: None,
            wait: None,
            blocked_by: Vec::new(),
            is_self: false,
            locks: Vec::new(),
        }
    }

    pub fn is_blocked(&self) -> bool {
        !self.blocked_by.is_empty()
    }

    /// The duration that matters for the state: running statement for
    /// active sessions, open transaction for idle-in-transaction, time
    /// since last activity for idle ones.
    pub fn display_duration_ms(&self) -> Option<u64> {
        match self.state {
            SessionState::Active | SessionState::FastPathCall => self.query_ms.or(self.state_ms),
            SessionState::IdleInTransaction | SessionState::IdleInTransactionAborted => {
                self.xact_ms.or(self.state_ms)
            }
            _ => self.state_ms.or(self.query_ms),
        }
    }
}

// =============================================================================
// Engine support & refresh plan
// =============================================================================

/// Typed "this engine has no session monitor" result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorUnsupported {
    pub engine: DbEngine,
    pub reason: String,
}

impl fmt::Display for MonitorUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

/// `Ok(())` when the engine has server sessions to monitor.
pub fn monitor_support(engine: DbEngine) -> Result<(), MonitorUnsupported> {
    match engine {
        DbEngine::Postgres | DbEngine::MySql => Ok(()),
        DbEngine::Sqlite => Err(MonitorUnsupported {
            engine,
            reason: "SQLite is an embedded, file-based engine: there is no server, so there \
                     are no other sessions to list, and locks are whole-database file locks \
                     that cannot be inspected, cancelled or terminated from another connection."
                .to_string(),
        }),
    }
}

/// One statement of a refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MonitorQueryKind {
    PgSessions,
    PgLocks,
    MySqlSessions,
    MySqlTransactions,
    MySqlLockWaits,
}

const PG_SESSIONS_SQL: &str = "\
SELECT a.pid::text AS pid,
       a.usename::text AS usename,
       a.datname::text AS datname,
       CASE WHEN a.client_addr IS NOT NULL
            THEN pg_catalog.host(a.client_addr) || ':' || a.client_port::text
            WHEN a.client_port = -1 THEN 'local socket' END AS client_addr,
       a.application_name AS application_name,
       a.state AS state,
       a.query AS query,
       a.wait_event_type AS wait_event_type,
       a.wait_event AS wait_event,
       (EXTRACT(EPOCH FROM (pg_catalog.clock_timestamp() - a.query_start)) * 1000)::bigint AS query_ms,
       (EXTRACT(EPOCH FROM (pg_catalog.clock_timestamp() - a.xact_start)) * 1000)::bigint AS xact_ms,
       (EXTRACT(EPOCH FROM (pg_catalog.clock_timestamp() - a.state_change)) * 1000)::bigint AS state_ms,
       (EXTRACT(EPOCH FROM (pg_catalog.clock_timestamp() - a.backend_start)) * 1000)::bigint AS backend_ms,
       pg_catalog.array_to_string(pg_catalog.pg_blocking_pids(a.pid), ',') AS blocked_by,
       (a.pid = pg_catalog.pg_backend_pid()) AS is_self
FROM pg_catalog.pg_stat_activity a
WHERE a.backend_type = 'client backend'
ORDER BY a.pid";

const PG_LOCKS_SQL: &str = "\
SELECT l.pid::text AS pid,
       l.locktype AS locktype,
       l.mode AS mode,
       l.granted AS granted,
       n.nspname::text AS schema_name,
       c.relname::text AS relation,
       l.transactionid::text AS xid,
       l.page::text AS page,
       l.tuple::text AS tuple,
       l.classid::text AS classid,
       l.objid::text AS objid
FROM pg_catalog.pg_locks l
LEFT JOIN pg_catalog.pg_class c ON c.oid = l.relation
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE l.pid IN (SELECT w.pid FROM pg_catalog.pg_locks w WHERE NOT w.granted)
  AND (NOT l.granted OR l.locktype IN ('relation', 'tuple'))
  AND (c.relname IS NULL OR n.nspname <> 'pg_catalog')
ORDER BY l.pid, l.granted, l.locktype";

const MYSQL_SESSIONS_SQL: &str = "\
SELECT p.ID AS id,
       p.USER AS user,
       p.HOST AS host,
       p.DB AS db,
       p.COMMAND AS command,
       p.TIME AS time_s,
       p.STATE AS state,
       p.INFO AS info,
       IF(p.ID = CONNECTION_ID(), 1, 0) AS is_self
FROM information_schema.PROCESSLIST p
ORDER BY p.ID";

const MYSQL_TRX_SQL: &str = "\
SELECT t.trx_mysql_thread_id AS id,
       t.trx_state AS trx_state,
       TIMESTAMPDIFF(MICROSECOND, t.trx_started, NOW(6)) DIV 1000 AS trx_ms,
       TIMESTAMPDIFF(MICROSECOND, t.trx_wait_started, NOW(6)) DIV 1000 AS wait_ms,
       t.trx_rows_locked AS rows_locked,
       t.trx_tables_locked AS tables_locked
FROM information_schema.INNODB_TRX t";

const MYSQL_LOCK_WAITS_SQL: &str = "\
SELECT rt.PROCESSLIST_ID AS waiting_id,
       bt.PROCESSLIST_ID AS blocking_id,
       rl.OBJECT_SCHEMA AS object_schema,
       rl.OBJECT_NAME AS object_name,
       rl.INDEX_NAME AS index_name,
       rl.LOCK_TYPE AS lock_type,
       rl.LOCK_MODE AS waiting_mode,
       bl.LOCK_MODE AS blocking_mode,
       rl.LOCK_DATA AS lock_data
FROM performance_schema.data_lock_waits w
JOIN performance_schema.threads rt ON rt.THREAD_ID = w.REQUESTING_THREAD_ID
JOIN performance_schema.threads bt ON bt.THREAD_ID = w.BLOCKING_THREAD_ID
LEFT JOIN performance_schema.data_locks rl
       ON rl.ENGINE = w.ENGINE AND rl.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID
LEFT JOIN performance_schema.data_locks bl
       ON bl.ENGINE = w.ENGINE AND bl.ENGINE_LOCK_ID = w.BLOCKING_ENGINE_LOCK_ID";

const PG_PLAN: &[MonitorQueryKind] = &[MonitorQueryKind::PgSessions, MonitorQueryKind::PgLocks];
const MYSQL_PLAN: &[MonitorQueryKind] = &[
    MonitorQueryKind::MySqlSessions,
    MonitorQueryKind::MySqlTransactions,
    MonitorQueryKind::MySqlLockWaits,
];

impl MonitorQueryKind {
    pub fn sql(self) -> &'static str {
        match self {
            Self::PgSessions => PG_SESSIONS_SQL,
            Self::PgLocks => PG_LOCKS_SQL,
            Self::MySqlSessions => MYSQL_SESSIONS_SQL,
            Self::MySqlTransactions => MYSQL_TRX_SQL,
            Self::MySqlLockWaits => MYSQL_LOCK_WAITS_SQL,
        }
    }

    /// A failing required stage fails the refresh; optional ones degrade
    /// into a warning.
    pub fn required(self) -> bool {
        matches!(self, Self::PgSessions | Self::MySqlSessions)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PgSessions => "sessions (pg_stat_activity)",
            Self::PgLocks => "lock details (pg_locks)",
            Self::MySqlSessions => "sessions (PROCESSLIST)",
            Self::MySqlTransactions => "transactions (INNODB_TRX)",
            Self::MySqlLockWaits => "lock waits (performance_schema)",
        }
    }

    /// Message for a failed stage (privilege-aware).
    fn failure_message(self, error: &str) -> String {
        let privilege = is_privilege_error(error);
        let what = match self {
            Self::PgSessions => {
                if privilege {
                    "Cannot read pg_stat_activity (insufficient privilege)."
                } else {
                    "Could not list sessions."
                }
            }
            Self::PgLocks => {
                "Lock details unavailable (pg_locks); blocking is still detected via pg_blocking_pids."
            }
            Self::MySqlSessions => {
                if privilege {
                    "Cannot read the process list: grant the PROCESS privilege to see sessions."
                } else {
                    "Could not list sessions."
                }
            }
            Self::MySqlTransactions => {
                "Transaction details unavailable: the monitor needs the PROCESS privilege \
                 (without it only your own sessions are listed)."
            }
            Self::MySqlLockWaits => {
                "Blocking detection unavailable: the monitor needs SELECT on performance_schema \
                 (data_lock_waits, data_locks, threads) and performance_schema=ON."
            }
        };
        format!("{what} Server said: {}", error.trim())
    }
}

/// The ordered statements of one refresh for `engine`.
pub fn refresh_plan(engine: DbEngine) -> Result<&'static [MonitorQueryKind], MonitorUnsupported> {
    monitor_support(engine)?;
    Ok(match engine {
        DbEngine::Postgres => PG_PLAN,
        DbEngine::MySql => MYSQL_PLAN,
        DbEngine::Sqlite => unreachable!("rejected by monitor_support"),
    })
}

/// Heuristic over the runtime's error text (`DbError` display): Postgres
/// `42501`, MySQL 1227/1142/1044 and the generic "permission denied" /
/// "access denied" wording.
pub fn is_privilege_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("permission denied")
        || m.contains("access denied")
        || m.contains("insufficient privilege")
        || m.contains("42501")
        || m.contains("error 1227")
        || m.contains("error 1142")
        || m.contains("error 1044")
}

// =============================================================================
// Parsers
// =============================================================================

/// A monitor result did not have the expected shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorParseError(pub String);

impl fmt::Display for MonitorParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unexpected monitor result: {}", self.0)
    }
}

fn require_columns(r: &TextResult, cols: &[&str]) -> Result<(), MonitorParseError> {
    let missing: Vec<&str> = cols
        .iter()
        .copied()
        .filter(|c| r.column_index(c).is_none())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(MonitorParseError(format!(
            "missing column(s) {}",
            missing.join(", ")
        )))
    }
}

fn text(r: &TextResult, row: usize, col: &str) -> Option<String> {
    r.get(row, col)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Non-negative millisecond count; negative (clock skew) clamps to 0,
/// fractional values are truncated, garbage is `None`.
fn millis(r: &TextResult, row: usize, col: &str) -> Option<u64> {
    let raw = r.get(row, col)?.trim();
    if let Ok(v) = raw.parse::<i64>() {
        return Some(v.max(0) as u64);
    }
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| v.max(0.0) as u64)
}

fn boolean(r: &TextResult, row: usize, col: &str) -> bool {
    matches!(
        r.get(row, col).map(|s| s.trim().to_ascii_lowercase()),
        Some(ref s) if s == "t" || s == "true" || s == "1" || s == "yes"
    )
}

/// Comma/space separated id list (`pg_blocking_pids` rendered with
/// `array_to_string`, or the raw `{1,2}` array text). Invalid entries are
/// dropped; result sorted and deduplicated.
fn id_list(raw: Option<&str>) -> Vec<SessionId> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let set: BTreeSet<SessionId> = raw
        .trim_matches(|c| c == '{' || c == '}')
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(SessionId::parse)
        .collect();
    set.into_iter().collect()
}

const PG_HIDDEN_QUERY: &str = "<insufficient privilege>";

/// Parse [`MonitorQueryKind::PgSessions`]. Returns the sessions plus whether
/// some rows had their query/state hidden by missing privileges.
pub fn parse_pg_sessions(r: &TextResult) -> Result<(Vec<SessionInfo>, bool), MonitorParseError> {
    require_columns(r, &["pid", "state", "query", "blocked_by", "is_self"])?;
    let mut hidden = false;
    let mut out = Vec::with_capacity(r.len());
    for row in 0..r.len() {
        let Some(id) = r.get(row, "pid").and_then(SessionId::parse) else {
            continue;
        };
        let raw_query = text(r, row, "query");
        let query_hidden = raw_query.as_deref() == Some(PG_HIDDEN_QUERY);
        hidden |= query_hidden;
        let mut s = SessionInfo::new(id, SessionState::from_pg(r.get(row, "state")));
        s.user = text(r, row, "usename");
        s.database = text(r, row, "datname");
        s.client_addr = text(r, row, "client_addr");
        s.application = text(r, row, "application_name");
        s.query = if query_hidden { None } else { raw_query };
        s.query_ms = millis(r, row, "query_ms");
        s.xact_ms = millis(r, row, "xact_ms");
        s.state_ms = millis(r, row, "state_ms");
        s.backend_ms = millis(r, row, "backend_ms");
        s.wait = match (text(r, row, "wait_event_type"), text(r, row, "wait_event")) {
            (Some(t), Some(e)) => Some(format!("{t}: {e}")),
            (Some(t), None) => Some(t),
            (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        s.blocked_by = id_list(r.get(row, "blocked_by"));
        s.blocked_by.retain(|b| *b != id);
        s.is_self = boolean(r, row, "is_self");
        out.push(s);
    }
    Ok((out, hidden))
}

/// Parse [`MonitorQueryKind::PgLocks`] into `(pid, lock)` pairs.
pub fn parse_pg_locks(r: &TextResult) -> Result<Vec<(SessionId, LockDetail)>, MonitorParseError> {
    require_columns(r, &["pid", "locktype", "mode", "granted"])?;
    let mut out = Vec::with_capacity(r.len());
    for row in 0..r.len() {
        let Some(id) = r.get(row, "pid").and_then(SessionId::parse) else {
            continue;
        };
        let lock_type = text(r, row, "locktype").unwrap_or_else(|| "unknown".into());
        let object = match (text(r, row, "schema_name"), text(r, row, "relation")) {
            (Some(s), Some(t)) => Some(format!("{s}.{t}")),
            (None, Some(t)) => Some(t),
            _ => None,
        };
        let detail = match lock_type.as_str() {
            "transactionid" => text(r, row, "xid").map(|x| format!("transaction {x}")),
            "tuple" => match (text(r, row, "page"), text(r, row, "tuple")) {
                (Some(p), Some(t)) => Some(format!("page {p} tuple {t}")),
                _ => None,
            },
            "advisory" => match (text(r, row, "classid"), text(r, row, "objid")) {
                (Some(c), Some(o)) => Some(format!("key {c}/{o}")),
                _ => None,
            },
            _ => None,
        };
        out.push((
            id,
            LockDetail {
                lock_type,
                mode: text(r, row, "mode").unwrap_or_default(),
                granted: boolean(r, row, "granted"),
                object,
                detail,
            },
        ));
    }
    Ok(out)
}

fn mysql_is_background(user: Option<&str>, command: Option<&str>) -> bool {
    matches!(user, Some("event_scheduler" | "system user"))
        || matches!(
            command,
            Some(
                "Daemon"
                    | "Binlog Dump"
                    | "Binlog Dump GTID"
                    | "Connect"
                    | "Register Slave"
                    | "Register Replica"
            )
        )
}

/// Parse [`MonitorQueryKind::MySqlSessions`].
pub fn parse_mysql_sessions(r: &TextResult) -> Result<Vec<SessionInfo>, MonitorParseError> {
    require_columns(r, &["id", "command", "time_s", "info", "is_self"])?;
    let mut out = Vec::with_capacity(r.len());
    for row in 0..r.len() {
        let Some(id) = r.get(row, "id").and_then(SessionId::parse) else {
            continue;
        };
        let user = text(r, row, "user");
        let command = text(r, row, "command");
        let state = if mysql_is_background(user.as_deref(), command.as_deref()) {
            SessionState::Background
        } else {
            match command.as_deref() {
                Some("Sleep") => SessionState::Idle,
                Some("Query" | "Execute" | "Fetch" | "Prepare") => SessionState::Active,
                Some("Killed") => SessionState::Unknown("killed".into()),
                Some(other) => SessionState::Unknown(other.to_ascii_lowercase()),
                None => SessionState::Unknown(String::new()),
            }
        };
        let time_ms = millis(r, row, "time_s").map(|s| s.saturating_mul(1000));
        let mut s = SessionInfo::new(id, state);
        s.user = user;
        s.database = text(r, row, "db");
        s.client_addr = text(r, row, "host");
        s.query = text(r, row, "info");
        s.state_ms = time_ms;
        if s.state == SessionState::Active {
            s.query_ms = time_ms;
        }
        s.wait = text(r, row, "state");
        s.is_self = boolean(r, row, "is_self");
        out.push(s);
    }
    Ok(out)
}

/// One row of `information_schema.INNODB_TRX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MySqlTrx {
    pub id: SessionId,
    pub state: String,
    pub trx_ms: Option<u64>,
    pub wait_ms: Option<u64>,
    pub rows_locked: Option<u64>,
    pub tables_locked: Option<u64>,
}

/// Parse [`MonitorQueryKind::MySqlTransactions`].
pub fn parse_mysql_transactions(r: &TextResult) -> Result<Vec<MySqlTrx>, MonitorParseError> {
    require_columns(r, &["id", "trx_state", "trx_ms"])?;
    let mut out = Vec::with_capacity(r.len());
    for row in 0..r.len() {
        let Some(id) = r.get(row, "id").and_then(SessionId::parse) else {
            continue;
        };
        out.push(MySqlTrx {
            id,
            state: text(r, row, "trx_state").unwrap_or_default(),
            trx_ms: millis(r, row, "trx_ms"),
            wait_ms: millis(r, row, "wait_ms"),
            rows_locked: millis(r, row, "rows_locked"),
            tables_locked: millis(r, row, "tables_locked"),
        });
    }
    Ok(out)
}

/// One waiter → blocker edge from `performance_schema.data_lock_waits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MySqlLockWait {
    pub waiting: SessionId,
    pub blocking: SessionId,
    /// The lock the waiter requested (not granted).
    pub requested: LockDetail,
    /// The conflicting lock the blocker holds (granted).
    pub held: LockDetail,
}

/// Parse [`MonitorQueryKind::MySqlLockWaits`]. Rows whose threads are not
/// foreground connections (`PROCESSLIST_ID` NULL) are skipped.
pub fn parse_mysql_lock_waits(r: &TextResult) -> Result<Vec<MySqlLockWait>, MonitorParseError> {
    require_columns(r, &["waiting_id", "blocking_id"])?;
    let mut out = Vec::with_capacity(r.len());
    for row in 0..r.len() {
        let (Some(waiting), Some(blocking)) = (
            r.get(row, "waiting_id").and_then(SessionId::parse),
            r.get(row, "blocking_id").and_then(SessionId::parse),
        ) else {
            continue;
        };
        if waiting == blocking {
            continue;
        }
        let object = match (
            text(r, row, "object_schema"),
            text(r, row, "object_name"),
            text(r, row, "index_name"),
        ) {
            (Some(s), Some(t), Some(i)) => Some(format!("{s}.{t} ({i})")),
            (Some(s), Some(t), None) => Some(format!("{s}.{t}")),
            (None, Some(t), Some(i)) => Some(format!("{t} ({i})")),
            (None, Some(t), None) => Some(t),
            _ => None,
        };
        let lock_type = text(r, row, "lock_type").unwrap_or_else(|| "RECORD".into());
        let detail = text(r, row, "lock_data").map(|d| format!("lock data {d}"));
        out.push(MySqlLockWait {
            waiting,
            blocking,
            requested: LockDetail {
                lock_type: lock_type.clone(),
                mode: text(r, row, "waiting_mode").unwrap_or_default(),
                granted: false,
                object: object.clone(),
                detail: detail.clone(),
            },
            held: LockDetail {
                lock_type,
                mode: text(r, row, "blocking_mode").unwrap_or_default(),
                granted: true,
                object,
                detail,
            },
        });
    }
    Ok(out)
}

// =============================================================================
// Snapshot assembly
// =============================================================================

/// A refresh failed (required stage error or malformed result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorError {
    pub message: String,
    /// The failure is about missing privileges.
    pub privilege: bool,
}

impl fmt::Display for MonitorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Complete, analysed view of the server's sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorSnapshot {
    pub engine: DbEngine,
    pub sessions: Vec<SessionInfo>,
    pub analysis: BlockingAnalysis,
    /// Degradation notices (optional stages that failed, hidden queries).
    pub warnings: Vec<String>,
}

impl MonitorSnapshot {
    pub fn session(&self, id: SessionId) -> Option<&SessionInfo> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn self_id(&self) -> Option<SessionId> {
        self.sessions.iter().find(|s| s.is_self).map(|s| s.id)
    }

    /// Action SQL for a session in this snapshot: refuses unknown sessions
    /// and the monitor's own connection.
    pub fn action_sql(&self, action: SessionAction, id: SessionId) -> Result<String, ActionError> {
        let session = self.session(id).ok_or(ActionError::UnknownSession(id))?;
        action_sql_for(self.engine, action, session)
    }
}

/// Accumulates the stages of one refresh.
#[derive(Debug, Clone)]
pub struct SnapshotBuilder {
    engine: DbEngine,
    sessions: Vec<SessionInfo>,
    warnings: Vec<String>,
    pg_locks: Vec<(SessionId, LockDetail)>,
    mysql_trx: Vec<MySqlTrx>,
    mysql_waits: Vec<MySqlLockWait>,
}

impl SnapshotBuilder {
    pub fn new(engine: DbEngine) -> Self {
        Self {
            engine,
            sessions: Vec::new(),
            warnings: Vec::new(),
            pg_locks: Vec::new(),
            mysql_trx: Vec::new(),
            mysql_waits: Vec::new(),
        }
    }

    pub fn engine(&self) -> DbEngine {
        self.engine
    }

    /// Feed one stage. `Err` from the server for a required stage (or any
    /// malformed result of a required stage) fails the refresh; optional
    /// stages degrade into warnings.
    pub fn apply(
        &mut self,
        kind: MonitorQueryKind,
        result: Result<&TextResult, &str>,
    ) -> Result<(), MonitorError> {
        let r = match result {
            Ok(r) => r,
            Err(e) => {
                let message = kind.failure_message(e);
                if kind.required() {
                    return Err(MonitorError {
                        message,
                        privilege: is_privilege_error(e),
                    });
                }
                self.warnings.push(message);
                return Ok(());
            }
        };
        let parsed: Result<(), MonitorParseError> = match kind {
            MonitorQueryKind::PgSessions => parse_pg_sessions(r).map(|(s, hidden)| {
                self.sessions = s;
                if hidden {
                    self.warnings.push(
                        "Some sessions belong to other roles: their query and state are \
                         hidden (grant pg_read_all_stats to see them)."
                            .into(),
                    );
                }
            }),
            MonitorQueryKind::PgLocks => parse_pg_locks(r).map(|l| self.pg_locks = l),
            MonitorQueryKind::MySqlSessions => parse_mysql_sessions(r).map(|s| self.sessions = s),
            MonitorQueryKind::MySqlTransactions => {
                parse_mysql_transactions(r).map(|t| self.mysql_trx = t)
            }
            MonitorQueryKind::MySqlLockWaits => {
                parse_mysql_lock_waits(r).map(|w| self.mysql_waits = w)
            }
        };
        match parsed {
            Ok(()) => Ok(()),
            Err(e) if kind.required() => Err(MonitorError {
                message: format!("{}: {e}", kind.label()),
                privilege: false,
            }),
            Err(e) => {
                self.warnings.push(format!("{}: {e}", kind.label()));
                Ok(())
            }
        }
    }

    pub fn finish(self) -> MonitorSnapshot {
        let SnapshotBuilder {
            engine,
            mut sessions,
            warnings,
            pg_locks,
            mysql_trx,
            mysql_waits,
        } = self;
        let index: BTreeMap<SessionId, usize> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id, i))
            .collect();

        for (id, lock) in pg_locks {
            if let Some(&i) = index.get(&id) {
                sessions[i].locks.push(lock);
            }
        }

        for trx in mysql_trx {
            let Some(&i) = index.get(&trx.id) else {
                continue;
            };
            let s = &mut sessions[i];
            s.xact_ms = trx.trx_ms;
            if s.state == SessionState::Idle {
                s.state = SessionState::IdleInTransaction;
            }
            if trx.state.eq_ignore_ascii_case("LOCK WAIT") {
                s.state = SessionState::Active;
                let waited = trx
                    .wait_ms
                    .map(|ms| format!(" for {}", format_duration_ms(ms)))
                    .unwrap_or_default();
                s.wait = Some(format!("InnoDB lock wait{waited}"));
            }
        }

        for w in mysql_waits {
            if let Some(&i) = index.get(&w.waiting) {
                let s = &mut sessions[i];
                // The stages are separate statements: PROCESSLIST may predate
                // the waiting statement. A lock waiter is always executing.
                s.state = SessionState::Active;
                if !s.blocked_by.contains(&w.blocking) {
                    s.blocked_by.push(w.blocking);
                    s.blocked_by.sort();
                }
                if !s.locks.contains(&w.requested) {
                    s.locks.push(w.requested);
                }
            }
            if let Some(&i) = index.get(&w.blocking)
                && !sessions[i].locks.contains(&w.held)
            {
                sessions[i].locks.push(w.held);
            }
        }

        let analysis = BlockingAnalysis::from_sessions(&sessions);
        MonitorSnapshot {
            engine,
            sessions,
            analysis,
            warnings,
        }
    }
}

/// Compact duration: `850 ms`, `12.3 s`, `4m 05s`, `2h 03m`, `3d 04h`.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    let secs = ms / 1000;
    if secs < 3_600 {
        return format!("{}m {:02}s", secs / 60, secs % 60);
    }
    if secs < 86_400 {
        return format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60);
    }
    format!("{}d {:02}h", secs / 86_400, (secs % 86_400) / 3600)
}

// =============================================================================
// Blocking analysis
// =============================================================================

/// Wait-for graph over sessions: an edge `waiter → blocker` for every entry
/// of [`SessionInfo::blocked_by`]. Self-edges are ignored. All traversals use
/// visited sets so cycles (deadlocks in progress) never loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockingAnalysis {
    /// waiter → direct blockers.
    blockers: BTreeMap<SessionId, BTreeSet<SessionId>>,
    /// blocker → direct waiters.
    waiters: BTreeMap<SessionId, BTreeSet<SessionId>>,
    /// Block others, are not blocked themselves.
    roots: BTreeSet<SessionId>,
    /// Strongly connected components with more than one member.
    cycles: Vec<Vec<SessionId>>,
    in_cycle: BTreeSet<SessionId>,
}

impl BlockingAnalysis {
    /// Build from `(waiter, blockers)` pairs.
    pub fn build<I, B>(edges: I) -> Self
    where
        I: IntoIterator<Item = (SessionId, B)>,
        B: IntoIterator<Item = SessionId>,
    {
        let mut blockers: BTreeMap<SessionId, BTreeSet<SessionId>> = BTreeMap::new();
        let mut waiters: BTreeMap<SessionId, BTreeSet<SessionId>> = BTreeMap::new();
        for (waiter, bs) in edges {
            for b in bs {
                if b == waiter {
                    continue;
                }
                blockers.entry(waiter).or_default().insert(b);
                waiters.entry(b).or_default().insert(waiter);
            }
        }
        let roots = waiters
            .keys()
            .copied()
            .filter(|b| !blockers.contains_key(b))
            .collect();
        let cycles = find_cycles(&blockers);
        let in_cycle = cycles.iter().flatten().copied().collect();
        Self {
            blockers,
            waiters,
            roots,
            cycles,
            in_cycle,
        }
    }

    pub fn from_sessions(sessions: &[SessionInfo]) -> Self {
        Self::build(
            sessions
                .iter()
                .map(|s| (s.id, s.blocked_by.iter().copied())),
        )
    }

    pub fn is_blocked(&self, id: SessionId) -> bool {
        self.blockers.contains_key(&id)
    }

    pub fn is_blocking(&self, id: SessionId) -> bool {
        self.waiters.contains_key(&id)
    }

    /// Blocks at least one session and waits on nobody: killing it unblocks
    /// its whole tree.
    pub fn is_root_blocker(&self, id: SessionId) -> bool {
        self.roots.contains(&id)
    }

    pub fn root_blockers(&self) -> Vec<SessionId> {
        self.roots.iter().copied().collect()
    }

    pub fn direct_blockers(&self, id: SessionId) -> Vec<SessionId> {
        self.blockers
            .get(&id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn direct_waiters(&self, id: SessionId) -> Vec<SessionId> {
        self.waiters
            .get(&id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Every session transitively waiting on `id` (excluding `id`).
    pub fn transitive_waiters(&self, id: SessionId) -> Vec<SessionId> {
        let mut out = bfs(&self.waiters, id);
        out.remove(&id);
        out.into_iter().collect()
    }

    /// Root blockers `id` ultimately waits on. Empty when `id` is not
    /// blocked, or when it only waits on a cycle (deadlock).
    pub fn roots_of(&self, id: SessionId) -> Vec<SessionId> {
        bfs(&self.blockers, id)
            .into_iter()
            .filter(|s| *s != id && self.roots.contains(s))
            .collect()
    }

    /// Path `id → blocker → blocker's blocker → …` following the smallest
    /// blocker id at each step; stops at a session with no blocker or right
    /// before revisiting a session (cycle).
    pub fn chain(&self, id: SessionId) -> Vec<SessionId> {
        let mut path = vec![id];
        let mut seen = BTreeSet::from([id]);
        let mut cur = id;
        while let Some(next) = self.blockers.get(&cur).and_then(|b| b.iter().next()) {
            if !seen.insert(*next) {
                break;
            }
            path.push(*next);
            cur = *next;
        }
        path
    }

    /// One chain per blocked "leaf" (blocked, blocking nobody), from the
    /// leaf up to its root (see [`Self::chain`]). Every member of a pure
    /// cycle blocks someone, so such cycles have no leaf and are reported by
    /// [`Self::cycles`] instead.
    pub fn chains(&self) -> Vec<Vec<SessionId>> {
        self.blockers
            .keys()
            .copied()
            .filter(|w| !self.waiters.contains_key(w))
            .map(|leaf| self.chain(leaf))
            .collect()
    }

    /// Distance (edges) from `id` to the nearest session it waits on that is
    /// not itself blocked; 0 when not blocked. Cycle-safe.
    pub fn depth(&self, id: SessionId) -> usize {
        if !self.is_blocked(id) {
            return 0;
        }
        let mut seen = BTreeSet::from([id]);
        let mut queue = VecDeque::from([(id, 0usize)]);
        let mut best_any = 0;
        while let Some((cur, d)) = queue.pop_front() {
            best_any = best_any.max(d);
            match self.blockers.get(&cur) {
                None => return d,
                Some(bs) => {
                    for b in bs {
                        if seen.insert(*b) {
                            queue.push_back((*b, d + 1));
                        }
                    }
                }
            }
        }
        // Only cycles upstream: report how far we got.
        best_any
    }

    /// Deadlock cycles (each sorted ascending).
    pub fn cycles(&self) -> &[Vec<SessionId>] {
        &self.cycles
    }

    pub fn in_cycle(&self, id: SessionId) -> bool {
        self.in_cycle.contains(&id)
    }

    pub fn has_blocking(&self) -> bool {
        !self.blockers.is_empty()
    }

    /// Number of sessions currently waiting on someone.
    pub fn blocked_count(&self) -> usize {
        self.blockers.len()
    }
}

fn bfs(graph: &BTreeMap<SessionId, BTreeSet<SessionId>>, start: SessionId) -> BTreeSet<SessionId> {
    let mut seen = BTreeSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(cur) = queue.pop_front() {
        if let Some(next) = graph.get(&cur) {
            for n in next {
                if seen.insert(*n) {
                    queue.push_back(*n);
                }
            }
        }
    }
    seen
}

/// Iterative Tarjan SCC; returns components of size > 1 (sorted).
fn find_cycles(graph: &BTreeMap<SessionId, BTreeSet<SessionId>>) -> Vec<Vec<SessionId>> {
    let mut nodes: BTreeSet<SessionId> = graph.keys().copied().collect();
    for vs in graph.values() {
        nodes.extend(vs.iter().copied());
    }
    let empty = BTreeSet::new();
    let mut index: BTreeMap<SessionId, usize> = BTreeMap::new();
    let mut low: BTreeMap<SessionId, usize> = BTreeMap::new();
    let mut on_stack: BTreeSet<SessionId> = BTreeSet::new();
    let mut stack: Vec<SessionId> = Vec::new();
    let mut next_index = 0usize;
    let mut out = Vec::new();

    for &start in &nodes {
        if index.contains_key(&start) {
            continue;
        }
        // (node, successors iterator position)
        let mut call: Vec<(SessionId, Vec<SessionId>, usize)> = Vec::new();
        index.insert(start, next_index);
        low.insert(start, next_index);
        next_index += 1;
        stack.push(start);
        on_stack.insert(start);
        call.push((
            start,
            graph
                .get(&start)
                .unwrap_or(&empty)
                .iter()
                .copied()
                .collect(),
            0,
        ));

        while let Some((v, succ, pos)) = call.last_mut() {
            let v = *v;
            if *pos < succ.len() {
                let w = succ[*pos];
                *pos += 1;
                if let std::collections::btree_map::Entry::Vacant(slot) = index.entry(w) {
                    slot.insert(next_index);
                    low.insert(w, next_index);
                    next_index += 1;
                    stack.push(w);
                    on_stack.insert(w);
                    call.push((
                        w,
                        graph.get(&w).unwrap_or(&empty).iter().copied().collect(),
                        0,
                    ));
                } else if on_stack.contains(&w) {
                    let lw = index[&w];
                    let lv = low.get_mut(&v).expect("visited");
                    *lv = (*lv).min(lw);
                }
            } else {
                call.pop();
                if let Some((parent, _, _)) = call.last() {
                    let lv = low[&v];
                    let lp = low.get_mut(parent).expect("visited");
                    *lp = (*lp).min(lv);
                }
                if low[&v] == index[&v] {
                    let mut comp = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack.remove(&w);
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if comp.len() > 1 {
                        comp.sort();
                        out.push(comp);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

// =============================================================================
// Actions
// =============================================================================

/// Session action offered by the monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionAction {
    /// Cancel the running statement; the connection survives.
    Cancel,
    /// Close the connection (rolls back its transaction). Destructive.
    Terminate,
}

impl SessionAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cancel => "Cancel query",
            Self::Terminate => "Terminate session",
        }
    }

    pub fn is_destructive(self) -> bool {
        matches!(self, Self::Terminate)
    }
}

/// Why an action SQL could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    Unsupported(MonitorUnsupported),
    /// Refused: the target is the monitor's own connection.
    SelfSession(SessionId),
    /// Id outside the engine's range (Postgres pids are `int4`).
    InvalidId(SessionId),
    UnknownSession(SessionId),
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(u) => write!(f, "{u}"),
            Self::SelfSession(id) => write!(
                f,
                "Session {id} is the monitor's own connection; refusing to cancel or terminate it."
            ),
            Self::InvalidId(id) => write!(f, "Session id {id} is out of range for this engine."),
            Self::UnknownSession(id) => {
                write!(
                    f,
                    "Session {id} is no longer in the session list; refresh first."
                )
            }
        }
    }
}

/// Build the SQL for `action` on `id`. Only the validated integer is ever
/// formatted into the statement.
pub fn action_sql(
    engine: DbEngine,
    action: SessionAction,
    id: SessionId,
) -> Result<String, ActionError> {
    monitor_support(engine).map_err(ActionError::Unsupported)?;
    match engine {
        DbEngine::Postgres => {
            let pid = i32::try_from(id.get()).map_err(|_| ActionError::InvalidId(id))?;
            let func = match action {
                SessionAction::Cancel => "pg_cancel_backend",
                SessionAction::Terminate => "pg_terminate_backend",
            };
            Ok(format!("SELECT pg_catalog.{func}({pid}) AS ok"))
        }
        DbEngine::MySql => {
            let n: u64 = id.get();
            Ok(match action {
                SessionAction::Cancel => format!("KILL QUERY {n}"),
                SessionAction::Terminate => format!("KILL CONNECTION {n}"),
            })
        }
        DbEngine::Sqlite => unreachable!("rejected by monitor_support"),
    }
}

/// [`action_sql`] for a listed session; refuses the monitor's own connection.
pub fn action_sql_for(
    engine: DbEngine,
    action: SessionAction,
    session: &SessionInfo,
) -> Result<String, ActionError> {
    if session.is_self {
        return Err(ActionError::SelfSession(session.id));
    }
    action_sql(engine, action, session.id)
}

/// Result of running an action statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    /// The server accepted the request (the signal was sent / KILL ran).
    Done(String),
    /// The server refused or failed.
    Failed(String),
}

/// Interpret the server's reply to [`action_sql`].
pub fn interpret_action_result(
    engine: DbEngine,
    action: SessionAction,
    id: SessionId,
    result: Result<&TextResult, &str>,
) -> ActionOutcome {
    let verb = match action {
        SessionAction::Cancel => "Cancel requested for",
        SessionAction::Terminate => "Terminated",
    };
    match result {
        Err(e) => {
            let hint = if is_privilege_error(e) {
                match engine {
                    DbEngine::Postgres => " (needs superuser, the same role, or pg_signal_backend)",
                    _ => " (needs CONNECTION_ADMIN / SUPER to act on other users' sessions)",
                }
            } else {
                ""
            };
            ActionOutcome::Failed(format!(
                "{} on session {id} failed{hint}: {}",
                action.label(),
                e.trim()
            ))
        }
        Ok(r) => match engine {
            DbEngine::Postgres => {
                let ok = r.column_index("ok").is_some() && boolean(r, 0, "ok");
                if ok {
                    ActionOutcome::Done(format!("{verb} session {id}."))
                } else {
                    ActionOutcome::Failed(format!(
                        "{} on session {id} was not performed: the session is gone or \
                         is not a client backend you may signal.",
                        action.label()
                    ))
                }
            }
            _ => ActionOutcome::Done(format!("{verb} session {id}.")),
        },
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(columns: &[&str], rows: &[&[Option<&str>]]) -> TextResult {
        TextResult {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| c.map(str::to_string)).collect())
                .collect(),
        }
    }

    fn sid(n: u64) -> SessionId {
        SessionId::new(n).unwrap()
    }

    fn ids(v: &[u64]) -> Vec<SessionId> {
        v.iter().map(|n| sid(*n)).collect()
    }

    const PG_COLS: &[&str] = &[
        "pid",
        "usename",
        "datname",
        "client_addr",
        "application_name",
        "state",
        "query",
        "wait_event_type",
        "wait_event",
        "query_ms",
        "xact_ms",
        "state_ms",
        "backend_ms",
        "blocked_by",
        "is_self",
    ];

    fn pg_sessions_fixture() -> TextResult {
        tr(
            PG_COLS,
            &[
                &[
                    Some("101"),
                    Some("app"),
                    Some("shop"),
                    Some("10.0.0.5:51234"),
                    Some("psql"),
                    Some("idle in transaction"),
                    Some("UPDATE accounts SET balance = balance - 10 WHERE id = 1"),
                    Some("Client"),
                    Some("ClientRead"),
                    Some("65000"),
                    Some("70000"),
                    Some("64000"),
                    Some("900000"),
                    Some(""),
                    Some("f"),
                ],
                &[
                    Some("102"),
                    Some("app"),
                    Some("shop"),
                    Some("10.0.0.6:40000"),
                    Some("api"),
                    Some("active"),
                    Some("UPDATE accounts SET balance = 0 WHERE id = 1"),
                    Some("Lock"),
                    Some("transactionid"),
                    Some("30500"),
                    Some("30501"),
                    Some("30500"),
                    Some("40000"),
                    Some("101"),
                    Some("f"),
                ],
                &[
                    Some("103"),
                    Some("app"),
                    Some("shop"),
                    None,
                    Some("worker"),
                    Some("active"),
                    Some("DELETE FROM accounts WHERE id = 1"),
                    Some("Lock"),
                    Some("tuple"),
                    Some("12000"),
                    Some("12000"),
                    Some("12000"),
                    Some("20000"),
                    Some("102,101"),
                    Some("f"),
                ],
                &[
                    Some("200"),
                    Some("invoke"),
                    Some("shop"),
                    Some("127.0.0.1:5000"),
                    Some("invoke-db"),
                    Some("active"),
                    Some("SELECT a.pid::text AS pid ..."),
                    None,
                    None,
                    Some("0"),
                    Some("-3"),
                    Some("0"),
                    Some("1000"),
                    Some(""),
                    Some("t"),
                ],
                &[
                    Some("300"),
                    Some("other"),
                    Some("hr"),
                    None,
                    None,
                    None,
                    Some("<insufficient privilege>"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(""),
                    Some("f"),
                ],
                &[
                    Some("400"),
                    Some("app"),
                    Some("shop"),
                    Some("local socket"),
                    Some(""),
                    Some("idle"),
                    Some("SELECT 1"),
                    Some("Client"),
                    Some("ClientRead"),
                    Some("5000.7"),
                    None,
                    Some("4999"),
                    Some("100000"),
                    None,
                    Some("f"),
                ],
                // garbage pid row is skipped
                &[
                    Some("-1"),
                    None,
                    None,
                    None,
                    None,
                    Some("active"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("f"),
                ],
            ],
        )
    }

    #[test]
    fn session_id_parse_is_strict() {
        assert_eq!(SessionId::parse(" 42 "), Some(sid(42)));
        assert_eq!(SessionId::parse("0"), None);
        assert_eq!(SessionId::parse("-5"), None);
        assert_eq!(SessionId::parse("+5"), None);
        assert_eq!(SessionId::parse("5.0"), None);
        assert_eq!(SessionId::parse("1e3"), None);
        assert_eq!(SessionId::parse("12; DROP TABLE x"), None);
        assert_eq!(SessionId::parse(""), None);
        assert_eq!(SessionId::parse("99999999999999999999999"), None);
        assert_eq!(
            SessionId::parse("18446744073709551615"),
            Some(sid(u64::MAX))
        );
        assert_eq!(SessionId::new(0), None);
    }

    #[test]
    fn parses_pg_sessions_fixture() {
        let (sessions, hidden) = parse_pg_sessions(&pg_sessions_fixture()).unwrap();
        assert!(hidden);
        assert_eq!(sessions.len(), 6, "garbage pid skipped");

        let a = &sessions[0];
        assert_eq!(a.id, sid(101));
        assert_eq!(a.state, SessionState::IdleInTransaction);
        assert_eq!(a.user.as_deref(), Some("app"));
        assert_eq!(a.database.as_deref(), Some("shop"));
        assert_eq!(a.client_addr.as_deref(), Some("10.0.0.5:51234"));
        assert_eq!(a.application.as_deref(), Some("psql"));
        assert_eq!(a.xact_ms, Some(70_000));
        assert_eq!(a.display_duration_ms(), Some(70_000));
        assert_eq!(a.wait.as_deref(), Some("Client: ClientRead"));
        assert!(a.blocked_by.is_empty());
        assert!(!a.is_self);

        let b = &sessions[1];
        assert_eq!(b.state, SessionState::Active);
        assert_eq!(b.blocked_by, ids(&[101]));
        assert_eq!(b.wait.as_deref(), Some("Lock: transactionid"));
        assert_eq!(b.display_duration_ms(), Some(30_500));

        let c = &sessions[2];
        assert_eq!(c.blocked_by, ids(&[101, 102]), "sorted");
        assert_eq!(c.client_addr, None);

        let me = &sessions[3];
        assert!(me.is_self);
        assert_eq!(me.xact_ms, Some(0), "negative clamps to 0");

        let hidden_row = &sessions[4];
        assert_eq!(hidden_row.query, None);
        assert_eq!(hidden_row.state, SessionState::Unknown(String::new()));
        assert_eq!(hidden_row.state.label(), "unknown");

        let idle = &sessions[5];
        assert!(idle.state.is_idle());
        assert_eq!(idle.query_ms, Some(5000), "fractional truncated");
        assert_eq!(idle.application, None, "empty -> None");
        assert_eq!(idle.display_duration_ms(), Some(4999));
    }

    #[test]
    fn pg_sessions_missing_column_is_error() {
        let r = tr(&["pid", "state"], &[&[Some("1"), Some("idle")]]);
        let err = parse_pg_sessions(&r).unwrap_err();
        assert!(err.0.contains("query"), "{err}");
        assert!(err.0.contains("blocked_by"), "{err}");
    }

    #[test]
    fn pg_blocked_by_accepts_array_text_and_drops_self() {
        let mut r = tr(
            PG_COLS,
            &[&[
                Some("7"),
                None,
                None,
                None,
                None,
                Some("active"),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("{9,7,8,x}"),
                Some("false"),
            ]],
        );
        let (s, _) = parse_pg_sessions(&r).unwrap();
        assert_eq!(s[0].blocked_by, ids(&[8, 9]));
        r.rows[0][13] = Some("".into());
        let (s, hidden) = parse_pg_sessions(&r).unwrap();
        assert!(s[0].blocked_by.is_empty());
        assert!(!hidden);
    }

    fn pg_locks_fixture() -> TextResult {
        tr(
            &[
                "pid",
                "locktype",
                "mode",
                "granted",
                "schema_name",
                "relation",
                "xid",
                "page",
                "tuple",
                "classid",
                "objid",
            ],
            &[
                &[
                    Some("102"),
                    Some("transactionid"),
                    Some("ShareLock"),
                    Some("f"),
                    None,
                    None,
                    Some("812"),
                    None,
                    None,
                    None,
                    None,
                ],
                &[
                    Some("102"),
                    Some("relation"),
                    Some("RowExclusiveLock"),
                    Some("t"),
                    Some("public"),
                    Some("accounts"),
                    None,
                    None,
                    None,
                    None,
                    None,
                ],
                &[
                    Some("103"),
                    Some("tuple"),
                    Some("ExclusiveLock"),
                    Some("f"),
                    Some("public"),
                    Some("accounts"),
                    None,
                    Some("0"),
                    Some("3"),
                    None,
                    None,
                ],
                &[
                    Some("104"),
                    Some("advisory"),
                    Some("ExclusiveLock"),
                    Some("f"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("0"),
                    Some("42"),
                ],
            ],
        )
    }

    #[test]
    fn parses_pg_locks_fixture() {
        let locks = parse_pg_locks(&pg_locks_fixture()).unwrap();
        assert_eq!(locks.len(), 4);
        assert_eq!(locks[0].0, sid(102));
        assert_eq!(
            locks[0].1.describe(),
            "waiting ShareLock on transactionid (transaction 812)"
        );
        assert_eq!(
            locks[1].1.describe(),
            "holds RowExclusiveLock on public.accounts [relation]"
        );
        assert_eq!(
            locks[2].1.describe(),
            "waiting ExclusiveLock on public.accounts [tuple] (page 0 tuple 3)"
        );
        assert_eq!(locks[3].1.detail.as_deref(), Some("key 0/42"));
        assert!(parse_pg_locks(&tr(&["pid"], &[])).is_err());
    }

    #[test]
    fn pg_snapshot_combines_sessions_and_locks() {
        let mut b = SnapshotBuilder::new(DbEngine::Postgres);
        b.apply(MonitorQueryKind::PgSessions, Ok(&pg_sessions_fixture()))
            .unwrap();
        b.apply(MonitorQueryKind::PgLocks, Ok(&pg_locks_fixture()))
            .unwrap();
        let snap = b.finish();
        assert_eq!(snap.self_id(), Some(sid(200)));
        assert_eq!(snap.warnings.len(), 1, "{:?}", snap.warnings);
        assert!(snap.warnings[0].contains("pg_read_all_stats"));
        let b102 = snap.session(sid(102)).unwrap();
        assert_eq!(b102.locks.len(), 2);
        assert!(snap.analysis.is_root_blocker(sid(101)));
        assert!(snap.analysis.is_blocked(sid(102)));
        assert_eq!(snap.analysis.roots_of(sid(103)), ids(&[101]));
        assert_eq!(snap.analysis.transitive_waiters(sid(101)), ids(&[102, 103]));
        // lock for pid 104 (not in session list) is dropped silently
        assert!(snap.session(sid(104)).is_none());
    }

    #[test]
    fn pg_optional_lock_failure_degrades_required_failure_errors() {
        let mut b = SnapshotBuilder::new(DbEngine::Postgres);
        b.apply(MonitorQueryKind::PgSessions, Ok(&pg_sessions_fixture()))
            .unwrap();
        b.apply(
            MonitorQueryKind::PgLocks,
            Err("permission denied: ERROR: permission denied for view pg_locks"),
        )
        .unwrap();
        let snap = b.finish();
        assert!(snap.warnings.iter().any(|w| w.contains("pg_blocking_pids")));
        assert!(snap.analysis.is_root_blocker(sid(101)));

        let mut b = SnapshotBuilder::new(DbEngine::Postgres);
        let err = b
            .apply(
                MonitorQueryKind::PgSessions,
                Err("permission denied: ERROR: permission denied for view pg_stat_activity (SQLSTATE 42501)"),
            )
            .unwrap_err();
        assert!(err.privilege);
        assert!(err.message.contains("insufficient privilege"));

        let mut b = SnapshotBuilder::new(DbEngine::Postgres);
        let err = b
            .apply(MonitorQueryKind::PgSessions, Ok(&tr(&["x"], &[])))
            .unwrap_err();
        assert!(!err.privilege);
        assert!(err.message.contains("missing column"));
    }

    const MY_COLS: &[&str] = &[
        "id", "user", "host", "db", "command", "time_s", "state", "info", "is_self",
    ];

    fn mysql_sessions_fixture() -> TextResult {
        tr(
            MY_COLS,
            &[
                &[
                    Some("5"),
                    Some("event_scheduler"),
                    Some("localhost"),
                    None,
                    Some("Daemon"),
                    Some("8000"),
                    Some("Waiting on empty queue"),
                    None,
                    Some("0"),
                ],
                &[
                    Some("11"),
                    Some("app"),
                    Some("10.0.0.5:51000"),
                    Some("shop"),
                    Some("Sleep"),
                    Some("65"),
                    Some(""),
                    None,
                    Some("0"),
                ],
                &[
                    Some("12"),
                    Some("app"),
                    Some("10.0.0.6:51001"),
                    Some("shop"),
                    Some("Query"),
                    Some("30"),
                    Some("updating"),
                    Some("UPDATE accounts SET balance = 0 WHERE id = 1"),
                    Some("0"),
                ],
                &[
                    Some("13"),
                    Some("app"),
                    Some("10.0.0.7:51002"),
                    Some("shop"),
                    Some("Sleep"),
                    Some("2"),
                    Some(""),
                    None,
                    Some("0"),
                ],
                &[
                    Some("20"),
                    Some("invoke"),
                    Some("127.0.0.1:6000"),
                    Some("shop"),
                    Some("Query"),
                    Some("0"),
                    Some("executing"),
                    Some("SELECT p.ID AS id ..."),
                    Some("1"),
                ],
            ],
        )
    }

    fn mysql_trx_fixture() -> TextResult {
        tr(
            &[
                "id",
                "trx_state",
                "trx_ms",
                "wait_ms",
                "rows_locked",
                "tables_locked",
            ],
            &[
                &[
                    Some("11"),
                    Some("RUNNING"),
                    Some("70000"),
                    None,
                    Some("1"),
                    Some("1"),
                ],
                &[
                    Some("12"),
                    Some("LOCK WAIT"),
                    Some("30010"),
                    Some("29990"),
                    Some("1"),
                    Some("1"),
                ],
            ],
        )
    }

    fn mysql_waits_fixture() -> TextResult {
        tr(
            &[
                "waiting_id",
                "blocking_id",
                "object_schema",
                "object_name",
                "index_name",
                "lock_type",
                "waiting_mode",
                "blocking_mode",
                "lock_data",
            ],
            &[
                &[
                    Some("12"),
                    Some("11"),
                    Some("shop"),
                    Some("accounts"),
                    Some("PRIMARY"),
                    Some("RECORD"),
                    Some("X,REC_NOT_GAP"),
                    Some("X,REC_NOT_GAP"),
                    Some("1"),
                ],
                // duplicate edge (two lock rows) must not duplicate blocked_by
                &[
                    Some("12"),
                    Some("11"),
                    Some("shop"),
                    Some("accounts"),
                    None,
                    Some("TABLE"),
                    Some("IX"),
                    Some("X"),
                    None,
                ],
                // background thread (NULL processlist id) skipped
                &[None, Some("11"), None, None, None, None, None, None, None],
            ],
        )
    }

    #[test]
    fn parses_mysql_sessions_fixture() {
        let s = parse_mysql_sessions(&mysql_sessions_fixture()).unwrap();
        assert_eq!(s.len(), 5);
        assert_eq!(s[0].state, SessionState::Background);
        assert_eq!(s[1].state, SessionState::Idle);
        assert_eq!(s[1].state_ms, Some(65_000));
        assert_eq!(s[1].query_ms, None);
        assert_eq!(s[2].state, SessionState::Active);
        assert_eq!(s[2].query_ms, Some(30_000));
        assert_eq!(s[2].wait.as_deref(), Some("updating"));
        assert_eq!(s[2].client_addr.as_deref(), Some("10.0.0.6:51001"));
        assert_eq!(s[1].wait, None, "empty state -> None");
        assert!(s[4].is_self);
        assert!(parse_mysql_sessions(&tr(&["id"], &[])).is_err());
    }

    #[test]
    fn parses_mysql_trx_and_waits() {
        let t = parse_mysql_transactions(&mysql_trx_fixture()).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].state, "LOCK WAIT");
        assert_eq!(t[1].wait_ms, Some(29_990));
        assert_eq!(t[0].rows_locked, Some(1));

        let w = parse_mysql_lock_waits(&mysql_waits_fixture()).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].waiting, sid(12));
        assert_eq!(w[0].blocking, sid(11));
        assert_eq!(
            w[0].requested.describe(),
            "waiting X,REC_NOT_GAP on shop.accounts (PRIMARY) [RECORD] (lock data 1)"
        );
        assert!(w[0].held.granted);
        assert_eq!(w[1].requested.object.as_deref(), Some("shop.accounts"));
    }

    #[test]
    fn mysql_snapshot_merges_all_stages() {
        let mut b = SnapshotBuilder::new(DbEngine::MySql);
        b.apply(
            MonitorQueryKind::MySqlSessions,
            Ok(&mysql_sessions_fixture()),
        )
        .unwrap();
        b.apply(
            MonitorQueryKind::MySqlTransactions,
            Ok(&mysql_trx_fixture()),
        )
        .unwrap();
        b.apply(MonitorQueryKind::MySqlLockWaits, Ok(&mysql_waits_fixture()))
            .unwrap();
        let snap = b.finish();
        assert!(snap.warnings.is_empty());
        let a = snap.session(sid(11)).unwrap();
        assert_eq!(a.state, SessionState::IdleInTransaction);
        assert_eq!(a.xact_ms, Some(70_000));
        assert_eq!(a.locks.len(), 2, "both held locks attached to blocker");
        let blocked = snap.session(sid(12)).unwrap();
        assert_eq!(blocked.blocked_by, ids(&[11]));
        assert_eq!(blocked.wait.as_deref(), Some("InnoDB lock wait for 30.0 s"));
        assert_eq!(blocked.locks.len(), 2);
        assert_eq!(snap.session(sid(13)).unwrap().state, SessionState::Idle);
        assert!(snap.analysis.is_root_blocker(sid(11)));
        assert_eq!(snap.analysis.roots_of(sid(12)), ids(&[11]));
    }

    #[test]
    fn mysql_waiter_seen_idle_in_processlist_is_active() {
        // PROCESSLIST read before session 12 started its UPDATE (Sleep), the
        // lock-wait stage a moment later already sees it waiting.
        let mut sessions = mysql_sessions_fixture();
        sessions.rows[2][4] = Some("Sleep".into());
        sessions.rows[2][7] = None;
        let mut b = SnapshotBuilder::new(DbEngine::MySql);
        b.apply(MonitorQueryKind::MySqlSessions, Ok(&sessions))
            .unwrap();
        b.apply(
            MonitorQueryKind::MySqlTransactions,
            Err("permission denied: ERROR 1227"),
        )
        .unwrap();
        b.apply(MonitorQueryKind::MySqlLockWaits, Ok(&mysql_waits_fixture()))
            .unwrap();
        let snap = b.finish();
        let s = snap.session(sid(12)).unwrap();
        assert_eq!(s.state, SessionState::Active);
        assert_eq!(s.blocked_by, ids(&[11]));
        // via INNODB_TRX alone (no lock-wait stage)
        let mut b = SnapshotBuilder::new(DbEngine::MySql);
        b.apply(MonitorQueryKind::MySqlSessions, Ok(&sessions))
            .unwrap();
        b.apply(
            MonitorQueryKind::MySqlTransactions,
            Ok(&mysql_trx_fixture()),
        )
        .unwrap();
        assert_eq!(
            b.finish().session(sid(12)).unwrap().state,
            SessionState::Active
        );
    }

    #[test]
    fn mysql_missing_privileges_degrade_gracefully() {
        let mut b = SnapshotBuilder::new(DbEngine::MySql);
        b.apply(
            MonitorQueryKind::MySqlSessions,
            Ok(&mysql_sessions_fixture()),
        )
        .unwrap();
        b.apply(
            MonitorQueryKind::MySqlTransactions,
            Err("permission denied: ERROR 1227 (42000): Access denied; you need (at least one of) the PROCESS privilege(s) for this operation"),
        )
        .unwrap();
        b.apply(
            MonitorQueryKind::MySqlLockWaits,
            Err("permission denied: ERROR 1142 (42000): SELECT command denied to user 'app'@'%' for table 'data_lock_waits'"),
        )
        .unwrap();
        let snap = b.finish();
        assert_eq!(snap.sessions.len(), 5);
        assert_eq!(snap.warnings.len(), 2);
        assert!(snap.warnings[0].contains("PROCESS"));
        assert!(snap.warnings[1].contains("performance_schema"));
        assert!(!snap.analysis.has_blocking());

        let mut b = SnapshotBuilder::new(DbEngine::MySql);
        let err = b
            .apply(
                MonitorQueryKind::MySqlSessions,
                Err("permission denied: ERROR 1227 (42000): Access denied"),
            )
            .unwrap_err();
        assert!(err.privilege);
        assert!(err.message.contains("PROCESS"));
    }

    #[test]
    fn sqlite_is_typed_unsupported() {
        let u = refresh_plan(DbEngine::Sqlite).unwrap_err();
        assert_eq!(u.engine, DbEngine::Sqlite);
        assert!(u.reason.contains("no server"));
        assert!(matches!(
            action_sql(DbEngine::Sqlite, SessionAction::Cancel, sid(1)),
            Err(ActionError::Unsupported(_))
        ));
        assert_eq!(refresh_plan(DbEngine::Postgres).unwrap(), PG_PLAN);
        assert_eq!(refresh_plan(DbEngine::MySql).unwrap().len(), 3);
        for k in refresh_plan(DbEngine::MySql).unwrap() {
            assert!(!k.sql().contains(';'), "single statement");
        }
        assert!(MonitorQueryKind::PgSessions.required());
        assert!(!MonitorQueryKind::MySqlLockWaits.required());
        assert!(!monitor_query_options().rollback_after);
    }

    // ---- blocking analysis --------------------------------------------------

    fn graph(edges: &[(u64, &[u64])]) -> BlockingAnalysis {
        BlockingAnalysis::build(
            edges
                .iter()
                .map(|(w, bs)| (sid(*w), bs.iter().map(|b| sid(*b)).collect::<Vec<_>>())),
        )
    }

    #[test]
    fn linear_chain() {
        // 3 waits on 2 waits on 1
        let g = graph(&[(1, &[]), (2, &[1]), (3, &[2])]);
        assert_eq!(g.root_blockers(), ids(&[1]));
        assert!(g.is_root_blocker(sid(1)));
        assert!(!g.is_root_blocker(sid(2)));
        assert!(g.is_blocking(sid(2)) && g.is_blocked(sid(2)));
        assert_eq!(g.chain(sid(3)), ids(&[3, 2, 1]));
        assert_eq!(g.chains(), vec![ids(&[3, 2, 1])]);
        assert_eq!(g.roots_of(sid(3)), ids(&[1]));
        assert_eq!(g.roots_of(sid(1)), Vec::<SessionId>::new());
        assert_eq!(g.depth(sid(3)), 2);
        assert_eq!(g.depth(sid(1)), 0);
        assert_eq!(g.transitive_waiters(sid(1)), ids(&[2, 3]));
        assert_eq!(g.direct_waiters(sid(1)), ids(&[2]));
        assert_eq!(g.blocked_count(), 2);
        assert!(g.cycles().is_empty());
    }

    #[test]
    fn multiple_roots_and_fan_in() {
        // 10 waits on 1 and 2 (shared lock holders); 11 waits on 10; 20 waits on 5
        let g = graph(&[(10, &[1, 2]), (11, &[10]), (20, &[5])]);
        assert_eq!(g.root_blockers(), ids(&[1, 2, 5]));
        assert_eq!(g.roots_of(sid(11)), ids(&[1, 2]));
        assert_eq!(g.roots_of(sid(20)), ids(&[5]));
        assert_eq!(g.chain(sid(11)), ids(&[11, 10, 1]));
        let mut chains = g.chains();
        chains.sort();
        assert_eq!(chains, vec![ids(&[11, 10, 1]), ids(&[20, 5])]);
        assert_eq!(g.transitive_waiters(sid(2)), ids(&[10, 11]));
        assert_eq!(g.direct_blockers(sid(10)), ids(&[1, 2]));
        assert!(g.cycles().is_empty());
    }

    #[test]
    fn cycles_are_detected_and_traversals_terminate() {
        // 1 <-> 2 deadlock; 3 waits on 1; 4 -> 5 -> 6 -> 4 cycle; 7 self-edge ignored
        let g = graph(&[
            (1, &[2]),
            (2, &[1]),
            (3, &[1]),
            (4, &[5]),
            (5, &[6]),
            (6, &[4]),
            (7, &[7]),
        ]);
        assert_eq!(g.cycles(), &[ids(&[1, 2]), ids(&[4, 5, 6])]);
        assert!(g.in_cycle(sid(1)) && g.in_cycle(sid(6)));
        assert!(!g.in_cycle(sid(3)));
        assert!(g.root_blockers().is_empty(), "cycle members are not roots");
        assert!(!g.is_blocked(sid(7)), "self-edge dropped");
        assert_eq!(g.roots_of(sid(3)), Vec::<SessionId>::new());
        assert_eq!(g.chain(sid(3)), ids(&[3, 1, 2]));
        assert_eq!(g.chain(sid(4)), ids(&[4, 5, 6]));
        assert_eq!(g.transitive_waiters(sid(1)), ids(&[2, 3]));
        assert!(g.depth(sid(3)) >= 1);
        assert_eq!(g.chains(), vec![ids(&[3, 1, 2])]);
    }

    #[test]
    fn cycle_with_external_root() {
        // 1 <-> 2 and 2 also waits on 9 (root)
        let g = graph(&[(1, &[2]), (2, &[1, 9])]);
        assert_eq!(g.root_blockers(), ids(&[9]));
        assert_eq!(g.roots_of(sid(1)), ids(&[9]));
        assert_eq!(g.cycles(), &[ids(&[1, 2])]);
        assert_eq!(g.depth(sid(1)), 2);
    }

    #[test]
    fn large_chain_does_not_overflow() {
        let edges: Vec<(u64, Vec<u64>)> = (2..20_000u64).map(|i| (i, vec![i - 1])).collect();
        let g = BlockingAnalysis::build(
            edges
                .iter()
                .map(|(w, b)| (sid(*w), b.iter().map(|x| sid(*x)).collect::<Vec<_>>())),
        );
        assert_eq!(g.root_blockers(), ids(&[1]));
        assert!(g.cycles().is_empty());
        assert_eq!(g.depth(sid(19_999)), 19_998);
        // ring
        let mut ring: Vec<(u64, Vec<u64>)> = (2..5_000u64).map(|i| (i, vec![i - 1])).collect();
        ring.push((1, vec![4_999]));
        let g = BlockingAnalysis::build(
            ring.iter()
                .map(|(w, b)| (sid(*w), b.iter().map(|x| sid(*x)).collect::<Vec<_>>())),
        );
        assert_eq!(g.cycles().len(), 1);
        assert_eq!(g.cycles()[0].len(), 4_999);
    }

    // ---- actions ------------------------------------------------------------

    #[test]
    fn action_builders() {
        assert_eq!(
            action_sql(DbEngine::Postgres, SessionAction::Cancel, sid(4242)).unwrap(),
            "SELECT pg_catalog.pg_cancel_backend(4242) AS ok"
        );
        assert_eq!(
            action_sql(DbEngine::Postgres, SessionAction::Terminate, sid(4242)).unwrap(),
            "SELECT pg_catalog.pg_terminate_backend(4242) AS ok"
        );
        assert_eq!(
            action_sql(DbEngine::MySql, SessionAction::Cancel, sid(77)).unwrap(),
            "KILL QUERY 77"
        );
        assert_eq!(
            action_sql(DbEngine::MySql, SessionAction::Terminate, sid(77)).unwrap(),
            "KILL CONNECTION 77"
        );
        assert_eq!(
            action_sql(DbEngine::Postgres, SessionAction::Cancel, sid(1 << 40)),
            Err(ActionError::InvalidId(sid(1 << 40)))
        );
        assert!(action_sql(DbEngine::MySql, SessionAction::Cancel, sid(u64::MAX)).is_ok());

        let mut me = SessionInfo::new(sid(5), SessionState::Active);
        me.is_self = true;
        assert_eq!(
            action_sql_for(DbEngine::Postgres, SessionAction::Terminate, &me),
            Err(ActionError::SelfSession(sid(5)))
        );
        assert!(SessionAction::Terminate.is_destructive());
        assert!(!SessionAction::Cancel.is_destructive());
    }

    #[test]
    fn snapshot_action_refuses_self_and_unknown() {
        let mut b = SnapshotBuilder::new(DbEngine::Postgres);
        b.apply(MonitorQueryKind::PgSessions, Ok(&pg_sessions_fixture()))
            .unwrap();
        let snap = b.finish();
        assert_eq!(
            snap.action_sql(SessionAction::Cancel, sid(200)),
            Err(ActionError::SelfSession(sid(200)))
        );
        assert_eq!(
            snap.action_sql(SessionAction::Cancel, sid(999)),
            Err(ActionError::UnknownSession(sid(999)))
        );
        assert_eq!(
            snap.action_sql(SessionAction::Cancel, sid(102)).unwrap(),
            "SELECT pg_catalog.pg_cancel_backend(102) AS ok"
        );
        assert!(
            ActionError::SelfSession(sid(1))
                .to_string()
                .contains("own connection")
        );
    }

    #[test]
    fn interprets_action_results() {
        let ok = tr(&["ok"], &[&[Some("t")]]);
        let refused = tr(&["ok"], &[&[Some("f")]]);
        assert_eq!(
            interpret_action_result(DbEngine::Postgres, SessionAction::Cancel, sid(9), Ok(&ok)),
            ActionOutcome::Done("Cancel requested for session 9.".into())
        );
        assert!(matches!(
            interpret_action_result(DbEngine::Postgres, SessionAction::Terminate, sid(9), Ok(&refused)),
            ActionOutcome::Failed(m) if m.contains("gone")
        ));
        assert_eq!(
            interpret_action_result(
                DbEngine::MySql,
                SessionAction::Terminate,
                sid(9),
                Ok(&TextResult::default())
            ),
            ActionOutcome::Done("Terminated session 9.".into())
        );
        assert!(matches!(
            interpret_action_result(
                DbEngine::MySql,
                SessionAction::Cancel,
                sid(9),
                Err("query error: ERROR 1095 (HY000): You are not owner of thread 9")
            ),
            ActionOutcome::Failed(m) if m.contains("1095")
        ));
        assert!(matches!(
            interpret_action_result(
                DbEngine::Postgres,
                SessionAction::Terminate,
                sid(9),
                Err("permission denied: must be a member of the role whose process is being terminated")
            ),
            ActionOutcome::Failed(m) if m.contains("pg_signal_backend")
        ));
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration_ms(850), "850 ms");
        assert_eq!(format_duration_ms(12_345), "12.3 s");
        assert_eq!(format_duration_ms(245_000), "4m 05s");
        assert_eq!(format_duration_ms(7_380_000), "2h 03m");
        assert_eq!(format_duration_ms(273_600_000), "3d 04h");
    }

    #[test]
    fn privilege_heuristic() {
        assert!(is_privilege_error("permission denied: x"));
        assert!(is_privilege_error(
            "query error: ERROR 1227 (42000): Access denied"
        ));
        assert!(!is_privilege_error("query error: syntax error"));
    }
}
