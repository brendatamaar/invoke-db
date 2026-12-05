//! Live PostgreSQL integration tests for `db-pg`.
//!
//! Every live test is gated on the `DATABASE_URL` environment variable. When
//! `DATABASE_URL` is unset, live tests print a skip notice and return cleanly so
//! `cargo test --workspace` stays green in environments without PostgreSQL.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use db_core::driver::{ConnectionConfig, Credentials, DbDriver, DbEngine, DbError};
use db_core::schema::{ObjectKind, SchemaCache};
use db_core::session::{
    QueryId, SessionCore, SessionInput, SessionMode, SessionState, step as session_step,
};
use db_core::storage::ResultTable;
use db_pg::{
    INITIAL_PAGE_ROWS, NEXT_PAGE_ROWS, PgDriver, SessionDriverPayload, SessionEffectInterpreter,
    SessionEventBridge, connection_config_from_url,
};
use db_sql::dialect::{Dialect, quote_ident};
use db_transport::DirectTransport;

fn live_pg_config(test_name: &str) -> Option<(ConnectionConfig, Credentials)> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[integration::postgres] skipping {test_name}: DATABASE_URL is not set");
            return None;
        }
    };
    let parsed = connection_config_from_url(&url)
        .unwrap_or_else(|e| panic!("invalid DATABASE_URL for {test_name}: {e}"));
    Some(parsed)
}

fn unique_suffix() -> u128 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    nanos ^ u128::from(std::process::id())
}

#[tokio::test]
async fn offline_url_transport_and_channel_smoke() {
    let (cfg, creds) =
        connection_config_from_url("postgres://tester:pass@127.0.0.1:5432/invokedb?sslmode=disable")
            .unwrap();
    assert_eq!(cfg.engine, DbEngine::Postgres);
    assert_eq!(creds.password.as_deref(), Some("pass"));

    let driver = PgDriver::with_transport(Arc::new(DirectTransport::new()));
    assert_eq!(driver.engine(), DbEngine::Postgres);
    assert_eq!(driver.transport().label(), "direct");

    let quoted = quote_ident(Dialect::Postgres, "my_table").unwrap();
    assert_eq!(quoted, "\"my_table\"");

    let (tx, rx) = async_channel::bounded::<u32>(2);
    tx.send(42).await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), 42);
}

#[tokio::test]
async fn pg_connect_ping_and_portal_streaming_100_to_500() {
    let Some((config, creds)) = live_pg_config("pg_connect_ping_and_portal_streaming_100_to_500")
    else {
        return;
    };

    let driver = PgDriver::with_transport(Arc::new(DirectTransport::new()));
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");

    session.ping().await.expect("ping failed");

    let sql = "\
        SELECT \
            g AS id, \
            (g % 2 = 0) AS is_even, \
            (g::numeric / 100.0) AS amount, \
            jsonb_build_object('idx', g) AS payload, \
            decode('deadbeef', 'hex') AS blob, \
            '2026-01-02 03:04:05+00'::timestamptz AS ts \
        FROM generate_series(1, 750) AS g";

    let first = session
        .execute_query(sql, INITIAL_PAGE_ROWS)
        .await
        .expect("execute_query failed");

    let schema = first.schema.expect("expected result schema");
    assert_eq!(schema.columns.len(), 6);
    assert_eq!(schema.columns[0].name, "id");

    let first_batch = first.first_page.expect("expected first page");
    assert_eq!(first_batch.page.row_count, INITIAL_PAGE_ROWS);
    assert!(!first_batch.eof);

    let mut table = ResultTable::new();
    table.set_schema(schema.columns);
    table.push_page(first_batch.page);

    let second_batch = session
        .fetch_next_page(NEXT_PAGE_ROWS)
        .await
        .expect("second fetch_next_page failed");
    assert_eq!(second_batch.page.row_count, NEXT_PAGE_ROWS);
    assert!(!second_batch.eof);
    table.push_page(second_batch.page);

    let third_batch = session
        .fetch_next_page(NEXT_PAGE_ROWS)
        .await
        .expect("third fetch_next_page failed");
    assert_eq!(third_batch.page.row_count, 150);
    assert!(third_batch.eof);
    table.push_page(third_batch.page);

    assert_eq!(table.row_count(), 750);
    assert_eq!(table.cell_preview(0, 0, 64), "1");
    assert_eq!(table.cell_preview(0, 1, 64), "false");
    assert_eq!(table.cell_preview(0, 3, 64), "{\"idx\": 1}");
    assert_eq!(table.cell_preview(0, 4, 64), "[BLOB 4 B]");
    assert_eq!(table.cell_preview(749, 0, 64), "750");

    session.close().await.expect("close failed");
}

