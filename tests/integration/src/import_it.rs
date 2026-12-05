//! Phase 8 live import tests: CSV / JSON → real tables on SQLite (always),
//! Postgres (`DATABASE_URL`) and MySQL (`MYSQL_URL`) when set.
//!
//! Each engine runs the same scenario against a table prefixed `import_`:
//! 1. CSV (BOM, `;`, CRLF, quoted newline, quotes, backslash, unicode, NULL
//!    marker, empty → NULL) with literal SQL, then JSON with bound params;
//!    every value / NULL / type is checked.
//! 2. An invalid row under the Abort policy after two batches already ran →
//!    rollback leaves the table unchanged.
//! 3. A duplicate primary key (server error) → rollback, unchanged.
//! 4. Cancel mid-import (flag set from the progress callback) → rollback,
//!    unchanged.
//! 5. Skip policy + "delete existing rows first" → only valid rows remain.
//!
//! The table is dropped at the end (also attempted on failure paths).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::driver::{
    ConnectionConfig, Credentials, DbDriver, DbEngine, DbSession, MetadataSession, TextQueryOptions,
};
use db_core::import::{
    ErrorPolicy, ImportFailure, ImportOptions, ImportOutcome, ImportPlan, ImportProgress,
    ImportReport, ImportTarget, InsertMode, SourceOptions, auto_map, preview_file, run_import_file,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!(
        "{}_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos % 100_000
    )
}

/// Temp file removed on drop.
struct TempFile(PathBuf);

