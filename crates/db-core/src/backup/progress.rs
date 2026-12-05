//! Pure classifiers for the tools' stderr / stdout lines: log level, phase,
//! current object and whether a new object started (for "N of M" counters).

use super::{BackupPhase, ToolKind};

/// Severity of one log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LogLevel {
    #[default]
    Info,
    Warning,
    Error,
    /// Continuation of the previous error (`DETAIL:`, `LINE 1:`, `Command was:` …).
    ErrorDetail,
}

/// Classification of one output line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineClass {
    pub level: LogLevel,
    pub phase: Option<BackupPhase>,
    /// Object now being processed (e.g. `public.orders`, `TABLE public.orders`).
    pub object: Option<String>,
    /// `true` when the line marks the start of a new countable object.
    pub object_started: bool,
}

impl LineClass {
    fn level(level: LogLevel) -> Self {
        Self {
            level,
            ..Self::default()
        }
    }

    fn phase(phase: BackupPhase) -> Self {
        Self {
            phase: Some(phase),
            ..Self::default()
        }
    }

    fn object(phase: BackupPhase, object: impl Into<String>, started: bool) -> Self {
        Self {
            level: LogLevel::Info,
            phase: Some(phase),
            object: Some(object.into()),
            object_started: started,
        }
    }
}

/// Line classifier for one tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressParser {
    tool: ToolKind,
}

const TOOL_PREFIXES: [&str; 8] = [
    "pg_dump",
    "pg_restore",
    "psql",
    "mysqldump",
    "mysql",
    "mariadb-dump",
    "mariadb",
    "mysqldump.exe",
];

/// Strip a leading `pg_dump: ` style program prefix.
fn strip_program_prefix(line: &str) -> &str {
    for prefix in TOOL_PREFIXES {
        if let Some(rest) = line.strip_prefix(prefix)
            && let Some(rest) = rest.strip_prefix(": ")
        {
            return rest;
        }
    }
    line
}

/// Remove surrounding double quotes from an object name.
fn unquote(name: &str) -> String {
    let name = name.trim().trim_end_matches("...").trim();
    name.strip_prefix('"')
        .and_then(|n| n.strip_suffix('"'))
        .unwrap_or(name)
        .to_string()
}

fn is_error_detail(msg: &str) -> bool {
    let trimmed = msg.trim_start();
    [
        "DETAIL:",
        "HINT:",
        "CONTEXT:",
        "STATEMENT:",
        "QUERY:",
        "Command was:",
    ]
    .iter()
    .any(|p| trimmed.starts_with(p) || msg.contains(&format!(": {p}")))
        || (trimmed.starts_with("LINE ") && trimmed.contains(':'))
        || (!trimmed.is_empty() && trimmed.chars().all(|c| c == '^'))
        || trimmed.starts_with("detail:")
        || trimmed.starts_with("hint:")
        || trimmed.starts_with("while PROCESSING TOC")
        || trimmed.starts_with("from TOC entry")
}

