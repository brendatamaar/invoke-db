//! Phase 7 live integration tests (diff_it): schema diff round trips.
//!
//! For each engine: create a SOURCE and a TARGET schema that differ, load both
//! through the driver `MetadataSession::load_tables` into `SchemaCache`s, diff,
//! apply the generated SQL (destructive statements included) to the TARGET,
//! reload, and diff again → empty except for the documented limitation that
//! views only present in the source are a `-- manual` step (view definitions
//! are not part of the schema cache).
//!
//! * PostgreSQL (`DATABASE_URL`): schemas `diff_src_<n>` / `diff_dst_<n>`.
//! * MySQL (`MYSQL_URL`): the test user only owns database `invoke_it`, so both
//!   sides live there with table prefixes `diff_s<n>_` / `diff_t<n>_`; the
//!   source cache is renamed in memory to the target prefix before diffing.
//! * SQLite (always): two temp files.

use std::panic::AssertUnwindSafe;
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::diff::{
    DiffOptions, DiffStatementKind, RenderOptions, SchemaDiff, diff_schemas, render_diff_sql,
};
use db_core::driver::{
    ConnectionConfig, Credentials, DbDriver, DbEngine, DbSession, MetadataSession, TextQueryOptions,
};
use db_core::schema::{SchemaCache, TableInfo};
use futures_util::FutureExt;

const PAGE: usize = 100;

fn unique_suffix() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    ((nanos ^ u128::from(std::process::id())) % 1_000_000_000) as u64
}

fn env_url(var: &str, test: &str) -> Option<String> {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            eprintln!("[integration::diff_it] skipping {test}: {var} is not set");
            None
        }
    }
}

async fn exec(session: &mut Box<dyn DbSession>, sql: &str) {
    session
        .execute_query(sql, PAGE)
        .await
        .unwrap_or_else(|e| panic!("executing `{sql}` failed: {e}"));
}

async fn load_cache(meta: &mut Box<dyn MetadataSession>, schema: &str) -> SchemaCache {
    let tables = meta
        .load_tables(schema)
        .await
        .unwrap_or_else(|e| panic!("load_tables({schema}) failed: {e}"));
    let mut cache = SchemaCache::new();
    cache.upsert_tables_batch(tables);
    cache
}

async fn query_single(meta: &mut Box<dyn MetadataSession>, sql: &str) -> Option<String> {
    let res = meta
        .query_text(sql, TextQueryOptions::default())
        .await
        .unwrap_or_else(|e| panic!("query `{sql}` failed: {e}"));
    res.rows.first().and_then(|r| r.first().cloned()).flatten()
}

/// Apply every executable statement (destructive included) in order.
async fn apply_diff(
    session: &mut Box<dyn DbSession>,
    diff: &SchemaDiff,
    engine: DbEngine,
) -> usize {
    let stmts = render_diff_sql(diff, engine, &RenderOptions::with_destructive(true));
    let mut n = 0;
    for st in stmts.iter().filter(|s| s.is_executable()) {
        eprintln!("[diff_it] {engine:?}: {}", st.sql.replace('\n', " "));
        exec(session, &st.sql).await;
        n += 1;
    }
    n
}

fn names(tables: &[TableInfo]) -> Vec<&str> {
    tables.iter().map(|t| t.name.as_str()).collect()
}

/// After the round trip only the source-only view (manual step) may remain.
fn assert_only_manual_views_left(diff: &SchemaDiff, expected_view: &str) {
    assert!(
        diff.tables_added.is_empty(),
        "tables_added: {:?}",
        names(&diff.tables_added)
    );
    assert!(
        diff.tables_removed.is_empty(),
        "tables_removed: {:?}",
        names(&diff.tables_removed)
    );
    assert!(
        diff.tables_changed.is_empty(),
        "tables_changed: {:#?}",
        diff.tables_changed
    );
    assert!(
        diff.views_removed.is_empty(),
        "views_removed: {:?}",
        names(&diff.views_removed)
    );
    assert!(
        diff.views_changed.is_empty(),
        "views_changed: {:?}",
        diff.views_changed
    );
    assert_eq!(names(&diff.views_added), [expected_view]);
    let manual = render_diff_sql(
        diff,
        diff.target_engine(),
        &RenderOptions::with_destructive(true),
    );
    assert!(
        manual.iter().all(|s| s.kind == DiffStatementKind::Manual),
        "only manual steps expected: {manual:#?}"
    );
}

