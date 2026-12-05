//! Live SQLite integration tests (in-memory and real files — run live on Linux VPS and Windows).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use db_core::driver::{Credentials, DbDriver, DbEngine, DbError};
use db_core::schema::{ObjectKind, SchemaCache, TablePrivileges};
use db_core::storage::{CellKind, ColumnData, ResultTable};
use db_sqlite::{
    INITIAL_PAGE_ROWS, NEXT_PAGE_ROWS, SqliteDriver, connection_config_from_path,
    is_file_read_only,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII temp SQLite database file guard that restores write permissions before
/// deleting the database file (and any SQLite sidecar files) on drop.
struct TempSqliteFile {
    path: PathBuf,
}

impl TempSqliteFile {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("invoke_db_sqlite_it_{label}_{pid}_{id}.db"));
        Self::remove_if_exists(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn path_string(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    #[allow(clippy::permissions_set_readonly_false)]
    fn set_readonly(&self, readonly: bool) {
        let mut perms = fs::metadata(&self.path)
            .expect("temp SQLite file metadata")
            .permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(&self.path, perms).expect("set temp SQLite file permissions");
    }

    #[allow(clippy::permissions_set_readonly_false)]
    fn remove_if_exists(path: &Path) {
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
            let _ = fs::remove_file(path);
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = fs::remove_file(PathBuf::from(sidecar));
        }
    }
}

impl Drop for TempSqliteFile {
    fn drop(&mut self) {
        Self::remove_if_exists(&self.path);
    }
}

#[tokio::test]
async fn sqlite_in_memory_and_file_metadata_and_ddl() {
    let driver = SqliteDriver::new();
    assert_eq!(driver.engine(), DbEngine::Sqlite);
    let creds = Credentials::default();

    // 1. In-memory connect + ping + basic DDL/DML
    let mem_cfg = connection_config_from_path(":memory:", false);
    let mut mem_session = driver
        .open_session(&mem_cfg, &creds)
        .await
        .expect("open in-memory SQLite session");
    assert_eq!(mem_session.engine(), DbEngine::Sqlite);
    mem_session.ping().await.expect("in-memory ping");
    let create_res = mem_session
        .execute_query("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", INITIAL_PAGE_ROWS)
        .await
        .expect("create table in-memory");
    assert_eq!(create_res.affected_rows, Some(0));
    assert!(create_res.first_page.is_none());
    let ins_res = mem_session
        .execute_query("INSERT INTO notes (id, body) VALUES (1, 'hello')", INITIAL_PAGE_ROWS)
        .await
        .expect("insert in-memory");
    assert_eq!(ins_res.affected_rows, Some(1));
    mem_session.close().await.expect("close in-memory session");

    // 2. Real temp file: PK, composite FK, index, trigger, view + MetadataSession + DDL
    let temp = TempSqliteFile::new("meta_ddl");
    assert!(!is_file_read_only(temp.path()));

    let file_cfg = connection_config_from_path(temp.path_string(), false);
    let mut session = driver
        .open_session(&file_cfg, &creds)
        .await
        .expect("open file SQLite session");
    session.ping().await.expect("file ping");

    for ddl in [
        "CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            email TEXT NOT NULL DEFAULT '',
            bio TEXT
        )",
        "CREATE TABLE orders (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            total REAL NOT NULL,
            FOREIGN KEY (user_id) REFERENCES users (id)
        )",
        "CREATE INDEX idx_orders_user_id ON orders (user_id)",
        "CREATE TRIGGER trg_orders_touch AFTER INSERT ON orders BEGIN SELECT 1; END",
        "CREATE VIEW user_orders_view AS
         SELECT u.id AS user_id, o.id AS order_id, o.total
         FROM users u JOIN orders o ON o.user_id = u.id",
    ] {
        session
            .execute_query(ddl, INITIAL_PAGE_ROWS)
            .await
            .expect("execute setup DDL");
    }

    let mut meta = driver
        .open_metadata_session(&file_cfg, &creds)
        .await
        .expect("open SQLite metadata session");

    let databases = meta.load_databases().await.expect("load_databases");
    assert!(
        databases.iter().any(|d| d.name == "main"),
        "expected 'main' in {databases:?}"
    );

    let schemas = meta
        .load_schemas(&file_cfg.database)
        .await
        .expect("load_schemas");
    let main_schema = schemas
        .iter()
        .find(|s| s.name == "main")
        .expect("main schema present");
    assert_eq!(main_schema.tables, vec!["orders", "users"]);
    assert_eq!(main_schema.views, vec!["user_orders_view"]);

    let tables = meta.load_tables("main").await.expect("load_tables");
    assert_eq!(tables.len(), 3);

    let users = tables.iter().find(|t| t.name == "users").expect("users table");
    assert_eq!(users.kind, ObjectKind::Table);
    assert_eq!(users.privileges, TablePrivileges::all());
    assert_eq!(users.columns.len(), 3);
    assert_eq!(users.columns[0].name, "id");
    assert!(users.columns[0].is_primary_key);
    assert_eq!(users.columns[0].ordinal, 1);
    assert_eq!(users.columns[1].name, "email");
    assert!(!users.columns[1].nullable);
    assert_eq!(users.columns[1].default_expr.as_deref(), Some("''"));
    assert_eq!(users.columns[2].name, "bio");
    assert!(users.columns[2].nullable);

    let orders = tables
        .iter()
        .find(|t| t.name == "orders")
        .expect("orders table");
    assert_eq!(orders.privileges, TablePrivileges::all());
    assert_eq!(orders.foreign_keys.len(), 1);
    let fk = &orders.foreign_keys[0];
    assert_eq!(fk.source_schema, "main");
    assert_eq!(fk.source_table, "orders");
    assert_eq!(fk.source_columns, vec!["user_id"]);
    assert_eq!(fk.target_schema, "main");
    assert_eq!(fk.target_table, "users");
    assert_eq!(fk.target_columns, vec!["id"]);

    let view = tables
        .iter()
        .find(|t| t.name == "user_orders_view")
        .expect("view metadata");
    assert_eq!(view.kind, ObjectKind::View);
    assert_eq!(view.privileges, TablePrivileges::read_only());

    // Populate SchemaCache to verify end-to-end integration with db-core's catalog.
    let mut cache = SchemaCache::new();
    for db in databases {
        cache.upsert_database(db);
    }
    for s in schemas {
        cache.upsert_schema(s);
    }
    cache.upsert_tables_batch(tables);
    assert_eq!(cache.incoming_fks("main", "users").len(), 1);
    assert_eq!(cache.table_privileges("main", "orders"), Some(TablePrivileges::all()));
    assert_eq!(
        cache.table_privileges("main", "user_orders_view"),
        Some(TablePrivileges::read_only())
    );

    // Verify load_ddl returns CREATE TABLE + CREATE INDEX + CREATE TRIGGER cleanly.
    let orders_ddl = meta
        .load_ddl("main", "orders", ObjectKind::Table)
        .await
        .expect("load orders DDL");
    assert!(orders_ddl.contains("CREATE TABLE orders"), "{orders_ddl}");
    assert!(
        orders_ddl.contains("CREATE INDEX idx_orders_user_id"),
        "{orders_ddl}"
    );
    assert!(
        orders_ddl.contains("CREATE TRIGGER trg_orders_touch"),
        "{orders_ddl}"
    );
    assert!(orders_ddl.ends_with(';'));

    let view_ddl = meta
        .load_ddl("main", "user_orders_view", ObjectKind::View)
        .await
        .expect("load view DDL");
    assert!(view_ddl.contains("CREATE VIEW user_orders_view"), "{view_ddl}");
    assert!(view_ddl.ends_with(';'));

    drop(meta);
    session.close().await.expect("close file session");
}