/// Generic error / warning detection shared by all tools.
fn generic_level(msg: &str) -> LogLevel {
    let trimmed = msg.trim_start();
    if is_error_detail(msg) {
        return LogLevel::ErrorDetail;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("error")
        || lower.starts_with("fatal")
        || lower.starts_with("got error")
        || lower.starts_with("couldn't")
        || lower.starts_with("[error]")
        || msg.contains(": ERROR:")
        || msg.contains(": FATAL:")
        || msg.contains(": PANIC:")
        || trimmed.starts_with("PANIC:")
    {
        LogLevel::Error
    } else if lower.starts_with("warning")
        || lower.starts_with("[warning]")
        || msg.contains(": WARNING:")
    {
        LogLevel::Warning
    } else {
        LogLevel::Info
    }
}

impl ProgressParser {
    pub const fn new(tool: ToolKind) -> Self {
        Self { tool }
    }

    pub const fn tool(&self) -> ToolKind {
        self.tool
    }

    /// Classify one stderr line.
    pub fn classify_stderr(&self, line: &str) -> LineClass {
        let line = line.trim_end_matches(['\r', '\n']);
        let msg = strip_program_prefix(line);
        let level = generic_level(msg);
        if level != LogLevel::Info {
            return LineClass::level(level);
        }
        match self.tool {
            ToolKind::PgDump => classify_pg_dump(msg),
            ToolKind::PgRestore => classify_pg_restore(msg),
            ToolKind::MySqlDump => classify_mysqldump(msg),
            ToolKind::Psql | ToolKind::MySql => LineClass::phase(BackupPhase::Restoring),
        }
    }

    /// Classify one stdout line (only read for restores: psql command tags).
    pub fn classify_stdout(&self, line: &str) -> LineClass {
        let tag = line.trim();
        if self.tool == ToolKind::Psql
            && (tag.starts_with("CREATE ") || tag.starts_with("COPY "))
            && tag
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' ')
        {
            return LineClass::object(BackupPhase::Restoring, tag, true);
        }
        LineClass::phase(BackupPhase::Restoring)
    }
}

fn classify_pg_dump(msg: &str) -> LineClass {
    if let Some(rest) = msg.strip_prefix("dumping contents of table ") {
        return LineClass::object(BackupPhase::DumpingData, unquote(rest), true);
    }
    if msg.starts_with("reading ")
        || msg.starts_with("identifying ")
        || msg.starts_with("finding ")
        || msg.starts_with("flagging ")
        || msg.starts_with("last built-in OID")
    {
        return LineClass::phase(BackupPhase::ReadingCatalog);
    }
    if msg.starts_with("saving ") || msg.starts_with("dumping ") || msg.starts_with("creating ") {
        return LineClass::phase(BackupPhase::DumpingSchema);
    }
    LineClass::default()
}

fn classify_pg_restore(msg: &str) -> LineClass {
    if msg.starts_with("connecting to database") {
        return LineClass::phase(BackupPhase::Connecting);
    }
    if let Some(rest) = msg.strip_prefix("processing data for table ") {
        return LineClass::object(
            BackupPhase::Restoring,
            format!("data {}", unquote(rest)),
            true,
        );
    }
    if let Some(rest) = msg.strip_prefix("creating ") {
        let (kind, name) = rest.split_once(' ').unwrap_or((rest, ""));
        let object = if name.is_empty() {
            kind.to_string()
        } else {
            format!("{kind} {}", unquote(name))
        };
        return LineClass::object(BackupPhase::Restoring, object, true);
    }
    if let Some(rest) = msg.strip_prefix("dropping ") {
        return LineClass::object(
            BackupPhase::Restoring,
            format!("drop {}", unquote(rest)),
            false,
        );
    }
    if msg.starts_with("implied data-only restore") || msg.starts_with("executing ") {
        return LineClass::phase(BackupPhase::Restoring);
    }
    LineClass::default()
}

fn classify_mysqldump(msg: &str) -> LineClass {
    let Some(body) = msg.strip_prefix("-- ") else {
        return LineClass::default();
    };
    let body = body.trim_end();
    if body.starts_with("Connecting to") {
        return LineClass::phase(BackupPhase::Connecting);
    }
    if let Some(rest) = body.strip_prefix("Retrieving table structure for table ") {
        return LineClass::object(BackupPhase::DumpingSchema, unquote_mysql(rest), true);
    }
    if let Some(rest) = body.strip_prefix("Retrieving view structure for table ") {
        return LineClass::object(BackupPhase::DumpingSchema, unquote_mysql(rest), false);
    }
    if body.starts_with("Sending SELECT query") || body.starts_with("Retrieving rows") {
        return LineClass::phase(BackupPhase::DumpingData);
    }
    if body.starts_with("Disconnecting from") {
        return LineClass::phase(BackupPhase::Finishing);
    }
    if body.starts_with("Retrieving") || body.starts_with("Dumping") {
        return LineClass::phase(BackupPhase::DumpingSchema);
    }
    LineClass::default()
}

