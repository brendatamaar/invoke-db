//! Pure command builder for the backup / restore client tools.
//!
//! Security invariant: the password is NEVER placed in `args`.
//! * Postgres tools: `PGPASSWORD` environment variable (marked secret).
//! * MySQL tools: a `[client]` option file written with mode 0600 under
//!   `std::env::temp_dir()` right before spawn ([`MysqlDefaultsFile`]); the
//!   runner prepends `--defaults-extra-file=<path>` (which must be the first
//!   argument) and deletes the file when the process exits. `MYSQL_PWD` is
//!   deprecated since MySQL 8.0 and visible in `/proc/<pid>/environ` to the
//!   same user, so the option file is preferred.
//!
//! Every value-carrying option is emitted in the single-token `--opt=value`
//! form so values starting with `-` are never parsed as options.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::driver::{DbEngine, SslMode};

use super::{
    BackupContent, BackupError, BackupRequest, ClientFlavor, ConnectionTarget, PgDumpFormat,
    RestoreRequest, TableRef, ToolKind,
};

/// Application name reported by the Postgres tools (`PGAPPNAME`).
pub const PG_APPLICATION_NAME: &str = "invoke-db-backup";

/// One environment variable for the child process.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
    /// Redacted in `Debug` and in [`ToolCommand::display_command`].
    pub secret: bool,
}

impl EnvVar {
    fn plain(name: &str, value: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            value: value.into(),
            secret: false,
        }
    }

    fn secret(name: &str, value: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            value: value.into(),
            secret: true,
        }
    }
}

impl fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value: &str = if self.secret {
            "[REDACTED]"
        } else {
            &self.value
        };
        write!(f, "{}={value:?}", self.name)
    }
}

/// Contents of a MySQL `--defaults-extra-file` carrying the password.
#[derive(Clone, PartialEq, Eq)]
pub struct MysqlDefaultsFile {
    pub contents: String,
}

impl MysqlDefaultsFile {
    /// `[client]` section with a double-quoted, escaped password.
    pub fn for_password(password: &str) -> Self {
        let mut escaped = String::with_capacity(password.len() + 2);
        for ch in password.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                other => escaped.push(other),
            }
        }
        Self {
            contents: format!("[client]\npassword=\"{escaped}\"\n"),
        }
    }
}

impl fmt::Debug for MysqlDefaultsFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MysqlDefaultsFile([REDACTED])")
    }
}

/// Where the child's stdin comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinPlan {
    Null,
    /// Stream this file into stdin (restore), counting bytes.
    File(PathBuf),
}

/// Where the child's stdout goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdoutPlan {
    /// Stream into this file (backup). The runner writes `<path>.partial` and
    /// renames it on success; the partial file is deleted on failure / cancel.
    File(PathBuf),
    /// Read line by line into the log (restore: psql command tags).
    Log,
}

/// Fully described process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCommand {
    pub tool: ToolKind,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<EnvVar>,
    pub defaults_file: Option<MysqlDefaultsFile>,
    pub stdin: StdinPlan,
    pub stdout: StdoutPlan,
}

impl ToolCommand {
    pub fn env_value(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.value.as_str())
    }

    pub fn has_arg(&self, arg: &str) -> bool {
        self.args.iter().any(|a| a == arg)
    }

    /// Human readable command line for the log (no secrets; redirections shown).
    pub fn display_command(&self) -> String {
        let mut out = display_quote(&self.program.display().to_string());
        if self.defaults_file.is_some() {
            out.push_str(" --defaults-extra-file=<temp 0600>");
        }
        for arg in &self.args {
            out.push(' ');
            out.push_str(&display_quote(arg));
        }
        if let StdinPlan::File(p) = &self.stdin {
            out.push_str(" < ");
            out.push_str(&display_quote(&p.display().to_string()));
        }
        if let StdoutPlan::File(p) = &self.stdout {
            out.push_str(" > ");
            out.push_str(&display_quote(&p.display().to_string()));
        }
        out
    }
}

