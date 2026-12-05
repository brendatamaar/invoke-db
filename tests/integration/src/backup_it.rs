//! Phase 8 live backup / restore tests (`backup_it`).
//!
//! Gated on `DATABASE_URL` / `MYSQL_URL` plus the tool overrides
//! `IDB_PG_DUMP`, `IDB_PG_RESTORE`, `IDB_PSQL`, `IDB_MYSQLDUMP`, `IDB_MYSQL`
//! (see `target/it-env.sh`; on the VPS they are shims running the real client
//! tools in throw-away containers that only see `$TMPDIR`). Every file lives
//! under `std::env::temp_dir()`; tables are prefixed `backup_` and dropped.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use db_core::backup::{
    BackupEvent, BackupJob, BackupOptions, BackupOutcome, BackupPhase, BackupReport, BackupRequest,
    CancelToken, ClientFlavor, ConnectionTarget, PgDumpFormat, RestoreOptions, RestoreRequest,
    TableRef, ToolKind, detect_pg_dump_format, discover_tool, probe_tool_version, run_job,
    version_warning,
};
use db_core::driver::{
    ConnectionConfig, Credentials, DbDriver, MetadataSession, SslMode, TextQueryOptions,
};

fn suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}",
        (nanos ^ u128::from(std::process::id())) & 0xff_ffff_ffff
    )
}

fn live(url_var: &str, tools: &[ToolKind], test: &str) -> Option<String> {
    let url = std::env::var(url_var).ok().filter(|v| !v.trim().is_empty());
    let Some(url) = url else {
        eprintln!("[integration::backup_it] skipping {test}: {url_var} not set");
        return None;
    };
    for kind in tools {
        if std::env::var_os(kind.env_var()).is_none_or(|v| v.is_empty()) {
            eprintln!(
                "[integration::backup_it] skipping {test}: {} not set",
                kind.env_var()
            );
            return None;
        }
    }
    Some(url)
}

/// Discover (via the `IDB_*` env override) and probe a tool.
fn tool(kind: ToolKind) -> (PathBuf, ClientFlavor) {
    let found = discover_tool(kind, None).unwrap_or_else(|e| panic!("discover {kind}: {e}"));
    let version =
        probe_tool_version(&found.path).unwrap_or_else(|e| panic!("probe {kind} version: {e}"));
    eprintln!(
        "[backup_it] {kind} = {} ({}) → {}",
        found.path.display(),
        found.source.label(),
        version.raw
    );
    (found.path, version.flavor)
}

fn target(cfg: &ConnectionConfig, creds: &Credentials) -> ConnectionTarget {
    let mut t = ConnectionTarget::from_config(cfg, creds).unwrap();
    // The it containers have no TLS.
    t.ssl_mode = SslMode::Disable;
    t
}

fn temp_file(name: &str) -> PathBuf {
    std::env::temp_dir().join(name)
}

struct RemoveOnDrop(Vec<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_file(db_core::backup::runner::partial_path(p));
        }
    }
}

async fn run(
    job: BackupJob,
    program: PathBuf,
    flavor: ClientFlavor,
    cancel: CancelToken,
    cancel_when: Option<fn(&BackupEvent) -> bool>,
) -> (BackupReport, Vec<BackupEvent>) {
    tokio::task::spawn_blocking(move || {
        let mut events = Vec::new();
        let trigger = cancel.clone();
        let report = run_job(&job, &program, flavor, &cancel, |e| {
            if let Some(pred) = cancel_when
                && pred(&e)
                && !trigger.is_cancelled()
            {
                // give the tool a moment to block, then cancel from another thread
                let t = trigger.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    t.cancel();
                });
            }
            events.push(e);
        })
        .unwrap_or_else(|e| panic!("run_job: {e}"));
        (report, events)
    })
    .await
    .unwrap()
}

fn dump_log(label: &str, report: &BackupReport) {
    eprintln!(
        "[backup_it:{label}] {:?} exit={:?} bytes={} objects={} in {:?}",
        report.outcome, report.exit_code, report.bytes, report.objects_done, report.duration
    );
    for l in report.log.iter().take(80) {
        eprintln!("    {:?}/{:?} {}", l.stream, l.level, l.text);
    }
    if !report.errors.is_empty() {
        eprintln!("  errors: {:#?}", report.errors);
    }
}