fn unquote_mysql(name: &str) -> String {
    let name = name.trim().trim_end_matches("...").trim();
    name.strip_prefix('`')
        .and_then(|n| n.strip_suffix('`'))
        .unwrap_or(name)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg_dump() -> ProgressParser {
        ProgressParser::new(ToolKind::PgDump)
    }

    #[test]
    fn backup_pg_dump_verbose_lines() {
        let p = pg_dump();
        assert_eq!(
            p.classify_stderr("pg_dump: last built-in OID is 16383")
                .phase,
            Some(BackupPhase::ReadingCatalog)
        );
        assert_eq!(
            p.classify_stderr("pg_dump: reading user-defined tables")
                .phase,
            Some(BackupPhase::ReadingCatalog)
        );
        assert_eq!(
            p.classify_stderr("pg_dump: saving search_path = ").phase,
            Some(BackupPhase::DumpingSchema)
        );
        let c = p.classify_stderr("pg_dump: dumping contents of table \"public.backup_items\"");
        assert_eq!(c.phase, Some(BackupPhase::DumpingData));
        assert_eq!(c.object.as_deref(), Some("public.backup_items"));
        assert!(c.object_started);
        assert_eq!(c.level, LogLevel::Info);
        // pre-PG12 unquoted form
        let c = p.classify_stderr("pg_dump: dumping contents of table public.orders");
        assert_eq!(c.object.as_deref(), Some("public.orders"));
    }

    #[test]
    fn backup_pg_dump_errors() {
        let p = pg_dump();
        let c = p.classify_stderr(
            "pg_dump: error: query failed: ERROR:  permission denied for table secrets",
        );
        assert_eq!(c.level, LogLevel::Error);
        assert_eq!(
            p.classify_stderr(
                "pg_dump: detail: Query was: LOCK TABLE public.secrets IN ACCESS SHARE MODE"
            )
            .level,
            LogLevel::ErrorDetail
        );
        assert_eq!(
            p.classify_stderr(
                "pg_dump: error: connection to server at \"127.0.0.1\", port 1 failed: Connection refused"
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("pg_dump: fatal: server version: 17.0; pg_dump version: 16.1")
                .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("pg_dump: warning: there are circular foreign-key constraints")
                .level,
            LogLevel::Warning
        );
    }

    #[test]
    fn backup_pg_restore_verbose_lines() {
        let p = ProgressParser::new(ToolKind::PgRestore);
        assert_eq!(
            p.classify_stderr("pg_restore: connecting to database for restore")
                .phase,
            Some(BackupPhase::Connecting)
        );
        let c = p.classify_stderr("pg_restore: creating TABLE \"public.backup_items\"");
        assert_eq!(c.object.as_deref(), Some("TABLE public.backup_items"));
        assert!(c.object_started);
        let c = p.classify_stderr(
            "pg_restore: creating CONSTRAINT \"public.backup_items backup_items_pkey\"",
        );
        assert_eq!(
            c.object.as_deref(),
            Some("CONSTRAINT public.backup_items backup_items_pkey")
        );
        let c = p.classify_stderr("pg_restore: processing data for table \"public.backup_items\"");
        assert_eq!(c.object.as_deref(), Some("data public.backup_items"));
        assert!(c.object_started);
        let c = p.classify_stderr("pg_restore: dropping TABLE backup_items");
        assert!(!c.object_started);
        assert_eq!(c.object.as_deref(), Some("drop TABLE backup_items"));

        assert_eq!(
            p.classify_stderr("pg_restore: while PROCESSING TOC:").level,
            LogLevel::ErrorDetail
        );
        assert_eq!(
            p.classify_stderr(
                "pg_restore: from TOC entry 215; 1259 16385 TABLE backup_items invoke"
            )
            .level,
            LogLevel::ErrorDetail
        );
        assert_eq!(
            p.classify_stderr(
                "pg_restore: error: could not execute query: ERROR:  relation \"backup_items\" already exists"
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("Command was: CREATE TABLE public.backup_items (")
                .level,
            LogLevel::ErrorDetail
        );
        assert_eq!(
            p.classify_stderr("pg_restore: warning: errors ignored on restore: 1")
                .level,
            LogLevel::Warning
        );
    }

    #[test]
    fn backup_psql_lines() {
        let p = ProgressParser::new(ToolKind::Psql);
        assert_eq!(
            p.classify_stderr("psql:<stdin>:12: ERROR:  syntax error at or near \"BOGUS\"")
                .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("LINE 1: BOGUS SQL HERE;").level,
            LogLevel::ErrorDetail
        );
        assert_eq!(p.classify_stderr("        ^").level, LogLevel::ErrorDetail);
        assert_eq!(
            p.classify_stderr("psql:<stdin>:12: STATEMENT:  BOGUS SQL HERE;")
                .level,
            LogLevel::ErrorDetail
        );
        assert_eq!(
            p.classify_stderr(
                "psql: error: connection to server at \"127.0.0.1\", port 5432 failed: FATAL:  password authentication failed for user \"x\""
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("psql:<stdin>:40: NOTICE:  table \"x\" does not exist, skipping")
                .level,
            LogLevel::Info
        );
        assert_eq!(
            p.classify_stderr("psql:<stdin>:40: WARNING:  no privileges were granted")
                .level,
            LogLevel::Warning
        );

        let c = p.classify_stdout("CREATE TABLE");
        assert!(c.object_started);
        assert_eq!(c.object.as_deref(), Some("CREATE TABLE"));
        assert!(p.classify_stdout("COPY 3").object_started);
        assert!(!p.classify_stdout("SET").object_started);
        assert!(!p.classify_stdout(" set_config ").object_started);
        assert!(!p.classify_stdout("CREATE something lower").object_started);
    }

    #[test]
    fn backup_mysqldump_verbose_lines() {
        let p = ProgressParser::new(ToolKind::MySqlDump);
        assert_eq!(
            p.classify_stderr("-- Connecting to 127.0.0.1...").phase,
            Some(BackupPhase::Connecting)
        );
        let c = p.classify_stderr("-- Retrieving table structure for table backup_items...");
        assert_eq!(c.phase, Some(BackupPhase::DumpingSchema));
        assert_eq!(c.object.as_deref(), Some("backup_items"));
        assert!(c.object_started);
        assert_eq!(
            p.classify_stderr("-- Sending SELECT query...").phase,
            Some(BackupPhase::DumpingData)
        );
        assert_eq!(
            p.classify_stderr("-- Retrieving rows...").phase,
            Some(BackupPhase::DumpingData)
        );
        let c = p.classify_stderr("-- Retrieving view structure for table v_orders...");
        assert!(!c.object_started);
        assert_eq!(
            p.classify_stderr("-- Disconnecting from 127.0.0.1...")
                .phase,
            Some(BackupPhase::Finishing)
        );
        assert_eq!(
            p.classify_stderr(
                "mysqldump: Got error: 1045: Access denied for user 'x'@'172.17.0.1' (using password: YES) when trying to connect"
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("mysqldump: Couldn't find table: \"nope\"")
                .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr(
                "mysqldump: [Warning] Using a password on the command line interface can be insecure."
            )
            .level,
            LogLevel::Warning
        );
    }

    #[test]
    fn backup_mysql_client_lines() {
        let p = ProgressParser::new(ToolKind::MySql);
        assert_eq!(
            p.classify_stderr(
                "ERROR 1064 (42000) at line 3: You have an error in your SQL syntax; check the manual"
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(
            p.classify_stderr("mysql: [Warning] Using a password on the command line")
                .level,
            LogLevel::Warning
        );
        assert_eq!(
            p.classify_stderr(
                "ERROR 2003 (HY000): Can't connect to MySQL server on '127.0.0.1:1' (111)"
            )
            .level,
            LogLevel::Error
        );
        assert_eq!(p.classify_stderr("some chatter").level, LogLevel::Info);
    }
}