impl TempFile {
    fn new(label: &str, ext: &str, content: &[u8]) -> Self {
        let path =
            std::env::temp_dir().join(format!("invoke_db_import_it_{label}_{}.{ext}", unique()));
        std::fs::write(&path, content).expect("write temp import file");
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Temp SQLite database removed on drop.
struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

const CSV: &str = "\u{FEFF}id;Name;score;active;born;seen_at;ext_id;meta;note\r\n\
1;Ann;12.5;yes;2000-01-02;2024-01-05T10:20:30;6F9619FF-8B86-D011-B42D-00C04FC964FF;\"{\"\"a\"\": 1}\";\"line1\nline2\"\r\n\
2;\"O'Neil \\ back\";-0.75;0;;;;;\r\n\
3;日本語;1e2;true;20240229;2024-02-29 23:59:59;;[1,2];NULL\r\n";

const JSON: &str = r#"[
  {"id": 4, "name": "Jo", "score": 3, "active": false, "born": "1999-12-31",
   "meta": {"k": [true, null]}, "note": "tab\there", "status": "vip"},
  {"id": 5, "name": "Zed", "score": null, "extra": "ignored", "status": "x\\y'z"}
]"#;

/// Engine-specific SQL and expected text renderings.
struct Dialect {
    engine: DbEngine,
    create: fn(&str) -> String,
    select: fn(&str) -> String,
    /// Expected rendering of score 12.5 / -0.75 / 100 / 3.
    scores: [&'static str; 4],
    /// Expected rendering of true / false.
    bools: [&'static str; 2],
    /// Expected uuid rendering of row 1.
    uuid: &'static str,
    /// Expected JSON rendering of rows 1, 3, 4.
    metas: [&'static str; 3],
}

fn q(engine: DbEngine, ident: &str) -> String {
    match engine {
        DbEngine::MySql => format!("`{ident}`"),
        _ => format!("\"{ident}\""),
    }
}

const PG: Dialect = Dialect {
    engine: DbEngine::Postgres,
    create: |t| {
        format!(
            "CREATE TABLE \"{t}\" (id integer PRIMARY KEY, name varchar(20) NOT NULL, \
             score numeric(6,2), active boolean, born date, seen_at timestamp, ext_id uuid, \
             meta jsonb, note text, status text NOT NULL DEFAULT 'new')"
        )
    },
    select: |t| {
        format!(
            "SELECT id::text, name, score::text, active::text, born::text, seen_at::text, \
             ext_id::text, meta::text, note, status FROM \"{t}\" ORDER BY id"
        )
    },
    scores: ["12.50", "-0.75", "100.00", "3.00"],
    bools: ["true", "false"],
    uuid: "6f9619ff-8b86-d011-b42d-00c04fc964ff",
    metas: [r#"{"a": 1}"#, "[1, 2]", r#"{"k": [true, null]}"#],
};

const MYSQL: Dialect = Dialect {
    engine: DbEngine::MySql,
    create: |t| {
        format!(
            "CREATE TABLE `{t}` (id int PRIMARY KEY, name varchar(20) NOT NULL, \
             score decimal(6,2), active tinyint(1), born date, seen_at datetime, ext_id char(36), \
             meta json, note text, status varchar(10) NOT NULL DEFAULT 'new') \
             ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
        )
    },
    select: |t| {
        format!(
            "SELECT CAST(id AS CHAR), name, CAST(score AS CHAR), CAST(active AS CHAR), \
             CAST(born AS CHAR), CAST(seen_at AS CHAR), ext_id, CAST(meta AS CHAR), note, status \
             FROM `{t}` ORDER BY id"
        )
    },
    scores: ["12.50", "-0.75", "100.00", "3.00"],
    bools: ["1", "0"],
    // char(36) is plain text: kept as written.
    uuid: "6F9619FF-8B86-D011-B42D-00C04FC964FF",
    metas: [r#"{"a": 1}"#, "[1, 2]", r#"{"k": [true, null]}"#],
};

const SQLITE: Dialect = Dialect {
    engine: DbEngine::Sqlite,
    create: |t| {
        format!(
            "CREATE TABLE \"{t}\" (id INTEGER PRIMARY KEY, name VARCHAR(20) NOT NULL, \
             score NUMERIC, active BOOLEAN, born DATE, seen_at DATETIME, ext_id UUID, \
             meta JSON, note TEXT, status TEXT NOT NULL DEFAULT 'new')"
        )
    },
    select: |t| {
        format!(
            "SELECT id, name, score, active, born, seen_at, ext_id, meta, note, status \
             FROM \"{t}\" ORDER BY id"
        )
    },
    scores: ["12.5", "-0.75", "100", "3"],
    bools: ["1", "0"],
    uuid: "6f9619ff-8b86-d011-b42d-00c04fc964ff",
    metas: [r#"{"a": 1}"#, "[1,2]", r#"{"k": [true, null]}"#],
};

struct Ctx {
    d: &'static Dialect,
    session: Box<dyn DbSession>,
    meta: Box<dyn MetadataSession>,
    schema: Option<String>,
    table: String,
}

impl Ctx {
    async fn exec(&mut self, sql: &str) {
        self.session
            .execute_query(sql, 10)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    async fn rows(&mut self) -> Vec<Vec<Option<String>>> {
        let sql = (self.d.select)(&self.table);
        self.meta
            .query_text(&sql, TextQueryOptions::default())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows
    }

    async fn ids(&mut self) -> Vec<String> {
        self.rows()
            .await
            .into_iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect()
    }

    async fn target(&mut self) -> ImportTarget {
        let schema = self.schema.clone().unwrap_or_else(|| "main".into());
        let tables = self.meta.load_tables(&schema).await.expect("load_tables");
        let info = tables
            .iter()
            .find(|t| t.name == self.table)
            .unwrap_or_else(|| panic!("table {} not in metadata", self.table));
        ImportTarget::from_table(self.d.engine, info)
    }

    async fn plan(&mut self, file: &TempFile, options: ImportOptions) -> ImportPlan {
        let source = SourceOptions::default();
        let preview = preview_file(&file.0, &source, 50).expect("preview");
        let target = self.target().await;
        let mapping = auto_map(&preview.columns, &target.columns);
        ImportPlan {
            path: file.0.clone(),
            source,
            source_columns: preview.columns,
            target,
            mapping,
            options,
        }
    }

    async fn run(&mut self, plan: &ImportPlan, cancel_after_rows: Option<u64>) -> ImportReport {
        let cancel = AtomicBool::new(false);
        let mut on_progress = |p: ImportProgress| {
            if cancel_after_rows.is_some_and(|n| p.rows_inserted >= n) {
                cancel.store(true, Ordering::SeqCst);
            }
        };
        run_import_file(self.session.as_mut(), plan, &cancel, &mut on_progress).await
    }
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

async fn scenario(d: &'static Dialect, mut ctx: Ctx) {
    let tag = format!("{:?}", d.engine);
    let table_sql = q(d.engine, &ctx.table);
    ctx.exec(&(d.create)(&ctx.table)).await;

    // ---- 1. CSV (literals) + JSON (bound params) ----------------------------
    let csv = TempFile::new("csv", "csv", CSV.as_bytes());
    let mut options = ImportOptions {
        batch_rows: Some(2),
        ..ImportOptions::default()
    };
    options.coerce.null_marker = Some("NULL".into());
    let plan = ctx.plan(&csv, options).await;
    assert_eq!(plan.source_columns.len(), 9, "[{tag}] csv columns");
    let report = ctx.run(&plan, None).await;
    assert_eq!(
        report.outcome,
        ImportOutcome::Committed,
        "[{tag}] csv: {report:?}"
    );
    assert_eq!((report.rows_inserted, report.batches), (3, 2), "[{tag}]");

    let json = TempFile::new("json", "json", JSON.as_bytes());
    let plan = ctx
        .plan(
            &json,
            ImportOptions {
                insert_mode: InsertMode::BoundParams,
                ..ImportOptions::default()
            },
        )
        .await;
    let report = ctx.run(&plan, None).await;
    assert_eq!(
        report.outcome,
        ImportOutcome::Committed,
        "[{tag}] json: {report:?}"
    );
    assert_eq!(report.rows_inserted, 2);

    let rows = ctx.rows().await;
    let expected: Vec<Vec<Option<String>>> = vec![
        vec![
            s("1"),
            s("Ann"),
            s(d.scores[0]),
            s(d.bools[0]),
            s("2000-01-02"),
            s("2024-01-05 10:20:30"),
            s(d.uuid),
            s(d.metas[0]),
            s("line1\nline2"),
            s("new"),
        ],
        vec![
            s("2"),
            s("O'Neil \\ back"),
            s(d.scores[1]),
            s(d.bools[1]),
            None,
            None,
            None,
            None,
            None,
            s("new"),
        ],
        vec![
            s("3"),
            s("日本語"),
            s(d.scores[2]),
            s(d.bools[0]),
            s("2024-02-29"),
            s("2024-02-29 23:59:59"),
            None,
            s(d.metas[1]),
            None,
            s("new"),
        ],
        vec![
            s("4"),
            s("Jo"),
            s(d.scores[3]),
            s(d.bools[1]),
            s("1999-12-31"),
            None,
            None,
            s(d.metas[2]),
            s("tab\there"),
            s("vip"),
        ],
        vec![
            s("5"),
            s("Zed"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            s("x\\y'z"),
        ],
    ];
    for (i, (got, want)) in rows.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "[{tag}] row {}", i + 1);
    }
    assert_eq!(rows.len(), 5, "[{tag}] row count");

    // Reset to a single sentinel row for the rollback checks.
    ctx.exec(&format!("DELETE FROM {table_sql} WHERE id <> 1"))
        .await;
    let before = ctx.rows().await;
    assert_eq!(before.len(), 1);

    // ---- 2. invalid row (Abort) after two executed batches ------------------
    let bad = TempFile::new(
        "bad",
        "csv",
        b"id,name\n10,a\n11,b\n12,c\n13,d\n14,e\nnot-a-number,f\n15,g\n",
    );
    let plan = ctx
        .plan(
            &bad,
            ImportOptions {
                batch_rows: Some(2),
                ..ImportOptions::default()
            },
        )
        .await;
    let report = ctx.run(&plan, None).await;
    match &report.outcome {
        ImportOutcome::Failed(ImportFailure::InvalidRow(e)) => {
            assert_eq!(e.row, 6, "[{tag}]");
            assert_eq!(e.column.as_deref(), Some("id"));
        }
        other => panic!("[{tag}] expected invalid row, got {other:?}"),
    }
    assert_eq!(
        report.rows_inserted, 4,
        "[{tag}] two batches ran before the bad row"
    );
    assert!(report.rollback_error.is_none(), "[{tag}] {report:?}");
    assert_eq!(ctx.rows().await, before, "[{tag}] abort must roll back");

    // ---- 3. duplicate primary key → server error → rollback -----------------
    let dup = TempFile::new("dup", "csv", b"id,name\n20,a\n21,b\n1,dup\n");
    let plan = ctx.plan(&dup, ImportOptions::default()).await;
    let report = ctx.run(&plan, None).await;
    assert!(
        matches!(
            report.outcome,
            ImportOutcome::Failed(ImportFailure::Database { .. })
        ),
        "[{tag}] {report:?}"
    );
    assert_eq!(ctx.rows().await, before, "[{tag}] db error must roll back");

    // ---- 4. cancel mid-import -----------------------------------------------
    let mut many = String::from("id,name\n");
    for i in 100..140 {
        many.push_str(&format!("{i},n{i}\n"));
    }
    let many = TempFile::new("many", "csv", many.as_bytes());
    let plan = ctx
        .plan(
            &many,
            ImportOptions {
                batch_rows: Some(5),
                ..ImportOptions::default()
            },
        )
        .await;
    let report = ctx.run(&plan, Some(5)).await;
    assert_eq!(
        report.outcome,
        ImportOutcome::Cancelled,
        "[{tag}] {report:?}"
    );
    assert!(
        report.rows_inserted >= 5 && report.rows_inserted < 40,
        "[{tag}] {report:?}"
    );
    assert_eq!(ctx.rows().await, before, "[{tag}] cancel must roll back");

    // ---- 5. skip policy + delete existing -----------------------------------
    let mixed = TempFile::new(
        "mixed",
        "csv",
        b"id,name,born\n30,a,2020-01-01\n31,b,not-a-date\n32,c,\nx,d,\n33,this-name-is-way-too-long-for-twenty,\n",
    );
    let plan = ctx
        .plan(
            &mixed,
            ImportOptions {
                error_policy: ErrorPolicy::SkipInvalid {
                    max_errors_kept: 10,
                },
                delete_existing: true,
                ..ImportOptions::default()
            },
        )
        .await;
    let report = ctx.run(&plan, None).await;
    assert!(report.committed(), "[{tag}] {report:?}");
    assert_eq!(report.deleted_existing, Some(1), "[{tag}]");
    // SQLite does not enforce varchar(20); the long name is valid there.
    let (ok, skipped) = if d.engine == DbEngine::Sqlite {
        (3, 2)
    } else {
        (2, 3)
    };
    assert_eq!(
        (report.rows_inserted, report.rows_skipped),
        (ok, skipped),
        "[{tag}] {report:?}"
    );
    assert_eq!(report.errors.len() as u64, skipped);
    assert_eq!(report.errors[0].row, 2);
    assert_eq!(report.errors[0].column.as_deref(), Some("born"));
    let mut want_ids = vec!["30".to_string(), "32".to_string()];
    if d.engine == DbEngine::Sqlite {
        want_ids.push("33".into());
    }
    assert_eq!(ctx.ids().await, want_ids, "[{tag}]");

    ctx.exec(&format!("DROP TABLE {table_sql}")).await;
}

async fn drop_quietly(session: &mut dyn DbSession, engine: DbEngine, table: &str) {
    let _ = session
        .execute_query(&format!("DROP TABLE IF EXISTS {}", q(engine, table)), 10)
        .await;
}

async fn run_engine(
    d: &'static Dialect,
    driver: &dyn DbDriver,
    config: ConnectionConfig,
    creds: Credentials,
    schema: Option<String>,
) {
    let table = format!("import_people_{}", unique());
    let session = driver
        .open_session(&config, &creds)
        .await
        .expect("open session");
    let meta = driver
        .open_metadata_session(&config, &creds)
        .await
        .expect("open metadata session");
    let ctx = Ctx {
        d,
        session,
        meta,
        schema,
        table: table.clone(),
    };
    // Run in a task so a failed assertion still lets us drop the table.
    let outcome = tokio::spawn(scenario(d, ctx)).await;
    if outcome.is_err() {
        let mut cleanup = driver
            .open_session(&config, &creds)
            .await
            .expect("cleanup session");
        drop_quietly(cleanup.as_mut(), d.engine, &table).await;
    }
    if let Err(e) = outcome {
        std::panic::resume_unwind(e.into_panic());
    }
}

#[tokio::test]
async fn import_it_sqlite() {
    let db = TempDb(std::env::temp_dir().join(format!("invoke_db_import_it_{}.db", unique())));
    let config = db_sqlite::connection_config_from_path(db.0.to_string_lossy().into_owned(), false);
    run_engine(
        &SQLITE,
        &db_sqlite::SqliteDriver::new(),
        config,
        Credentials::default(),
        None,
    )
    .await;
}

#[tokio::test]
async fn import_it_postgres() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::import_it] skipping postgres: DATABASE_URL not set");
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).expect("DATABASE_URL");
    run_engine(
        &PG,
        &db_pg::PgDriver::new(),
        config,
        creds,
        Some("public".into()),
    )
    .await;
}

#[tokio::test]
async fn import_it_mysql() {
    let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::import_it] skipping mysql: MYSQL_URL not set");
        return;
    };
    let (config, creds) = db_mysql::connection_config_from_url(&url).expect("MYSQL_URL");
    let schema = config.database.clone();
    run_engine(
        &MYSQL,
        &db_mysql::MysqlDriver::new(),
        config,
        creds,
        Some(schema),
    )
    .await;
}
