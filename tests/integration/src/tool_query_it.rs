//! Phase 7 shared contract: `MetadataSession::query_text` on live Postgres
//! (`DATABASE_URL`), MySQL (`MYSQL_URL`) and SQLite (always).

use db_core::driver::{DbDriver, MetadataSession, TextQueryOptions};

fn opts(rollback_after: bool) -> TextQueryOptions {
    TextQueryOptions {
        max_rows: 2,
        rollback_after,
    }
}

async fn check_contract(meta: &mut dyn MetadataSession, label: &str, create: &str, table: &str) {
    // Columns, NULL and truncation at max_rows.
    let r = meta
        .query_text(
            "SELECT 1 AS a, NULL AS b UNION ALL SELECT 2, 'x' UNION ALL SELECT 3, 'y'",
            opts(false),
        )
        .await
        .unwrap_or_else(|e| panic!("[{label}] select: {e}"));
    assert_eq!(r.columns.len(), 2, "[{label}]");
    assert_eq!(r.len(), 2, "[{label}] truncated to max_rows");
    assert_eq!(
        r.get(0, "A"),
        Some("1"),
        "[{label}] case-insensitive column"
    );
    assert_eq!(r.get(0, "b"), None, "[{label}] NULL");
    assert_eq!(r.get(1, "b"), Some("x"), "[{label}]");

    // rollback_after: a write inside the tool query never persists.
    meta.query_text(&format!("DROP TABLE IF EXISTS {table}"), opts(false))
        .await
        .unwrap();
    meta.query_text(create, opts(false)).await.unwrap();
    meta.query_text(&format!("INSERT INTO {table} VALUES (1)"), opts(true))
        .await
        .unwrap_or_else(|e| panic!("[{label}] insert in rollback tx: {e}"));
    let count = meta
        .query_text(&format!("SELECT COUNT(*) AS n FROM {table}"), opts(false))
        .await
        .unwrap();
    assert_eq!(count.get(0, "n"), Some("0"), "[{label}] rolled back");
    meta.query_text(&format!("DROP TABLE {table}"), opts(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn sqlite_query_text_contract() {
    let path = std::env::temp_dir().join(format!("invoke-db-toolq-{}.sqlite", std::process::id()));
    let cfg = db_core::driver::ConnectionConfig {
        engine: db_core::driver::DbEngine::Sqlite,
        endpoint: None,
        file_path: Some(path.to_string_lossy().into_owned()),
        database: String::new(),
        username: String::new(),
        ssl_mode: db_core::driver::SslMode::Disable,
        connect_timeout_ms: 5_000,
        read_only: false,
    };
    let driver = db_sqlite::SqliteDriver::new();
    let mut meta = driver
        .open_metadata_session(&cfg, &Default::default())
        .await
        .unwrap();
    check_contract(
        meta.as_mut(),
        "sqlite",
        "CREATE TABLE toolq_t (id INTEGER)",
        "toolq_t",
    )
    .await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn pg_query_text_contract() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::tool_query_it] skipping pg: DATABASE_URL not set");
        return;
    };
    let (cfg, creds) = db_pg::connection_config_from_url(&url).unwrap();
    let mut meta = db_pg::PgDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    check_contract(
        meta.as_mut(),
        "pg",
        "CREATE TABLE toolq_t (id INT)",
        "toolq_t",
    )
    .await;
}

#[tokio::test]
async fn mysql_query_text_contract() {
    let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::tool_query_it] skipping mysql: MYSQL_URL not set");
        return;
    };
    let (cfg, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    let mut meta = db_mysql::MysqlDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    check_contract(
        meta.as_mut(),
        "mysql",
        "CREATE TABLE toolq_t (id INT) ENGINE=InnoDB",
        "toolq_t",
    )
    .await;
}