async fn exec(meta: &mut dyn MetadataSession, sql: &str) {
    meta.query_text(sql, TextQueryOptions::default())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn scalar(meta: &mut dyn MetadataSession, sql: &str) -> String {
    let r = meta
        .query_text(sql, TextQueryOptions::default())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    r.rows
        .last()
        .and_then(|row| row[0].clone())
        .unwrap_or_default()
}

// --- Postgres -----------------------------------------------------------------

const PG_SEED: &str = r#"
INSERT INTO {t} (name, amount, note)
SELECT 'row ' || g, g * 1.25, CASE WHEN g % 7 = 0 THEN NULL ELSE 'note ' || g END
FROM generate_series(1, 500) g;
INSERT INTO {t} (name, amount, note) VALUES
  ('O''Brien "quoted" \back', 9.99, E'multi\nline\ttab'),
  ('café ☕ 日本', 0, '');
"#;

fn pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn pg_checksum(meta: &mut dyn MetadataSession, t: &str) -> String {
    scalar(
        meta,
        &format!(
            "SELECT count(*)::text || ':' || md5(string_agg(id || '|' || name || '|' || amount || '|' \
             || coalesce(note, '<null>'), ',' ORDER BY id)) FROM {t}"
        ),
    )
    .await
}

async fn pg_create(meta: &mut dyn MetadataSession, t: &str) -> String {
    exec(meta, &format!("DROP TABLE IF EXISTS {t}")).await;
    exec(
        meta,
        &format!(
            "CREATE TABLE {t} (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
             name text NOT NULL, amount numeric(10,2), note text)"
        ),
    )
    .await;
    exec(meta, &PG_SEED.replace("{t}", t)).await;
    let sum = pg_checksum(meta, t).await;
    assert!(sum.starts_with("502:"), "{sum}");
    sum
}

async fn pg_session(url: &str) -> (ConnectionConfig, Credentials, Box<dyn MetadataSession>) {
    let (cfg, creds) = db_pg::connection_config_from_url(url).unwrap();
    let meta = db_pg::PgDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    (cfg, creds, meta)
}