/// Shape checks shared by the first diff of every engine.
fn assert_first_diff_shape(diff: &SchemaDiff, p: &str) {
    let t = |n: &str| format!("{p}{n}");
    assert!(
        names(&diff.tables_added).contains(&t("new_tbl").as_str()),
        "{:?}",
        names(&diff.tables_added)
    );
    assert!(names(&diff.tables_removed).contains(&t("old").as_str()));
    let users = diff.changed_table(&t("users")).expect("users changed");
    assert_eq!(
        users
            .columns_added
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["created_at"]
    );
    assert_eq!(users.columns_removed[0].name, "legacy");
    let email = users
        .columns_changed
        .iter()
        .find(|c| c.name == "email")
        .expect("email changed");
    assert!(email.type_changed && email.narrowing && email.nullability_changed);
    let orders = diff.changed_table(&t("orders")).expect("orders changed");
    assert_eq!(orders.foreign_keys_added.len(), 1);
    assert_eq!(orders.columns_removed[0].name, "extra");
    assert_eq!(diff.views_removed.len(), 1);
    assert_eq!(diff.views_added.len(), 1);
}

// ---------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------

#[tokio::test]
async fn diff_it_postgres_round_trip() {
    let Some(url) = env_url("DATABASE_URL", "diff_it_postgres_round_trip") else {
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).expect("DATABASE_URL");
    let driver = db_pg::PgDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("pg session");
    let n = unique_suffix();
    let src = format!("diff_src_{n}");
    let dst = format!("diff_dst_{n}");

    let body = AssertUnwindSafe(pg_body(&driver, &config, &creds, &mut session, &src, &dst))
        .catch_unwind();
    let outcome = body.await;
    for s in [&src, &dst] {
        let _ = session
            .execute_query(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), PAGE)
            .await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn pg_body(
    driver: &db_pg::PgDriver,
    config: &ConnectionConfig,
    creds: &Credentials,
    session: &mut Box<dyn DbSession>,
    src: &str,
    dst: &str,
) {
    let setup = [
        format!("CREATE SCHEMA \"{src}\""),
        format!("CREATE SCHEMA \"{dst}\""),
        // ---- source (desired shape)
        format!(
            "CREATE TABLE \"{src}\".diff_users (id serial PRIMARY KEY, email varchar(120) NOT NULL, \
             status text DEFAULT 'active', created_at timestamp DEFAULT now())"
        ),
        format!(
            "CREATE TABLE \"{src}\".diff_orders (id bigserial PRIMARY KEY, \
             user_id integer NOT NULL CONSTRAINT diff_orders_user_fk REFERENCES \"{src}\".diff_users(id), \
             amount numeric(12,2) NOT NULL DEFAULT 0, note text)"
        ),
        format!(
            "CREATE TABLE \"{src}\".diff_items (id integer PRIMARY KEY, \
             order_id bigint CONSTRAINT diff_items_order_fk REFERENCES \"{src}\".diff_orders(id))"
        ),
        format!(
            "CREATE TABLE \"{src}\".diff_new_tbl (a integer, b integer, \"Odd \"\"Name\"\"\" text, \
             PRIMARY KEY (a, b))"
        ),
        format!(
            "CREATE TABLE \"{src}\".diff_pk (a integer NOT NULL, b integer NOT NULL, PRIMARY KEY (a, b))"
        ),
        format!("CREATE VIEW \"{src}\".diff_v_src AS SELECT id, email FROM \"{src}\".diff_users"),
        // ---- target (to be migrated)
        format!(
            "CREATE TABLE \"{dst}\".diff_users (id serial PRIMARY KEY, email varchar(200), \
             status text, legacy integer)"
        ),
        format!(
            "CREATE TABLE \"{dst}\".diff_orders (id serial PRIMARY KEY, user_id integer NOT NULL, \
             amount numeric(10,2) NOT NULL, extra text)"
        ),
        format!(
            "CREATE TABLE \"{dst}\".diff_items (id integer PRIMARY KEY, \
             order_id bigint CONSTRAINT diff_items_order_fk REFERENCES \"{dst}\".diff_orders(id))"
        ),
        format!(
            "CREATE TABLE \"{dst}\".diff_old (id integer PRIMARY KEY, \
             user_id integer CONSTRAINT diff_old_user_fk REFERENCES \"{dst}\".diff_users(id))"
        ),
        format!(
            "CREATE TABLE \"{dst}\".diff_pk (a integer NOT NULL, b integer NOT NULL, PRIMARY KEY (a))"
        ),
        format!("CREATE VIEW \"{dst}\".diff_v_dst AS SELECT 1 AS one"),
        format!(
            "INSERT INTO \"{dst}\".diff_users (email, status) VALUES ('kept@example.com', 'x')"
        ),
        format!("INSERT INTO \"{dst}\".diff_orders (user_id, amount) VALUES (1, 9.5)"),
    ];
    for sql in &setup {
        exec(session, sql).await;
    }

    let mut meta = driver
        .open_metadata_session(config, creds)
        .await
        .expect("pg metadata");
    let source = load_cache(&mut meta, src).await;
    let target = load_cache(&mut meta, dst).await;
    let opts = DiffOptions::new(DbEngine::Postgres, DbEngine::Postgres);
    let diff = diff_schemas(&source, src, &target, dst, &opts);
    assert_first_diff_shape(&diff, "diff_");
    let orders = diff.changed_table("diff_orders").unwrap();
    let id = orders
        .columns_changed
        .iter()
        .find(|c| c.name == "id")
        .expect("orders.id integer→bigint");
    assert!(
        id.type_changed && !id.narrowing && !id.default_changed,
        "{id:?}"
    );
    assert!(diff.changed_table("diff_pk").unwrap().primary_key.is_some());
    assert!(
        diff.retained_foreign_keys
            .iter()
            .any(|fk| fk.name == "diff_items_order_fk"),
        "items FK retained (bounced around the orders.id type change)"
    );

    let applied = apply_diff(session, &diff, DbEngine::Postgres).await;
    assert!(applied >= 10, "applied {applied}");

    let target = load_cache(&mut meta, dst).await;
    let again = diff_schemas(&source, src, &target, dst, &opts);
    assert_only_manual_views_left(&again, "diff_v_src");

    // Data survived the in-place ALTERs.
    let email = query_single(
        &mut meta,
        &format!("SELECT email FROM \"{dst}\".diff_users WHERE id = 1"),
    )
    .await;
    assert_eq!(email.as_deref(), Some("kept@example.com"));
    let amount = query_single(
        &mut meta,
        &format!("SELECT amount::text FROM \"{dst}\".diff_orders"),
    )
    .await;
    assert_eq!(amount.as_deref(), Some("9.50"));
}

// ---------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------

/// Rename every `from`-prefixed table / FK / reference to the `to` prefix.
fn rename_prefix(tables: &[TableInfo], from: &str, to: &str) -> Vec<TableInfo> {
    let swap = |s: &str| match s.strip_prefix(from) {
        Some(rest) => format!("{to}{rest}"),
        None => s.to_string(),
    };
    tables
        .iter()
        .filter(|t| t.name.starts_with(from))
        .map(|t| {
            let mut t = t.clone();
            t.name = swap(&t.name);
            for fk in &mut t.foreign_keys {
                fk.name = swap(&fk.name);
                fk.source_table = swap(&fk.source_table);
                fk.target_table = swap(&fk.target_table);
            }
            t
        })
        .collect()
}

fn prefixed_cache(tables: &[TableInfo], prefix: &str) -> SchemaCache {
    let mut c = SchemaCache::new();
    c.upsert_tables_batch(
        tables
            .iter()
            .filter(|t| t.name.starts_with(prefix))
            .cloned(),
    );
    c
}

#[tokio::test]
async fn diff_it_mysql_round_trip() {
    let Some(url) = env_url("MYSQL_URL", "diff_it_mysql_round_trip") else {
        return;
    };
    let (config, creds) = db_mysql::connection_config_from_url(&url).expect("MYSQL_URL");
    let driver = db_mysql::MysqlDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("mysql session");
    let n = unique_suffix();
    let sp = format!("diff_s{n}_");
    let tp = format!("diff_t{n}_");

    let outcome = AssertUnwindSafe(mysql_body(&driver, &config, &creds, &mut session, &sp, &tp))
        .catch_unwind()
        .await;

    // Cleanup: every object with either prefix (views first, FK checks off).
    if let Ok(mut meta) = driver.open_metadata_session(&config, &creds).await
        && let Ok(objs) = meta.load_tables(&config.database).await
    {
        let _ = session
            .execute_query("SET FOREIGN_KEY_CHECKS = 0", PAGE)
            .await;
        let mut ours: Vec<&TableInfo> = objs
            .iter()
            .filter(|t| t.name.starts_with(&sp) || t.name.starts_with(&tp))
            .collect();
        ours.sort_by_key(|t| t.kind != db_core::schema::ObjectKind::View);
        for t in ours {
            let what = if t.kind == db_core::schema::ObjectKind::View {
                "VIEW"
            } else {
                "TABLE"
            };
            let _ = session
                .execute_query(&format!("DROP {what} IF EXISTS `{}`", t.name), PAGE)
                .await;
        }
        let _ = session
            .execute_query("SET FOREIGN_KEY_CHECKS = 1", PAGE)
            .await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn mysql_body(
    driver: &db_mysql::MysqlDriver,
    config: &ConnectionConfig,
    creds: &Credentials,
    session: &mut Box<dyn DbSession>,
    sp: &str,
    tp: &str,
) {
    let db = config.database.clone();
    let setup = [
        // ---- source (desired shape)
        format!(
            "CREATE TABLE `{sp}users` (id int NOT NULL PRIMARY KEY, email varchar(120) NOT NULL, \
             status varchar(20) DEFAULT 'it''s active', created_at timestamp NULL DEFAULT CURRENT_TIMESTAMP)"
        ),
        format!(
            "CREATE TABLE `{sp}orders` (id bigint NOT NULL PRIMARY KEY, user_id int NOT NULL, \
             amount decimal(12,2) NOT NULL DEFAULT 0.00, note text, \
             CONSTRAINT `{sp}orders_user_fk` FOREIGN KEY (user_id) REFERENCES `{sp}users`(id))"
        ),
        format!(
            "CREATE TABLE `{sp}items` (id int NOT NULL PRIMARY KEY, order_id bigint, \
             CONSTRAINT `{sp}items_order_fk` FOREIGN KEY (order_id) REFERENCES `{sp}orders`(id))"
        ),
        format!(
            "CREATE TABLE `{sp}new_tbl` (a int NOT NULL, b int NOT NULL, `odd``col` text, PRIMARY KEY (a, b))"
        ),
        format!("CREATE TABLE `{sp}pk` (a int NOT NULL, b int NOT NULL, PRIMARY KEY (a, b))"),
        format!("CREATE VIEW `{sp}v` AS SELECT id, email FROM `{sp}users`"),
        // ---- target (to be migrated)
        format!(
            "CREATE TABLE `{tp}users` (id int NOT NULL PRIMARY KEY, email varchar(200), \
             status varchar(20), legacy int)"
        ),
        format!(
            "CREATE TABLE `{tp}orders` (id int NOT NULL PRIMARY KEY, user_id int NOT NULL, \
             amount decimal(10,2) NOT NULL, extra text)"
        ),
        format!(
            "CREATE TABLE `{tp}items` (id int NOT NULL PRIMARY KEY, order_id int, \
             CONSTRAINT `{tp}items_order_fk` FOREIGN KEY (order_id) REFERENCES `{tp}orders`(id))"
        ),
        format!(
            "CREATE TABLE `{tp}old` (id int NOT NULL PRIMARY KEY, user_id int, \
             CONSTRAINT `{tp}old_user_fk` FOREIGN KEY (user_id) REFERENCES `{tp}users`(id))"
        ),
        format!("CREATE TABLE `{tp}pk` (a int NOT NULL, b int NOT NULL, PRIMARY KEY (a))"),
        format!("CREATE VIEW `{tp}vold` AS SELECT 1 AS one"),
        format!("INSERT INTO `{tp}users` (id, email, status) VALUES (1, 'kept@example.com', 'x')"),
        format!("INSERT INTO `{tp}orders` (id, user_id, amount) VALUES (7, 1, 9.5)"),
        format!("INSERT INTO `{tp}items` (id, order_id) VALUES (1, 7)"),
    ];
    for sql in &setup {
        exec(session, sql).await;
    }

    let mut meta = driver
        .open_metadata_session(config, creds)
        .await
        .expect("mysql metadata");
    let all = meta.load_tables(&db).await.expect("load_tables");
    let source_tables = rename_prefix(&all, sp, tp);
    let mut source = SchemaCache::new();
    source.upsert_tables_batch(source_tables);
    let target = prefixed_cache(&all, tp);

    let opts = DiffOptions::new(DbEngine::MySql, DbEngine::MySql);
    let diff = diff_schemas(&source, &db, &target, &db, &opts);
    assert_first_diff_shape(&diff, tp);
    let items = diff
        .changed_table(&format!("{tp}items"))
        .expect("items.order_id int→bigint");
    assert!(items.columns_changed[0].type_changed);
    assert!(
        diff.retained_foreign_keys
            .iter()
            .any(|fk| fk.name == format!("{tp}items_order_fk")),
        "items FK retained → bounced around the type changes"
    );

    apply_diff(session, &diff, DbEngine::MySql).await;

    let all = meta.load_tables(&db).await.expect("reload");
    let target = prefixed_cache(&all, tp);
    let again = diff_schemas(&source, &db, &target, &db, &opts);
    assert_only_manual_views_left(&again, &format!("{tp}v"));

    let email = query_single(
        &mut meta,
        &format!("SELECT email FROM `{tp}users` WHERE id = 1"),
    )
    .await;
    assert_eq!(email.as_deref(), Some("kept@example.com"));
    let order = query_single(
        &mut meta,
        &format!("SELECT CAST(order_id AS CHAR) FROM `{tp}items`"),
    )
    .await;
    assert_eq!(order.as_deref(), Some("7"));
    // The string default with a quote round-tripped through MODIFY / ADD.
    let status_default = query_single(
        &mut meta,
        &format!(
            "SELECT COLUMN_DEFAULT FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{tp}users' AND COLUMN_NAME = 'status'"
        ),
    )
    .await;
    assert_eq!(status_default.as_deref(), Some("it's active"));
}

// ---------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------

struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "invoke_db_diff_it_{label}_{}_{}.db",
            std::process::id(),
            unique_suffix()
        ));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut s = self.0.as_os_str().to_os_string();
            s.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(s));
        }
    }
}