#[tokio::test]
async fn pg_out_of_band_cancel() {
    let Some((config, creds)) = live_pg_config("pg_out_of_band_cancel") else {
        return;
    };

    let driver = PgDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");
    let cancel = session.cancel_handle();

    let started = Instant::now();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel.cancel().await
    });

    let res = session
        .execute_query("SELECT pg_sleep(10)", INITIAL_PAGE_ROWS)
        .await;
    let elapsed = started.elapsed();

    cancel_task
        .await
        .expect("cancel task panicked")
        .expect("cancel call failed");

    assert!(
        matches!(res, Err(DbError::Cancelled)),
        "expected DbError::Cancelled, got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancel took too long: {elapsed:?}"
    );

    // Session must remain healthy after cancel.
    session.ping().await.expect("ping after cancel failed");
    session.close().await.expect("close failed");
}

#[tokio::test]
async fn pg_explicit_transaction_commit_and_rollback() {
    let Some((config, creds)) = live_pg_config("pg_explicit_transaction_commit_and_rollback")
    else {
        return;
    };

    let driver = PgDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");

    // Non-SELECT DDL outside explicit tx must execute without forcing READ ONLY.
    let ddl_res = session
        .execute_query(
            "CREATE TEMP TABLE invokedb_tx_test (id INT PRIMARY KEY, label TEXT NOT NULL)",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("CREATE TEMP TABLE failed");
    assert!(ddl_res.schema.is_none());
    assert!(ddl_res.first_page.is_none());
    assert!(ddl_res.affected_rows.is_some());

    // Explicit tx: insert + SELECT EOF inside tx + ROLLBACK -> changes discarded.
    session.begin_tx().await.expect("begin_tx failed");
    let ins = session
        .execute_query(
            "INSERT INTO invokedb_tx_test (id, label) VALUES (1, 'rolled_back')",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("insert in tx failed");
    assert_eq!(ins.affected_rows, Some(1));

    let in_tx_read = session
        .execute_query("SELECT id, label FROM invokedb_tx_test", INITIAL_PAGE_ROWS)
        .await
        .expect("select in tx failed");
    assert_eq!(in_tx_read.first_page.unwrap().page.row_count, 1);

    session.rollback_tx().await.expect("rollback_tx failed");

    let after_rb = session
        .execute_query("SELECT count(*) FROM invokedb_tx_test", INITIAL_PAGE_ROWS)
        .await
        .expect("count after rollback failed");
    assert_eq!(
        after_rb.first_page.unwrap().page.full_value_text(0, 0).as_deref(),
        Some("0")
    );

    // Explicit tx: insert + COMMIT -> changes persisted.
    session.begin_tx().await.expect("second begin_tx failed");
    let ins2 = session
        .execute_query(
            "INSERT INTO invokedb_tx_test (id, label) VALUES (2, 'committed')",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("second insert failed");
    assert_eq!(ins2.affected_rows, Some(1));
    session.commit_tx().await.expect("commit_tx failed");

    let after_commit = session
        .execute_query("SELECT label FROM invokedb_tx_test WHERE id = 2", INITIAL_PAGE_ROWS)
        .await
        .expect("select after commit failed");
    assert_eq!(
        after_commit
            .first_page
            .unwrap()
            .page
            .full_value_text(0, 0)
            .as_deref(),
        Some("committed")
    );

    session.close().await.expect("close failed");
}

#[tokio::test]
async fn pg_catalog_metadata_grants_and_ddl() {
    let Some((config, creds)) = live_pg_config("pg_catalog_metadata_grants_and_ddl") else {
        return;
    };

    let driver = PgDriver::new();
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");

    let schema_name = format!("invokedb_it_{}", unique_suffix());
    let q_schema = quote_ident(Dialect::Postgres, &schema_name).unwrap();

    let setup_stmts = [
        format!("CREATE SCHEMA {q_schema}"),
        format!(
            "CREATE TABLE {q_schema}.parents (\
                id BIGINT PRIMARY KEY, \
                name TEXT NOT NULL DEFAULT 'unnamed'\
            )"
        ),
        format!(
            "CREATE TABLE {q_schema}.children (\
                id BIGINT PRIMARY KEY, \
                parent_id BIGINT NOT NULL REFERENCES {q_schema}.parents(id), \
                note TEXT\
            )"
        ),
        format!("CREATE INDEX idx_children_parent ON {q_schema}.children (parent_id)"),
        format!(
            "CREATE VIEW {q_schema}.child_names AS \
             SELECT c.id, p.name FROM {q_schema}.children c JOIN {q_schema}.parents p ON p.id = c.parent_id"
        ),
        format!(
            "CREATE FUNCTION {q_schema}.double_val(x INT) RETURNS INT LANGUAGE SQL AS $$ SELECT x * 2 $$"
        ),
    ];
    for stmt in &setup_stmts {
        session
            .execute_query(stmt, INITIAL_PAGE_ROWS)
            .await
            .unwrap_or_else(|e| panic!("setup statement failed ({stmt}): {e}"));
    }

    let mut meta = driver
        .open_metadata_session(&config, &creds)
        .await
        .expect("open_metadata_session failed");

    let dbs = meta.load_databases().await.expect("load_databases failed");
    assert!(dbs.iter().any(|d| d.name == config.database));

    let schemas = meta
        .load_schemas(&config.database)
        .await
        .expect("load_schemas failed");
    let test_schema = schemas
        .iter()
        .find(|s| s.name == schema_name)
        .expect("created test schema missing from load_schemas");
    assert!(test_schema.tables.contains(&"parents".to_string()));
    assert!(test_schema.tables.contains(&"children".to_string()));
    assert!(test_schema.views.contains(&"child_names".to_string()));
    assert!(test_schema.functions.contains(&"double_val".to_string()));

    let tables = meta
        .load_tables(&schema_name)
        .await
        .expect("load_tables failed");
    let mut cache = SchemaCache::new();
    cache.upsert_tables_batch(tables);

    let children = cache
        .get_table(&schema_name, "children")
        .expect("children table missing");
    assert_eq!(children.kind, ObjectKind::Table);
    assert!(children.privileges.can_select);
    assert!(children.privileges.can_insert);
    assert!(children.columns.iter().any(|c| c.name == "id" && c.is_primary_key));
    assert_eq!(children.foreign_keys.len(), 1);
    assert_eq!(children.foreign_keys[0].target_table, "parents");
    assert_eq!(cache.incoming_fks(&schema_name, "parents").len(), 1);

    let view = cache
        .get_table(&schema_name, "child_names")
        .expect("child_names view missing");
    assert_eq!(view.kind, ObjectKind::View);

    let table_ddl = meta
        .load_ddl(&schema_name, "children", ObjectKind::Table)
        .await
        .expect("load_ddl(Table) failed");
    assert!(table_ddl.contains("CREATE TABLE"));
    assert!(table_ddl.contains("FOREIGN KEY"));
    assert!(table_ddl.contains("idx_children_parent"));

    let view_ddl = meta
        .load_ddl(&schema_name, "child_names", ObjectKind::View)
        .await
        .expect("load_ddl(View) failed");
    assert!(view_ddl.contains("CREATE OR REPLACE VIEW"));

    let fn_ddl = meta
        .load_ddl(&schema_name, "double_val", ObjectKind::Function)
        .await
        .expect("load_ddl(Function) failed");
    assert!(fn_ddl.contains("double_val"));

    let _ = session
        .execute_query(&format!("DROP SCHEMA IF EXISTS {q_schema} CASCADE"), INITIAL_PAGE_ROWS)
        .await;
    session.close().await.expect("close failed");
}

#[tokio::test]
async fn pg_session_effect_interpreter_end_to_end() {
    let Some((config, creds)) = live_pg_config("pg_session_effect_interpreter_end_to_end") else {
        return;
    };

    let driver = Arc::new(PgDriver::new());
    let mut interp = SessionEffectInterpreter::new(driver, config, creds);
    let bridge = SessionEventBridge::bounded(4);

    let (core, _) = session_step(
        &SessionCore::closed(),
        SessionInput::OpenTab(SessionMode::AutoCommit),
    );
    let (mut core, effs) = session_step(&core, SessionInput::ExecuteQuery);

    interp
        .execute_and_send(
            &effs,
            Some("SELECT g FROM generate_series(1, 250) AS g"),
            &bridge.tx,
        )
        .await
        .expect("execute_and_send failed");

    let out = bridge.rx.recv().await.expect("bridge recv failed");
    assert_eq!(
        out.feedback,
        vec![SessionInput::ReceivePage {
            qid: QueryId(1),
            count: INITIAL_PAGE_ROWS,
            eof: false,
        }]
    );
    assert!(matches!(
        out.payloads.first(),
        Some(SessionDriverPayload::QueryResult { .. })
    ));

    for fb in out.feedback {
        let (next, next_effs) = session_step(&core, fb);
        core = next;
        let _ = interp.execute_effects(&next_effs, None).await;
    }
    assert!(matches!(core.session, SessionState::StreamingReadOnly(_)));

    let (next, effs) = session_step(&core, SessionInput::RequestFetchNext);
    core = next;
    let out = interp.execute_effects(&effs, None).await;
    assert_eq!(
        out.feedback,
        vec![SessionInput::ReceivePage {
            qid: QueryId(1),
            count: 150,
            eof: true,
        }]
    );
    for fb in out.feedback {
        let (next, next_effs) = session_step(&core, fb);
        core = next;
        let _ = interp.execute_effects(&next_effs, None).await;
    }
    assert_eq!(core.session, SessionState::Idle);
    assert_eq!(core.grid.rows, 250);

    let (next, effs) = session_step(&core, SessionInput::RequestCloseTab);
    let _ = next;
    let _ = interp.execute_effects(&effs, None).await;
    assert!(!interp.has_session());
}
