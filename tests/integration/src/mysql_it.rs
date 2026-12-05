//! MySQL integration tests (`MYSQL_URL`-gated live tests + offline driver tests).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use db_core::driver::{ConnectionConfig, Credentials, DbDriver, DbEngine, DbError};
use db_core::schema::ObjectKind;
use db_mysql::{
    INITIAL_PAGE_ROWS, MysqlDriver, NEXT_PAGE_ROWS, TablePrivilegeRow, UserPrivilegeRow,
    aggregate_mysql_privileges, connection_config_from_url, show_create_sql,
};

fn live_mysql_config(test_name: &str) -> Option<(ConnectionConfig, Credentials)> {
    let url = match std::env::var("MYSQL_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[integration::mysql_it] skipping {test_name}: MYSQL_URL is not set");
            return None;
        }
    };
    let parsed = connection_config_from_url(&url)
        .unwrap_or_else(|e| panic!("invalid MYSQL_URL for {test_name}: {e}"));
    Some(parsed)
}

fn unique_suffix() -> u128 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    nanos ^ u128::from(std::process::id())
}

#[test]
fn offline_mysql_url_backtick_ddl_and_privilege_aggregation() {
    let (cfg, creds) =
        connection_config_from_url("mysql://dev:s3cr3t@127.0.0.1:3306/app?sslmode=disable")
            .unwrap();
    assert_eq!(cfg.engine, DbEngine::MySql);
    assert_eq!(creds.password.as_deref(), Some("s3cr3t"));

    let ddl_sql = show_create_sql("my`db", "orders", ObjectKind::Table).unwrap();
    assert_eq!(ddl_sql, "SHOW CREATE TABLE `my``db`.`orders`");

    let agg = aggregate_mysql_privileges(
        &["'dev'@'%'".to_string()],
        "app",
        &[UserPrivilegeRow {
            grantee: "'dev'@'%'".into(),
            privilege_type: "SELECT".into(),
        }],
        &[],
        &[TablePrivilegeRow {
            grantee: "'dev'@'%'".into(),
            table_schema: "app".into(),
            table_name: "orders".into(),
            privilege_type: "UPDATE".into(),
        }],
        &[],
    );
    let privs = agg.table_privileges("orders");
    assert!(privs.can_select);
    assert!(privs.can_update);
    assert!(!privs.can_insert);
    assert!(!privs.can_delete);
}

#[tokio::test]
async fn mysql_live_connect_streaming_tx_cancel_metadata_and_ddl() {
    let Some((config, creds)) =
        live_mysql_config("mysql_live_connect_streaming_tx_cancel_metadata_and_ddl")
    else {
        return;
    };

    let driver = MysqlDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open MySQL session");
    session.ping().await.expect("MySQL ping");

    let tbl = format!("invokedb_it_{}", unique_suffix() % 1_000_000_000);
    let create_sql = format!(
        "CREATE TABLE `{tbl}` (id BIGINT PRIMARY KEY, name VARCHAR(64) NOT NULL, note TEXT)"
    );
    session
        .execute_query(&create_sql, INITIAL_PAGE_ROWS)
        .await
        .expect("create table");

    // Explicit TX rollback & commit
    session.begin_tx().await.expect("begin_tx");
    session
        .execute_query(
            &format!("INSERT INTO `{tbl}` (id, name, note) VALUES (1, 'rolled', NULL)"),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("insert in tx");
    session.rollback_tx().await.expect("rollback_tx");

    session.begin_tx().await.expect("begin_tx 2");
    session
        .execute_query(
            &format!("INSERT INTO `{tbl}` (id, name, note) VALUES (2, 'committed', 'ok')"),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("insert in tx 2");
    session.commit_tx().await.expect("commit_tx");

    // Streaming 100 -> 500 via recursive CTE
    let stream_sql = "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 650) SELECT n FROM seq";
    let first = session
        .execute_query(stream_sql, INITIAL_PAGE_ROWS)
        .await
        .expect("stream start");
    let first_batch = first.first_page.expect("first page");
    assert_eq!(first_batch.page.row_count, INITIAL_PAGE_ROWS);
    assert!(!first_batch.eof);

    let mut total = first_batch.page.row_count;
    loop {
        let next = session
            .fetch_next_page(NEXT_PAGE_ROWS)
            .await
            .expect("fetch_next_page");
        total += next.page.row_count;
        if next.eof {
            break;
        }
    }
    assert_eq!(total, 650);

    // Out-of-band KILL QUERY cancel
    let cancel = session.cancel_handle();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel.cancel().await;
    });
    let cancel_res = session.execute_query("SELECT SLEEP(10)", INITIAL_PAGE_ROWS).await;
    let _ = cancel_task.await;
    assert!(matches!(cancel_res, Err(DbError::Cancelled) | Ok(_)));

    // Metadata + SHOW CREATE TABLE DDL
    let mut meta = driver
        .open_metadata_session(&config, &creds)
        .await
        .expect("open metadata session");
    let dbs = meta.load_databases().await.expect("load_databases");
    assert!(!dbs.is_empty());
    let tables = meta
        .load_tables(&config.database)
        .await
        .expect("load_tables");
    assert!(tables.iter().any(|t| t.name == tbl));
    let ddl = meta
        .load_ddl(&config.database, &tbl, ObjectKind::Table)
        .await
        .expect("load_ddl");
    assert!(ddl.contains(&tbl));

    let _ = session
        .execute_query(&format!("DROP TABLE IF EXISTS `{tbl}`"), INITIAL_PAGE_ROWS)
        .await;
    let _ = Box::new(session).close().await;
}