#[tokio::test]
async fn diff_it_sqlite_round_trip() {
    let driver = db_sqlite::SqliteDriver::new();
    let creds = Credentials::default();
    let src_file = TempDb::new("src");
    let dst_file = TempDb::new("dst");
    let src_cfg = db_sqlite::connection_config_from_path(src_file.path(), false);
    let dst_cfg = db_sqlite::connection_config_from_path(dst_file.path(), false);
    let mut src_s = driver
        .open_session(&src_cfg, &creds)
        .await
        .expect("src session");
    let mut dst_s = driver
        .open_session(&dst_cfg, &creds)
        .await
        .expect("dst session");

    for sql in [
        "CREATE TABLE diff_users (id INTEGER PRIMARY KEY, email VARCHAR(120) NOT NULL, \
         status TEXT DEFAULT 'it''s active', created_at TEXT DEFAULT CURRENT_TIMESTAMP)",
        "CREATE TABLE diff_orders (id INTEGER PRIMARY KEY, \
         user_id INTEGER NOT NULL REFERENCES diff_users(id), \
         amount NUMERIC(12,2) NOT NULL DEFAULT 0, note TEXT)",
        "CREATE TABLE diff_new_tbl (a INTEGER, b INTEGER, \"Odd \"\"Name\"\"\" TEXT, PRIMARY KEY (a, b))",
        "CREATE TABLE diff_simple (id INTEGER PRIMARY KEY, keep TEXT, added_col INTEGER DEFAULT 5)",
        "CREATE VIEW diff_v_src AS SELECT id, email FROM diff_users",
    ] {
        exec(&mut src_s, sql).await;
    }
    for sql in [
        "CREATE TABLE diff_users (id INTEGER PRIMARY KEY, email VARCHAR(200), status TEXT, legacy INTEGER)",
        "CREATE TABLE diff_orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, \
         amount NUMERIC(10,2) NOT NULL, extra TEXT)",
        "CREATE TABLE diff_simple (id INTEGER PRIMARY KEY, keep TEXT, dropme TEXT)",
        "CREATE TABLE diff_old (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES diff_users(id))",
        "CREATE VIEW diff_v_dst AS SELECT 1 AS one",
        "INSERT INTO diff_users (id, email, status) VALUES (1, 'kept@example.com', 'x')",
        "INSERT INTO diff_orders (id, user_id, amount) VALUES (7, 1, 9.5)",
        "INSERT INTO diff_simple (id, keep, dropme) VALUES (1, 'k', 'd')",
    ] {
        exec(&mut dst_s, sql).await;
    }

    let mut src_meta = driver
        .open_metadata_session(&src_cfg, &creds)
        .await
        .expect("src meta");
    let mut dst_meta = driver
        .open_metadata_session(&dst_cfg, &creds)
        .await
        .expect("dst meta");
    let source = load_cache(&mut src_meta, "main").await;
    let target = load_cache(&mut dst_meta, "main").await;
    let opts = DiffOptions::new(DbEngine::Sqlite, DbEngine::Sqlite);
    let diff = diff_schemas(&source, "main", &target, "main", &opts);
    assert_first_diff_shape(&diff, "diff_");

    let stmts = render_diff_sql(
        &diff,
        DbEngine::Sqlite,
        &RenderOptions::with_destructive(true),
    );
    let rebuilt: std::collections::BTreeSet<&str> = stmts
        .iter()
        .filter(|s| s.kind == DiffStatementKind::RebuildTable)
        .filter_map(|s| s.table.as_deref())
        .collect();
    assert_eq!(
        rebuilt.into_iter().collect::<Vec<_>>(),
        ["diff_orders", "diff_users"]
    );
    assert!(
        stmts
            .iter()
            .any(|s| s.sql == r#"ALTER TABLE "main"."diff_simple" DROP COLUMN "dropme""#)
    );
    assert!(stmts.iter().any(|s| {
        s.sql
            .starts_with(r#"ALTER TABLE "main"."diff_simple" ADD COLUMN "added_col""#)
    }));
    // Safe mode (no destructive): only the simple ADD COLUMN / CREATE TABLE remain.
    let safe = render_diff_sql(&diff, DbEngine::Sqlite, &RenderOptions::default());
    assert!(
        safe.iter()
            .all(|s| !s.destructive && s.kind != DiffStatementKind::Pragma)
    );

    apply_diff(&mut dst_s, &diff, DbEngine::Sqlite).await;

    let mut dst_meta = driver
        .open_metadata_session(&dst_cfg, &creds)
        .await
        .expect("dst meta 2");
    let target = load_cache(&mut dst_meta, "main").await;
    let again = diff_schemas(&source, "main", &target, "main", &opts);
    assert_only_manual_views_left(&again, "diff_v_src");

    // Rebuild copied the common columns.
    assert_eq!(
        query_single(&mut dst_meta, "SELECT email FROM diff_users WHERE id = 1")
            .await
            .as_deref(),
        Some("kept@example.com")
    );
    assert_eq!(
        query_single(
            &mut dst_meta,
            "SELECT user_id FROM diff_orders WHERE id = 7"
        )
        .await
        .as_deref(),
        Some("1")
    );
    assert_eq!(
        query_single(
            &mut dst_meta,
            "SELECT added_col FROM diff_simple WHERE id = 1"
        )
        .await
        .as_deref(),
        Some("5")
    );
    assert!(
        query_single(
            &mut dst_meta,
            "SELECT name FROM sqlite_master WHERE name LIKE '_diff_new_%'"
        )
        .await
        .is_none(),
        "no temp tables left behind"
    );
    // FK enforcement state restored by the trailing PRAGMA on the applying session.
    let _ = src_s.close().await;
    let _ = dst_s.close().await;
}