#[tokio::test]
async fn backup_pg_plain_roundtrip_via_psql() {
    let tools = [ToolKind::PgDump, ToolKind::Psql];
    let Some(url) = live("DATABASE_URL", &tools, "pg plain") else {
        return;
    };
    let (cfg, creds, mut meta) = pg_session(&url).await;
    let m = meta.as_mut();
    let sfx = suffix();
    let table_name = format!("backup_Odd Name_{sfx}");
    let t = format!("public.{}", pg_ident(&table_name));
    let before = pg_create(m, &t).await;

    let (dump, dump_flavor) = tool(ToolKind::PgDump);
    let server = scalar(m, "SHOW server_version").await;
    let client = probe_tool_version(&dump).unwrap();
    assert_eq!(version_warning(ToolKind::PgDump, &client, &server), None);

    let file = temp_file(&format!("idb-backup-it-pg-{sfx}.sql"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    let request = BackupRequest {
        target: target(&cfg, &creds),
        options: BackupOptions {
            include_tables: vec![TableRef::qualified("public", &table_name)],
            pg_no_owner: true,
            ..BackupOptions::default()
        },
        output_path: file.clone(),
        expected_objects: Some(1),
        estimated_bytes: None,
    };
    let (report, events) = run(
        BackupJob::Backup(request),
        dump,
        dump_flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("pg plain dump", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert_eq!(report.output_path.as_deref(), Some(file.as_path()));
    assert_eq!(report.objects_done, 1);
    let sql = std::fs::read_to_string(&file).unwrap();
    assert_eq!(report.bytes, sql.len() as u64);
    assert!(
        sql.contains("CREATE TABLE public.\"backup_Odd Name_"),
        "dump lacks table"
    );
    assert!(sql.contains("COPY public.\"backup_Odd Name_"));
    assert!(!sql.contains("OWNER TO"), "--no-owner");
    assert_eq!(detect_pg_dump_format(&file).unwrap(), PgDumpFormat::Plain);
    assert!(events.iter().any(|e| matches!(
        e,
        BackupEvent::Progress(p) if p.phase == BackupPhase::DumpingData
            && p.current_object.as_deref().is_some_and(|o| o.contains(&table_name))
    )));

    exec(m, &format!("DROP TABLE {t}")).await;

    let (psql, psql_flavor) = tool(ToolKind::Psql);
    let restore = RestoreRequest {
        target: target(&cfg, &creds),
        input_path: file.clone(),
        options: RestoreOptions::default(),
        expected_objects: None,
    };
    let (report, _) = run(
        BackupJob::Restore(restore),
        psql,
        psql_flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("pg plain restore", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert_eq!(report.bytes, sql.len() as u64);
    assert!(report.objects_done >= 2, "CREATE TABLE + COPY tags");
    assert!(report.log.iter().any(|l| l.text == "COPY 502"));

    assert_eq!(pg_checksum(m, &t).await, before);
    exec(m, &format!("DROP TABLE IF EXISTS {t}")).await;
}

#[tokio::test]
async fn backup_pg_custom_format_via_pg_restore_clean() {
    let tools = [ToolKind::PgDump, ToolKind::PgRestore];
    let Some(url) = live("DATABASE_URL", &tools, "pg custom") else {
        return;
    };
    let (cfg, creds, mut meta) = pg_session(&url).await;
    let m = meta.as_mut();
    let sfx = suffix();
    let table_name = format!("backup_custom_{sfx}");
    let t = format!("public.{table_name}");
    let before = pg_create(m, &t).await;

    let (dump, flavor) = tool(ToolKind::PgDump);
    let file = temp_file(&format!("idb-backup-it-pg-{sfx}.dump"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    let request = BackupRequest {
        target: target(&cfg, &creds),
        options: BackupOptions {
            pg_format: PgDumpFormat::Custom,
            include_tables: vec![TableRef::qualified("public", &table_name)],
            ..BackupOptions::default()
        },
        output_path: file.clone(),
        expected_objects: Some(1),
        estimated_bytes: None,
    };
    let (report, _) = run(
        BackupJob::Backup(request),
        dump,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("pg custom dump", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert_eq!(detect_pg_dump_format(&file).unwrap(), PgDumpFormat::Custom);

    // Damage the data, then restore with --clean --if-exists over it.
    exec(m, &format!("DELETE FROM {t} WHERE id > 10")).await;
    exec(m, &format!("UPDATE {t} SET name = 'changed'")).await;
    assert_ne!(pg_checksum(m, &t).await, before);

    let (restore_tool, flavor) = tool(ToolKind::PgRestore);
    let restore = RestoreRequest {
        target: target(&cfg, &creds),
        input_path: file.clone(),
        options: RestoreOptions {
            pg_format: PgDumpFormat::Custom,
            pg_clean: true,
            pg_if_exists: true,
            single_transaction: true,
            ..RestoreOptions::default()
        },
        expected_objects: None,
    };
    let (report, events) = run(
        BackupJob::Restore(restore),
        restore_tool,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("pg custom restore", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert!(report.objects_done >= 2, "TABLE + data");
    assert!(events.iter().any(|e| matches!(
        e,
        BackupEvent::Progress(p) if p.current_object.as_deref()
            .is_some_and(|o| o.starts_with("data ") && o.contains(&table_name))
    )));
    assert_eq!(pg_checksum(m, &t).await, before);
    exec(m, &format!("DROP TABLE IF EXISTS {t}")).await;
}

#[tokio::test]
async fn backup_pg_cancel_removes_partial_file() {
    let Some(url) = live("DATABASE_URL", &[ToolKind::PgDump], "pg cancel") else {
        return;
    };
    let (cfg, creds, mut meta) = pg_session(&url).await;
    let sfx = suffix();
    let table_name = format!("backup_cancel_{sfx}");
    let t = format!("public.{table_name}");
    pg_create(meta.as_mut(), &t).await;

    // A second session holds an ACCESS EXCLUSIVE lock so pg_dump blocks
    // deterministically on LOCK TABLE … IN ACCESS SHARE MODE.
    let (_, _, mut locker) = pg_session(&url).await;
    exec(locker.as_mut(), "BEGIN").await;
    exec(
        locker.as_mut(),
        &format!("LOCK TABLE {t} IN ACCESS EXCLUSIVE MODE"),
    )
    .await;

    let (dump, flavor) = tool(ToolKind::PgDump);
    let file = temp_file(&format!("idb-backup-it-pg-cancel-{sfx}.sql"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    let request = BackupRequest {
        target: target(&cfg, &creds),
        options: BackupOptions {
            include_tables: vec![TableRef::qualified("public", &table_name)],
            ..BackupOptions::default()
        },
        output_path: file.clone(),
        expected_objects: Some(1),
        estimated_bytes: None,
    };
    let t0 = Instant::now();
    let (report, _) = run(
        BackupJob::Backup(request),
        dump,
        flavor,
        CancelToken::new(),
        Some(
            |e| matches!(e, BackupEvent::Log(l) if l.text.contains("reading user-defined tables")),
        ),
    )
    .await;
    dump_log("pg cancel", &report);
    assert_eq!(report.outcome, BackupOutcome::Cancelled);
    assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", t0.elapsed());
    assert!(!file.exists());
    assert!(!db_core::backup::runner::partial_path(&file).exists());

    exec(locker.as_mut(), "ROLLBACK").await;
    drop(locker);
    exec(meta.as_mut(), &format!("DROP TABLE IF EXISTS {t}")).await;
}

#[tokio::test]
async fn backup_pg_failing_restore_reports_errors() {
    let Some(url) = live("DATABASE_URL", &[ToolKind::Psql], "pg bad restore") else {
        return;
    };
    let (cfg, creds, mut meta) = pg_session(&url).await;
    let sfx = suffix();
    let t = format!("backup_bad_{sfx}");
    let file = temp_file(&format!("idb-backup-it-pg-bad-{sfx}.sql"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    std::fs::write(
        &file,
        format!(
            "CREATE TABLE {t} (id int);\nINSERT INTO {t} VALUES (1);\nBOGUS SQL HERE;\n\
             INSERT INTO {t} VALUES (2);\n"
        ),
    )
    .unwrap();

    let (psql, flavor) = tool(ToolKind::Psql);
    let restore = RestoreRequest {
        target: target(&cfg, &creds),
        input_path: file.clone(),
        options: RestoreOptions::default(),
        expected_objects: None,
    };
    let (report, _) = run(
        BackupJob::Restore(restore),
        psql,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("pg bad restore", &report);
    assert_eq!(
        report.outcome,
        BackupOutcome::Failed { exit_code: Some(3) },
        "psql ON_ERROR_STOP exits 3"
    );
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].contains("syntax error"),
        "{:?}",
        report.errors
    );
    assert!(report.errors[0].contains("BOGUS"));
    // Stopped at the error: second INSERT never ran.
    assert_eq!(
        scalar(meta.as_mut(), &format!("SELECT count(*) FROM {t}")).await,
        "1"
    );
    exec(meta.as_mut(), &format!("DROP TABLE IF EXISTS {t}")).await;
}

// --- MySQL ----------------------------------------------------------------------

async fn my_session(url: &str) -> (ConnectionConfig, Credentials, Box<dyn MetadataSession>) {
    let (cfg, creds) = db_mysql::connection_config_from_url(url).unwrap();
    let meta = db_mysql::MysqlDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    (cfg, creds, meta)
}

async fn my_checksum(meta: &mut dyn MetadataSession, t: &str) -> String {
    scalar(
        meta,
        &format!(
            "SELECT CONCAT(COUNT(*), ':', SUM(CRC32(CONCAT_WS('|', id, name, amount, \
             IFNULL(note, '<null>'))))) FROM {t}"
        ),
    )
    .await
}

#[tokio::test]
async fn backup_mysql_roundtrip_via_mysql_client() {
    let tools = [ToolKind::MySqlDump, ToolKind::MySql];
    let Some(url) = live("MYSQL_URL", &tools, "mysql roundtrip") else {
        return;
    };
    let (cfg, creds, mut meta) = my_session(&url).await;
    let m = meta.as_mut();
    let sfx = suffix();
    let table_name = format!("backup my {sfx}");
    let t = format!("`{table_name}`");
    exec(m, &format!("DROP TABLE IF EXISTS {t}")).await;
    exec(
        m,
        &format!(
            "CREATE TABLE {t} (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100) NOT NULL, \
             amount DECIMAL(10,2), note TEXT, raw VARBINARY(16)) DEFAULT CHARSET=utf8mb4"
        ),
    )
    .await;
    exec(
        m,
        &format!(
            "INSERT INTO {t} (name, amount, note, raw) WITH RECURSIVE g(n) AS \
             (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 500) \
             SELECT CONCAT('row ', n), n * 1.25, IF(n % 7 = 0, NULL, CONCAT('note ', n)), \
             UNHEX('00FF10') FROM g"
        ),
    )
    .await;
    exec(
        m,
        &format!(
            "INSERT INTO {t} (name, amount, note) VALUES \
             ('O''Brien \"quoted\" \\\\back', 9.99, 'multi\\nline\\ttab'), ('café ☕ 日本', 0, '')"
        ),
    )
    .await;
    let before = my_checksum(m, &t).await;
    assert!(before.starts_with("502:"), "{before}");

    let (dump, flavor) = tool(ToolKind::MySqlDump);
    let server = scalar(m, "SELECT VERSION()").await;
    let client = probe_tool_version(&dump).unwrap();
    assert_eq!(version_warning(ToolKind::MySqlDump, &client, &server), None);

    let file = temp_file(&format!("idb-backup-it-my-{sfx}.sql"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    let request = BackupRequest {
        target: target(&cfg, &creds),
        options: BackupOptions {
            include_tables: vec![TableRef::new(&table_name)],
            ..BackupOptions::default()
        },
        output_path: file.clone(),
        expected_objects: Some(1),
        estimated_bytes: None,
    };
    let (report, events) = run(
        BackupJob::Backup(request),
        dump,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("mysql dump", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert_eq!(report.objects_done, 1);
    let sql = std::fs::read_to_string(&file).unwrap();
    assert!(sql.contains(&format!("CREATE TABLE `{table_name}`")));
    assert!(sql.contains("0x00FF10"), "--hex-blob");
    assert!(events.iter().any(|e| matches!(
        e,
        BackupEvent::Progress(p) if p.phase == BackupPhase::DumpingData
            && p.current_object.as_deref() == Some(table_name.as_str())
    )));
    // the password never reached the log
    if let Some(pw) = creds.password.as_deref() {
        assert!(report.log.iter().all(|l| !l.text.contains(pw)));
    }

    exec(m, &format!("DROP TABLE {t}")).await;

    let (client_tool, flavor) = tool(ToolKind::MySql);
    let restore = RestoreRequest {
        target: target(&cfg, &creds),
        input_path: file.clone(),
        options: RestoreOptions::default(),
        expected_objects: None,
    };
    let (report, _) = run(
        BackupJob::Restore(restore),
        client_tool,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("mysql restore", &report);
    assert_eq!(report.outcome, BackupOutcome::Succeeded);
    assert_eq!(report.bytes, sql.len() as u64);

    assert_eq!(my_checksum(m, &t).await, before);
    exec(m, &format!("DROP TABLE IF EXISTS {t}")).await;
}

#[tokio::test]
async fn backup_mysql_failing_restore_reports_errors() {
    let Some(url) = live("MYSQL_URL", &[ToolKind::MySql], "mysql bad restore") else {
        return;
    };
    let (cfg, creds, mut meta) = my_session(&url).await;
    let sfx = suffix();
    let t = format!("backup_bad_{sfx}");
    let file = temp_file(&format!("idb-backup-it-my-bad-{sfx}.sql"));
    let _cleanup = RemoveOnDrop(vec![file.clone()]);
    std::fs::write(
        &file,
        format!(
            "CREATE TABLE {t} (id INT);\nINSERT INTO {t} VALUES (1);\nBOGUS SQL HERE;\n\
             INSERT INTO {t} VALUES (2);\n"
        ),
    )
    .unwrap();

    let (client_tool, flavor) = tool(ToolKind::MySql);
    let mk = |stop_on_error| RestoreRequest {
        target: target(&cfg, &creds),
        input_path: file.clone(),
        options: RestoreOptions {
            stop_on_error,
            ..RestoreOptions::default()
        },
        expected_objects: None,
    };
    let (report, _) = run(
        BackupJob::Restore(mk(true)),
        client_tool.clone(),
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("mysql bad restore", &report);
    assert!(
        matches!(report.outcome, BackupOutcome::Failed { exit_code: Some(1) }),
        "{:?}",
        report.outcome
    );
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].starts_with("ERROR 1064"),
        "{:?}",
        report.errors
    );
    assert!(report.errors[0].contains("at line 3"));
    assert_eq!(
        scalar(meta.as_mut(), &format!("SELECT COUNT(*) FROM {t}")).await,
        "1"
    );

    // --force: continues past the error, which is still reported.
    exec(meta.as_mut(), &format!("DROP TABLE {t}")).await;
    let (report, _) = run(
        BackupJob::Restore(mk(false)),
        client_tool,
        flavor,
        CancelToken::new(),
        None,
    )
    .await;
    dump_log("mysql bad restore --force", &report);
    assert!(!report.errors.is_empty());
    assert_eq!(
        scalar(meta.as_mut(), &format!("SELECT COUNT(*) FROM {t}")).await,
        "2"
    );
    exec(meta.as_mut(), &format!("DROP TABLE IF EXISTS {t}")).await;
}

#[test]
fn backup_it_partial_helper_is_public() {
    // Keeps the helper used above reachable for the coordinator as well.
    let p = db_core::backup::runner::partial_path(Path::new("x.sql"));
    assert_eq!(p, PathBuf::from("x.sql.partial"));
}