fn display_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | '.' | '/' | ':' | ',' | '\\')
        });
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// `PGSSLMODE` value.
pub const fn pg_ssl_mode_value(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

/// MySQL `--ssl-mode` value.
pub const fn mysql_ssl_mode_value(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "DISABLED",
        SslMode::Prefer => "PREFERRED",
        SslMode::Require => "REQUIRED",
        SslMode::VerifyCa => "VERIFY_CA",
        SslMode::VerifyFull => "VERIFY_IDENTITY",
    }
}

/// Quote an identifier as an exact-match psql pattern (`"name"`, `""` escapes),
/// so `*`, `?`, `.` and upper case lose their pattern meaning.
pub fn quote_pg_pattern(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn pg_table_pattern(table: &TableRef) -> String {
    match &table.schema {
        Some(schema) => format!(
            "{}.{}",
            quote_pg_pattern(schema),
            quote_pg_pattern(&table.name)
        ),
        None => quote_pg_pattern(&table.name),
    }
}

/// `--dbname` value: plain name, or a `dbname='…'` conninfo when the name
/// would otherwise be interpreted as a connection string.
fn pg_dbname_arg(database: &str) -> String {
    let lower = database.to_ascii_lowercase();
    let needs_conninfo = database.contains('=')
        || lower.starts_with("postgresql://")
        || lower.starts_with("postgres://");
    if needs_conninfo {
        let escaped = database.replace('\\', "\\\\").replace('\'', "\\'");
        format!("--dbname=dbname='{escaped}'")
    } else {
        format!("--dbname={database}")
    }
}

fn validate_target(target: &ConnectionTarget, expected: DbEngine) -> Result<(), BackupError> {
    if target.engine != expected {
        return Err(BackupError::InvalidRequest(format!(
            "tool for {expected:?} used with a {:?} target",
            target.engine
        )));
    }
    if target.host.trim().is_empty() {
        return Err(BackupError::InvalidRequest("host is empty".into()));
    }
    if target.database.trim().is_empty() {
        return Err(BackupError::InvalidRequest("database name is empty".into()));
    }
    Ok(())
}

fn pg_common(target: &ConnectionTarget, args: &mut Vec<String>, env: &mut Vec<EnvVar>) {
    args.push(format!("--host={}", target.host));
    args.push(format!("--port={}", target.port));
    if !target.username.is_empty() {
        args.push(format!("--username={}", target.username));
    }
    args.push("--no-password".into());
    args.push(pg_dbname_arg(&target.database));

    if let Some(pw) = &target.password {
        env.push(EnvVar::secret("PGPASSWORD", pw.clone()));
    }
    env.push(EnvVar::plain(
        "PGSSLMODE",
        pg_ssl_mode_value(target.ssl_mode),
    ));
    if let Some(secs) = target.connect_timeout_secs {
        // libpq treats 1 as 2; anything ≥ 2 is honoured.
        env.push(EnvVar::plain("PGCONNECT_TIMEOUT", secs.max(2).to_string()));
    }
    env.push(EnvVar::plain("PGAPPNAME", PG_APPLICATION_NAME));
    // English messages keep the stderr parsers reliable.
    env.push(EnvVar::plain("LC_MESSAGES", "C"));
}

fn mysql_common(
    tool: ToolKind,
    target: &ConnectionTarget,
    flavor: ClientFlavor,
    args: &mut Vec<String>,
) -> Option<MysqlDefaultsFile> {
    args.push(format!("--host={}", target.host));
    args.push(format!("--port={}", target.port));
    if !target.username.is_empty() {
        args.push(format!("--user={}", target.username));
    }
    args.push("--protocol=TCP".into());
    args.push("--default-character-set=utf8mb4".into());
    match flavor {
        ClientFlavor::MariaDb => match target.ssl_mode {
            SslMode::Disable => args.push("--skip-ssl".into()),
            SslMode::Prefer => {}
            SslMode::Require => args.push("--ssl".into()),
            SslMode::VerifyCa | SslMode::VerifyFull => {
                args.push("--ssl".into());
                args.push("--ssl-verify-server-cert".into());
            }
        },
        _ => args.push(format!(
            "--ssl-mode={}",
            mysql_ssl_mode_value(target.ssl_mode)
        )),
    }
    // Only the `mysql` client knows --connect-timeout (mysqldump rejects it).
    if tool == ToolKind::MySql
        && let Some(secs) = target.connect_timeout_secs
    {
        args.push(format!("--connect-timeout={}", secs.max(1)));
    }
    target
        .password
        .as_deref()
        .map(MysqlDefaultsFile::for_password)
}

fn reject_leading_dash(what: &str, value: &str) -> Result<(), BackupError> {
    if value.starts_with('-') {
        Err(BackupError::InvalidRequest(format!(
            "{what} `{value}` starts with '-' and cannot be passed to mysqldump"
        )))
    } else {
        Ok(())
    }
}

/// Build the `pg_dump` / `mysqldump` invocation for `request`.
pub fn build_backup_command(
    request: &BackupRequest,
    program: &Path,
    flavor: ClientFlavor,
) -> Result<ToolCommand, BackupError> {
    let tool = ToolKind::for_backup(request.target.engine)?;
    validate_target(&request.target, tool.engine())?;
    if request.output_path.as_os_str().is_empty() {
        return Err(BackupError::InvalidRequest("output path is empty".into()));
    }
    let opts = &request.options;
    let target = &request.target;
    let mut args = Vec::new();
    let mut env = Vec::new();
    let mut defaults_file = None;

    match tool {
        ToolKind::PgDump => {
            pg_common(target, &mut args, &mut env);
            args.push(
                match opts.pg_format {
                    PgDumpFormat::Plain => "--format=plain",
                    PgDumpFormat::Custom => "--format=custom",
                }
                .into(),
            );
            args.push("--verbose".into());
            match opts.content {
                BackupContent::SchemaAndData => {}
                BackupContent::SchemaOnly => args.push("--schema-only".into()),
                BackupContent::DataOnly => args.push("--data-only".into()),
            }
            if opts.pg_no_owner {
                args.push("--no-owner".into());
            }
            if opts.pg_no_privileges {
                args.push("--no-privileges".into());
            }
            for s in non_empty(&opts.include_schemas) {
                args.push(format!("--schema={}", quote_pg_pattern(s)));
            }
            for s in non_empty(&opts.exclude_schemas) {
                args.push(format!("--exclude-schema={}", quote_pg_pattern(s)));
            }
            for t in opts.include_tables.iter().filter(|t| !t.name.is_empty()) {
                args.push(format!("--table={}", pg_table_pattern(t)));
            }
            for t in opts.exclude_tables.iter().filter(|t| !t.name.is_empty()) {
                args.push(format!("--exclude-table={}", pg_table_pattern(t)));
            }
        }
        ToolKind::MySqlDump => {
            defaults_file = mysql_common(tool, target, flavor, &mut args);
            args.push("--verbose".into());
            args.push("--hex-blob".into());
            if flavor != ClientFlavor::MariaDb {
                args.push("--set-gtid-purged=OFF".into());
            }
            match opts.content {
                BackupContent::SchemaAndData => {}
                BackupContent::SchemaOnly => args.push("--no-data".into()),
                BackupContent::DataOnly => args.push("--no-create-info".into()),
            }
            if opts.mysql_single_transaction {
                args.push("--single-transaction".into());
            }
            if opts.mysql_routines {
                args.push("--routines".into());
            }
            args.push(
                if opts.mysql_triggers {
                    "--triggers"
                } else {
                    "--skip-triggers"
                }
                .into(),
            );
            if opts.mysql_events {
                args.push("--events".into());
            }
            if opts.mysql_no_tablespaces {
                args.push("--no-tablespaces".into());
            }
            for t in opts.exclude_tables.iter().filter(|t| !t.name.is_empty()) {
                args.push(format!("--ignore-table={}.{}", target.database, t.name));
            }
            reject_leading_dash("database", &target.database)?;
            args.push(target.database.clone());
            for t in opts.include_tables.iter().filter(|t| !t.name.is_empty()) {
                reject_leading_dash("table", &t.name)?;
                args.push(t.name.clone());
            }
        }
        _ => unreachable!("for_backup only yields dump tools"),
    }

    Ok(ToolCommand {
        tool,
        program: program.to_path_buf(),
        args,
        env,
        defaults_file,
        stdin: StdinPlan::Null,
        stdout: StdoutPlan::File(request.output_path.clone()),
    })
}

/// Build the `psql` / `pg_restore` / `mysql` invocation for `request`.
pub fn build_restore_command(
    request: &RestoreRequest,
    program: &Path,
    flavor: ClientFlavor,
) -> Result<ToolCommand, BackupError> {
    let opts = &request.options;
    let tool = ToolKind::for_restore(request.target.engine, opts.pg_format)?;
    validate_target(&request.target, tool.engine())?;
    if request.input_path.as_os_str().is_empty() {
        return Err(BackupError::InvalidRequest("input path is empty".into()));
    }
    let target = &request.target;
    let mut args = Vec::new();
    let mut env = Vec::new();
    let mut defaults_file = None;
    let mut stdout = StdoutPlan::Log;

    match tool {
        ToolKind::Psql => {
            pg_common(target, &mut args, &mut env);
            args.push("--no-psqlrc".into());
            args.push("--echo-errors".into());
            args.push(format!(
                "--set=ON_ERROR_STOP={}",
                if opts.stop_on_error { 1 } else { 0 }
            ));
            if opts.single_transaction {
                args.push("--single-transaction".into());
            }
        }
        ToolKind::PgRestore => {
            pg_common(target, &mut args, &mut env);
            args.push("--format=custom".into());
            args.push("--verbose".into());
            if opts.stop_on_error {
                args.push("--exit-on-error".into());
            }
            if opts.single_transaction {
                args.push("--single-transaction".into());
            }
            if opts.pg_clean {
                args.push("--clean".into());
                if opts.pg_if_exists {
                    args.push("--if-exists".into());
                }
            }
            if opts.pg_no_owner {
                args.push("--no-owner".into());
            }
            if opts.pg_no_privileges {
                args.push("--no-privileges".into());
            }
        }
        ToolKind::MySql => {
            defaults_file = mysql_common(tool, target, flavor, &mut args);
            args.push(format!("--database={}", target.database));
            if !opts.stop_on_error {
                args.push("--force".into());
            }
            // mysql prints nothing useful on stdout in batch mode; still drain it.
            stdout = StdoutPlan::Log;
        }
        _ => unreachable!("for_restore only yields restore tools"),
    }

    Ok(ToolCommand {
        tool,
        program: program.to_path_buf(),
        args,
        env,
        defaults_file,
        stdin: StdinPlan::File(request.input_path.clone()),
        stdout,
    })
}

fn non_empty(items: &[String]) -> impl Iterator<Item = &String> {
    items.iter().filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::super::{BackupOptions, RestoreOptions};
    use super::*;

    const PW: &str = "pa ss\"wo\\rd-$(rm -rf)";

    fn target(engine: DbEngine) -> ConnectionTarget {
        ConnectionTarget {
            engine,
            host: "127.0.0.1".into(),
            port: 15432,
            database: "shop".into(),
            username: "alice".into(),
            password: Some(PW.into()),
            ssl_mode: SslMode::VerifyFull,
            connect_timeout_secs: Some(1),
        }
    }

    fn backup(engine: DbEngine, options: BackupOptions) -> BackupRequest {
        BackupRequest {
            target: target(engine),
            options,
            output_path: PathBuf::from("/tmp/out.sql"),
            expected_objects: None,
            estimated_bytes: None,
        }
    }

    fn restore(engine: DbEngine, options: RestoreOptions) -> RestoreRequest {
        RestoreRequest {
            target: target(engine),
            input_path: PathBuf::from("/tmp/in.sql"),
            options,
            expected_objects: None,
        }
    }

    fn assert_no_password(cmd: &ToolCommand) {
        for a in &cmd.args {
            assert!(!a.contains("pa ss"), "password leaked into arg {a}");
            assert!(!a.starts_with("--password"), "{a}");
            assert_ne!(a, "-p");
        }
        assert!(!cmd.display_command().contains("pa ss"));
        assert!(!format!("{cmd:?}").contains("pa ss"));
    }

    #[test]
    fn backup_pg_dump_plain_defaults() {
        let cmd = build_backup_command(
            &backup(DbEngine::Postgres, BackupOptions::default()),
            Path::new("/usr/bin/pg_dump"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert_no_password(&cmd);
        assert_eq!(cmd.tool, ToolKind::PgDump);
        assert_eq!(
            cmd.args,
            vec![
                "--host=127.0.0.1",
                "--port=15432",
                "--username=alice",
                "--no-password",
                "--dbname=shop",
                "--format=plain",
                "--verbose",
            ]
        );
        assert_eq!(cmd.env_value("PGPASSWORD"), Some(PW));
        assert_eq!(cmd.env_value("PGSSLMODE"), Some("verify-full"));
        assert_eq!(cmd.env_value("PGCONNECT_TIMEOUT"), Some("2"));
        assert_eq!(cmd.env_value("PGAPPNAME"), Some(PG_APPLICATION_NAME));
        assert_eq!(cmd.defaults_file, None);
        assert_eq!(cmd.stdin, StdinPlan::Null);
        assert_eq!(cmd.stdout, StdoutPlan::File(PathBuf::from("/tmp/out.sql")));
    }

    #[test]
    fn backup_pg_dump_options_and_odd_name_quoting() {
        let opts = BackupOptions {
            content: BackupContent::SchemaOnly,
            pg_format: PgDumpFormat::Custom,
            pg_no_owner: true,
            pg_no_privileges: true,
            include_schemas: vec!["App\"Data".into(), " ".into()],
            exclude_schemas: vec!["audit*".into()],
            include_tables: vec![
                TableRef::qualified("public", "Order Items"),
                TableRef::new("x.y"),
            ],
            exclude_tables: vec![TableRef::new("-tmp")],
            ..BackupOptions::default()
        };
        let mut req = backup(DbEngine::Postgres, opts);
        req.target.database = "weird=db".into();
        let cmd = build_backup_command(&req, Path::new("pg_dump"), ClientFlavor::Postgres).unwrap();
        assert_no_password(&cmd);
        for expected in [
            "--format=custom",
            "--schema-only",
            "--no-owner",
            "--no-privileges",
            "--schema=\"App\"\"Data\"",
            "--exclude-schema=\"audit*\"",
            "--table=\"public\".\"Order Items\"",
            "--table=\"x.y\"",
            "--exclude-table=\"-tmp\"",
            "--dbname=dbname='weird=db'",
        ] {
            assert!(cmd.has_arg(expected), "missing {expected}: {:?}", cmd.args);
        }
        assert_eq!(
            cmd.args
                .iter()
                .filter(|a| a.starts_with("--schema="))
                .count(),
            1,
            "blank schema filtered"
        );

        let data_only = BackupOptions {
            content: BackupContent::DataOnly,
            ..BackupOptions::default()
        };
        let cmd = build_backup_command(
            &backup(DbEngine::Postgres, data_only),
            Path::new("pg_dump"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert!(cmd.has_arg("--data-only"));
        assert!(!cmd.has_arg("--schema-only"));
    }

    #[test]
    fn backup_pg_dbname_uri_is_wrapped_and_quotes_escaped() {
        assert_eq!(pg_dbname_arg("plain"), "--dbname=plain");
        assert_eq!(
            pg_dbname_arg("postgres://evil"),
            "--dbname=dbname='postgres://evil'"
        );
        assert_eq!(pg_dbname_arg("a='b"), "--dbname=dbname='a=\\'b'");
    }

    #[test]
    fn backup_mysqldump_defaults_and_options() {
        let cmd = build_backup_command(
            &backup(DbEngine::MySql, BackupOptions::default()),
            Path::new("mysqldump"),
            ClientFlavor::MySql,
        )
        .unwrap();
        assert_no_password(&cmd);
        assert_eq!(
            cmd.args,
            vec![
                "--host=127.0.0.1",
                "--port=15432",
                "--user=alice",
                "--protocol=TCP",
                "--default-character-set=utf8mb4",
                "--ssl-mode=VERIFY_IDENTITY",
                "--verbose",
                "--hex-blob",
                "--set-gtid-purged=OFF",
                "--single-transaction",
                "--routines",
                "--triggers",
                "--no-tablespaces",
                "shop",
            ]
        );
        assert!(cmd.env.is_empty());
        let file = cmd.defaults_file.expect("password goes to defaults file");
        assert_eq!(
            file.contents,
            "[client]\npassword=\"pa ss\\\"wo\\\\rd-$(rm -rf)\"\n"
        );

        let opts = BackupOptions {
            content: BackupContent::DataOnly,
            mysql_single_transaction: false,
            mysql_routines: false,
            mysql_triggers: false,
            mysql_events: true,
            mysql_no_tablespaces: false,
            include_tables: vec![TableRef::new("order items"), TableRef::new("`x`")],
            exclude_tables: vec![TableRef::new("logs")],
            ..BackupOptions::default()
        };
        let mut req = backup(DbEngine::MySql, opts);
        req.target.ssl_mode = SslMode::Disable;
        req.target.password = None;
        let cmd = build_backup_command(&req, Path::new("mysqldump"), ClientFlavor::MySql).unwrap();
        assert!(cmd.defaults_file.is_none());
        for expected in [
            "--no-create-info",
            "--skip-triggers",
            "--events",
            "--ssl-mode=DISABLED",
            "--ignore-table=shop.logs",
        ] {
            assert!(cmd.has_arg(expected), "missing {expected}");
        }
        for absent in [
            "--single-transaction",
            "--routines",
            "--no-tablespaces",
            "--triggers",
        ] {
            assert!(!cmd.has_arg(absent), "unexpected {absent}");
        }
        let n = cmd.args.len();
        assert_eq!(&cmd.args[n - 3..], ["shop", "order items", "`x`"]);
    }

    #[test]
    fn backup_mysqldump_rejects_dash_names_and_mariadb_ssl() {
        let mut req = backup(DbEngine::MySql, BackupOptions::default());
        req.target.database = "-evil".into();
        assert!(matches!(
            build_backup_command(&req, Path::new("mysqldump"), ClientFlavor::MySql),
            Err(BackupError::InvalidRequest(_))
        ));

        let req = backup(DbEngine::MySql, BackupOptions::default());
        let cmd =
            build_backup_command(&req, Path::new("mariadb-dump"), ClientFlavor::MariaDb).unwrap();
        assert!(cmd.has_arg("--ssl"));
        assert!(cmd.has_arg("--ssl-verify-server-cert"));
        assert!(!cmd.args.iter().any(|a| a.starts_with("--ssl-mode")));
        assert!(!cmd.has_arg("--set-gtid-purged=OFF"));
    }

    #[test]
    fn backup_rejects_bad_requests() {
        let mut req = backup(DbEngine::Postgres, BackupOptions::default());
        req.target.database = " ".into();
        assert!(build_backup_command(&req, Path::new("pg_dump"), ClientFlavor::Postgres).is_err());
        let mut req = backup(DbEngine::Postgres, BackupOptions::default());
        req.output_path = PathBuf::new();
        assert!(build_backup_command(&req, Path::new("pg_dump"), ClientFlavor::Postgres).is_err());
        let req = backup(DbEngine::Sqlite, BackupOptions::default());
        assert!(matches!(
            build_backup_command(&req, Path::new("x"), ClientFlavor::Unknown),
            Err(BackupError::UnsupportedEngine(_))
        ));
    }

    #[test]
    fn backup_restore_psql_plain() {
        let cmd = build_restore_command(
            &restore(DbEngine::Postgres, RestoreOptions::default()),
            Path::new("psql"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert_no_password(&cmd);
        assert_eq!(cmd.tool, ToolKind::Psql);
        assert!(cmd.has_arg("--set=ON_ERROR_STOP=1"));
        assert!(cmd.has_arg("--no-psqlrc"));
        assert!(!cmd.has_arg("--single-transaction"));
        assert_eq!(cmd.stdin, StdinPlan::File(PathBuf::from("/tmp/in.sql")));
        assert_eq!(cmd.stdout, StdoutPlan::Log);
        assert_eq!(cmd.env_value("PGPASSWORD"), Some(PW));

        let opts = RestoreOptions {
            stop_on_error: false,
            single_transaction: true,
            ..RestoreOptions::default()
        };
        let cmd = build_restore_command(
            &restore(DbEngine::Postgres, opts),
            Path::new("psql"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert!(cmd.has_arg("--set=ON_ERROR_STOP=0"));
        assert!(cmd.has_arg("--single-transaction"));
    }

    #[test]
    fn backup_restore_pg_restore_custom() {
        let opts = RestoreOptions {
            pg_format: PgDumpFormat::Custom,
            pg_clean: true,
            pg_if_exists: true,
            pg_no_owner: true,
            pg_no_privileges: true,
            ..RestoreOptions::default()
        };
        let cmd = build_restore_command(
            &restore(DbEngine::Postgres, opts.clone()),
            Path::new("pg_restore"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert_no_password(&cmd);
        assert_eq!(cmd.tool, ToolKind::PgRestore);
        for expected in [
            "--format=custom",
            "--verbose",
            "--exit-on-error",
            "--clean",
            "--if-exists",
            "--no-owner",
            "--no-privileges",
            "--dbname=shop",
        ] {
            assert!(cmd.has_arg(expected), "missing {expected}");
        }
        let no_clean = RestoreOptions {
            pg_clean: false,
            stop_on_error: false,
            ..opts
        };
        let cmd = build_restore_command(
            &restore(DbEngine::Postgres, no_clean),
            Path::new("pg_restore"),
            ClientFlavor::Postgres,
        )
        .unwrap();
        assert!(!cmd.has_arg("--clean"));
        assert!(!cmd.has_arg("--if-exists"), "--if-exists requires --clean");
        assert!(!cmd.has_arg("--exit-on-error"));
    }

    #[test]
    fn backup_restore_mysql_client() {
        let cmd = build_restore_command(
            &restore(DbEngine::MySql, RestoreOptions::default()),
            Path::new("mysql"),
            ClientFlavor::MySql,
        )
        .unwrap();
        assert_no_password(&cmd);
        assert_eq!(cmd.tool, ToolKind::MySql);
        assert!(cmd.has_arg("--database=shop"));
        assert!(cmd.has_arg("--connect-timeout=1"));
        assert!(!cmd.has_arg("--force"));
        assert!(cmd.defaults_file.is_some());
        assert_eq!(cmd.stdin, StdinPlan::File(PathBuf::from("/tmp/in.sql")));

        let opts = RestoreOptions {
            stop_on_error: false,
            ..RestoreOptions::default()
        };
        let cmd = build_restore_command(
            &restore(DbEngine::MySql, opts),
            Path::new("mysql"),
            ClientFlavor::MySql,
        )
        .unwrap();
        assert!(cmd.has_arg("--force"));
    }

    #[test]
    fn backup_ssl_mode_mapping_is_total() {
        let modes = [
            (SslMode::Disable, "disable", "DISABLED"),
            (SslMode::Prefer, "prefer", "PREFERRED"),
            (SslMode::Require, "require", "REQUIRED"),
            (SslMode::VerifyCa, "verify-ca", "VERIFY_CA"),
            (SslMode::VerifyFull, "verify-full", "VERIFY_IDENTITY"),
        ];
        for (mode, pg, my) in modes {
            assert_eq!(pg_ssl_mode_value(mode), pg);
            assert_eq!(mysql_ssl_mode_value(mode), my);
        }
    }

    #[test]
    fn backup_display_command_quotes_and_redirects() {
        let mut req = backup(DbEngine::MySql, BackupOptions::default());
        req.output_path = PathBuf::from("/tmp/my dump.sql");
        let cmd = build_backup_command(&req, Path::new("mysqldump"), ClientFlavor::MySql).unwrap();
        let shown = cmd.display_command();
        assert!(
            shown.starts_with("mysqldump --defaults-extra-file=<temp 0600> --host=127.0.0.1"),
            "{shown}"
        );
        assert!(shown.ends_with(" > '/tmp/my dump.sql'"), "{shown}");
        assert_eq!(display_quote("it's"), "'it'\\''s'");
    }
}