#[tokio::test]
async fn sqlite_streaming_pagination_100_500_500_150_and_dynamic_types() {
    let driver = SqliteDriver::new();
    let cfg = connection_config_from_path(":memory:", false);
    let mut session = driver
        .open_session(&cfg, &Credentials::default())
        .await
        .expect("open session");

    // Create a table with an INTEGER-declared column that intentionally stores
    // mixed SQLite dynamic types (int, text, real, blob, NULL) to verify dynamic-type safety.
    session
        .execute_query(
            "CREATE TABLE dyn_mix (id INTEGER PRIMARY KEY, dynamic_col INTEGER)",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("create dyn_mix");
    for sql in [
        "INSERT INTO dyn_mix VALUES (1, 100)",
        "INSERT INTO dyn_mix VALUES (2, 'text-in-int-col')",
        "INSERT INTO dyn_mix VALUES (3, 3.14)",
        "INSERT INTO dyn_mix VALUES (4, NULL)",
        "INSERT INTO dyn_mix VALUES (5, X'CAFE')",
    ] {
        session
            .execute_query(sql, INITIAL_PAGE_ROWS)
            .await
            .expect("insert dyn_mix");
    }

    let mix_res = session
        .execute_query("SELECT id, dynamic_col FROM dyn_mix ORDER BY id", INITIAL_PAGE_ROWS)
        .await
        .expect("query dyn_mix");
    let mix_batch = mix_res.first_page.expect("first page");
    assert!(mix_batch.eof);
    assert_eq!(mix_batch.page.row_count, 5);
    assert!(matches!(mix_batch.page.columns[0], ColumnData::Int64 { .. }));
    assert!(matches!(mix_batch.page.columns[1], ColumnData::Text { .. }));
    assert_eq!(mix_batch.page.full_value_text(0, 1).as_deref(), Some("100"));
    assert_eq!(
        mix_batch.page.full_value_text(1, 1).as_deref(),
        Some("text-in-int-col")
    );
    assert_eq!(mix_batch.page.full_value_text(2, 1).as_deref(), Some("3.14"));
    assert_eq!(mix_batch.page.full_value_text(3, 1), None);
    assert_eq!(
        mix_batch.page.full_value_text(4, 1).as_deref(),
        Some("\\xcafe")
    );

    // Stream 1,250 rows via recursive CTE: 100 -> 500 -> 500 -> 150 (EOF).
    let sql = "WITH RECURSIVE cnt(n) AS (
                   SELECT 1
                   UNION ALL
                   SELECT n + 1 FROM cnt WHERE n < 1250
               )
               SELECT
                   n AS id,
                   n * 0.5 AS ratio,
                   'row_' || n AS label,
                   CASE WHEN n % 10 = 0 THEN NULL ELSE 'val_' || n END AS maybe_text,
                   CASE WHEN n % 25 = 0 THEN NULL ELSE zeroblob(4) END AS payload,
                   CASE WHEN n % 2 = 0 THEN n ELSE 'odd_' || n END AS mixed_dyn
               FROM cnt";

    let first = session
        .execute_query(sql, INITIAL_PAGE_ROWS)
        .await
        .expect("execute recursive CTE");
    let schema = first.schema.expect("schema");
    assert_eq!(schema.columns.len(), 6);
    assert_eq!(schema.columns[0].name, "id");

    let mut table = ResultTable::new();
    table.set_schema(schema.columns);

    let batch1 = first.first_page.expect("page 1");
    assert_eq!(batch1.page.row_count, 100);
    assert!(!batch1.eof);
    assert!(matches!(batch1.page.columns[0], ColumnData::Int64 { .. }));
    assert!(matches!(batch1.page.columns[1], ColumnData::Float64 { .. }));
    assert!(matches!(batch1.page.columns[2], ColumnData::Text { .. }));
    assert!(matches!(batch1.page.columns[4], ColumnData::Bytes { .. }));
    assert!(matches!(batch1.page.columns[5], ColumnData::Text { .. }));
    table.push_page(batch1.page);

    let batch2 = session
        .fetch_next_page(NEXT_PAGE_ROWS)
        .await
        .expect("page 2");
    assert_eq!(batch2.page.row_count, 500);
    assert!(!batch2.eof);
    table.push_page(batch2.page);

    let batch3 = session
        .fetch_next_page(NEXT_PAGE_ROWS)
        .await
        .expect("page 3");
    assert_eq!(batch3.page.row_count, 500);
    assert!(!batch3.eof);
    table.push_page(batch3.page);

    let batch4 = session
        .fetch_next_page(NEXT_PAGE_ROWS)
        .await
        .expect("page 4");
    assert_eq!(batch4.page.row_count, 150);
    assert!(batch4.eof);
    table.push_page(batch4.page);

    assert_eq!(table.row_count(), 1_250);
    assert_eq!(table.page_count(), 4);

    // Spot-check values across all 4 streamed pages.
    assert_eq!(table.full_value_text(0, 0).as_deref(), Some("1"));
    assert_eq!(table.full_value_text(0, 1).as_deref(), Some("0.5"));
    assert_eq!(table.full_value_text(0, 2).as_deref(), Some("row_1"));
    assert_eq!(table.full_value_text(0, 5).as_deref(), Some("odd_1"));
    assert_eq!(table.raw_bytes(0, 4), Some(&[0u8, 0, 0, 0][..]));

    // Row 9 (n=10): maybe_text is NULL, mixed_dyn is "10".
    assert_eq!(table.full_value_text(9, 3), None);
    assert_eq!(table.full_value_text(9, 5).as_deref(), Some("10"));

    // Row 24 (n=25): payload BLOB is NULL.
    assert_eq!(table.raw_bytes(24, 4), None);

    // Last row (n=1250): in page 4.
    assert_eq!(table.full_value_text(1249, 0).as_deref(), Some("1250"));
    assert_eq!(table.full_value_text(1249, 1).as_deref(), Some("625"));
    assert_eq!(table.full_value_text(1249, 2).as_deref(), Some("row_1250"));
    assert_eq!(table.full_value_text(1249, 3), None);

    let mut preview = String::new();
    assert_eq!(table.format_cell_into(0, 4, 64, &mut preview), CellKind::Blob);
    assert_eq!(preview, "[BLOB 4 B]");

    // Verify releasing an active portal mid-stream and preempting with a new query both work.
    let partial = session
        .execute_query(sql, 10)
        .await
        .expect("start partial stream");
    assert!(!partial.first_page.expect("partial page").eof);
    session.release_portal().await.expect("release portal");

    let preempted = session
        .execute_query(sql, 10)
        .await
        .expect("start preempted stream");
    assert!(!preempted.first_page.expect("preempted page").eof);
    let ping_res = session.ping().await;
    assert!(ping_res.is_ok(), "preempting open portal with ping failed: {ping_res:?}");

    session.close().await.expect("close session");
}

#[tokio::test]
async fn sqlite_explicit_transactions_rollback_and_commit() {
    let temp = TempSqliteFile::new("tx");
    let driver = SqliteDriver::new();
    let cfg = connection_config_from_path(temp.path_string(), false);
    let creds = Credentials::default();

    let mut session = driver
        .open_session(&cfg, &creds)
        .await
        .expect("open tx session");
    session
        .execute_query(
            "CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL)",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("create ledger");

    // Rollback discards uncommitted row.
    session.begin_tx().await.expect("begin tx 1");
    session
        .execute_query("INSERT INTO ledger (id, amount) VALUES (1, 500)", INITIAL_PAGE_ROWS)
        .await
        .expect("insert in tx 1");
    session.rollback_tx().await.expect("rollback tx 1");

    let after_rb = session
        .execute_query("SELECT COUNT(*) FROM ledger", INITIAL_PAGE_ROWS)
        .await
        .expect("count after rollback");
    assert_eq!(
        after_rb
            .first_page
            .expect("page")
            .page
            .full_value_text(0, 0)
            .as_deref(),
        Some("0")
    );

    // Commit persists row permanently.
    session.begin_tx().await.expect("begin tx 2");
    session
        .execute_query("INSERT INTO ledger (id, amount) VALUES (2, 750)", INITIAL_PAGE_ROWS)
        .await
        .expect("insert in tx 2");
    session.commit_tx().await.expect("commit tx 2");
    session.close().await.expect("close writer session");

    // Re-open in a fresh session to confirm durability on disk.
    let mut reader = driver
        .open_session(&cfg, &creds)
        .await
        .expect("open reader session");
    let rows = reader
        .execute_query("SELECT id, amount FROM ledger ORDER BY id", INITIAL_PAGE_ROWS)
        .await
        .expect("select committed rows");
    let page = rows.first_page.expect("page").page;
    assert_eq!(page.row_count, 1);
    assert_eq!(page.full_value_text(0, 0).as_deref(), Some("2"));
    assert_eq!(page.full_value_text(0, 1).as_deref(), Some("750"));
    reader.close().await.expect("close reader session");
}

#[tokio::test]
async fn sqlite_read_only_file_detection_disables_edits_and_rejects_writes() {
    let temp = TempSqliteFile::new("readonly");
    let driver = SqliteDriver::new();
    let creds = Credentials::default();

    // Seed a writable SQLite file first.
    let cfg = connection_config_from_path(temp.path_string(), false);
    let mut writer = driver
        .open_session(&cfg, &creds)
        .await
        .expect("open writable session");
    writer
        .execute_query(
            "CREATE TABLE secrets (id INTEGER PRIMARY KEY, label TEXT NOT NULL)",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("create table");
    writer
        .execute_query("INSERT INTO secrets (id, label) VALUES (1, 'locked')", INITIAL_PAGE_ROWS)
        .await
        .expect("seed row");
    writer.close().await.expect("close writable session");

    // Mark file read-only on disk (mode 0o444 on Unix / FILE_ATTRIBUTE_READONLY on Windows).
    temp.set_readonly(true);
    assert!(
        is_file_read_only(temp.path()),
        "expected is_file_read_only to return true for read-only file"
    );

    // Open with config.read_only = false; driver MUST auto-detect read-only file!
    let auto_ro_cfg = connection_config_from_path(temp.path_string(), false);
    let mut meta = driver
        .open_metadata_session(&auto_ro_cfg, &creds)
        .await
        .expect("open read-only metadata session");
    let tables = meta.load_tables("main").await.expect("load_tables on ro db");
    let secrets = tables
        .iter()
        .find(|t| t.name == "secrets")
        .expect("secrets table");
    assert_eq!(
        secrets.privileges,
        TablePrivileges::read_only(),
        "read-only SQLite file must report TablePrivileges::read_only()"
    );
    drop(meta);

    let mut ro_session = driver
        .open_session(&auto_ro_cfg, &creds)
        .await
        .expect("open read-only query session");

    // Reads must succeed.
    let sel = ro_session
        .execute_query("SELECT label FROM secrets WHERE id = 1", INITIAL_PAGE_ROWS)
        .await
        .expect("SELECT on read-only DB must succeed");
    assert_eq!(
        sel.first_page
            .expect("page")
            .page
            .full_value_text(0, 0)
            .as_deref(),
        Some("locked")
    );

    // Writes (INSERT & UPDATE) must return DbError::PermissionDenied.
    let ins_err = ro_session
        .execute_query("INSERT INTO secrets (id, label) VALUES (2, 'nope')", INITIAL_PAGE_ROWS)
        .await
        .expect_err("INSERT on read-only DB must fail");
    assert!(
        matches!(ins_err, DbError::PermissionDenied(_)),
        "expected DbError::PermissionDenied for INSERT, got {ins_err:?}"
    );

    let upd_err = ro_session
        .execute_query("UPDATE secrets SET label = 'mutated' WHERE id = 1", INITIAL_PAGE_ROWS)
        .await
        .expect_err("UPDATE on read-only DB must fail");
    assert!(
        matches!(upd_err, DbError::PermissionDenied(_)),
        "expected DbError::PermissionDenied for UPDATE, got {upd_err:?}"
    );

    ro_session.close().await.expect("close read-only session");
    // Restore write permission explicitly before TempSqliteFile::drop removes it.
    temp.set_readonly(false);
}

#[tokio::test]
async fn sqlite_cancel_handle_interrupts_heavy_recursive_cte() {
    let driver = SqliteDriver::new();
    let cfg = connection_config_from_path(":memory:", false);
    let mut session = driver
        .open_session(&cfg, &Credentials::default())
        .await
        .expect("open session");

    let cancel_handle = session.cancel_handle();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_handle.cancel().await
    });

    // Heavy recursive CTE that aggregates 50M rows unless interrupted.
    let heavy_sql = "WITH RECURSIVE r(x) AS (
                         SELECT 1
                         UNION ALL
                         SELECT x + 1 FROM r WHERE x < 50000000
                     )
                     SELECT SUM(x) FROM r";

    let err = session
        .execute_query(heavy_sql, INITIAL_PAGE_ROWS)
        .await
        .expect_err("heavy recursive CTE should be cancelled");
    assert!(
        matches!(err, DbError::Cancelled),
        "expected DbError::Cancelled, got {err:?}"
    );

    cancel_task
        .await
        .expect("cancel task joined")
        .expect("cancel call succeeded");

    // Session must remain usable after cancellation.
    session
        .ping()
        .await
        .expect("session should remain healthy after cancel");
    let post = session
        .execute_query("SELECT 42", INITIAL_PAGE_ROWS)
        .await
        .expect("post-cancel query should succeed");
    assert_eq!(
        post.first_page
            .expect("page")
            .page
            .full_value_text(0, 0)
            .as_deref(),
        Some("42")
    );

    session.close().await.expect("close session");
}
