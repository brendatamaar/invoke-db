//! Phase 7 end-to-end: the four tool view states driven through the real
//! `AppRuntimeHandle` (the same commands and events `app_view` routes), on
//! SQLite (always), Postgres (`DATABASE_URL`) and MySQL (`MYSQL_URL`).

use std::sync::Arc;
use std::time::Duration;

use db_core::driver::{ConnectionConfig, Credentials, DbEngine, SslMode, TextQueryOptions};
use db_core::schema::SchemaCache;
use invoke_db_app::credentials::InMemoryCredStore;
use invoke_db_app::diff_ui::{DiffEffect, DiffEndpoint, DiffSideId, DiffViewAction, DiffViewState};
use invoke_db_app::er_ui::ErViewState;
use invoke_db_app::explain_ui::ExplainViewState;
use invoke_db_app::monitor_ui::MonitorViewState;
use invoke_db_app::profiles::{PasswordPolicy, ProfileStore};
use invoke_db_app::runtime::{AppRuntimeHandle, RuntimeCommand, RuntimeEvent};

const PROFILE: &str = "p-tools";

async fn next_event(rt: &AppRuntimeHandle) -> RuntimeEvent {
    tokio::time::timeout(Duration::from_secs(30), rt.ev_rx.recv())
        .await
        .expect("runtime event timeout")
        .expect("runtime channel closed")
}

async fn next_tool_result(rt: &AppRuntimeHandle) -> RuntimeEvent {
    loop {
        let event = next_event(rt).await;
        if matches!(event, RuntimeEvent::ToolQueryResult { .. }) {
            return event;
        }
    }
}

async fn run_sql(rt: &AppRuntimeHandle, sql: &str) {
    assert!(rt.try_send(RuntimeCommand::RunToolQuery {
        request_id: 0,
        profile_id: PROFILE.into(),
        sql: sql.into(),
        opts: TextQueryOptions::default(),
    }));
    if let RuntimeEvent::ToolQueryResult { result, .. } = next_tool_result(rt).await {
        result.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

async fn exercise(label: &str, config: ConnectionConfig, creds: Credentials, schema: &str) {
    let engine = config.engine;
    let dir = std::env::temp_dir().join(format!("invoke-db-toolrt-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = AppRuntimeHandle::spawn(
        Arc::new(InMemoryCredStore::new()),
        ProfileStore::new(dir.join("profiles.json")),
    );
    assert!(rt.try_send(RuntimeCommand::ConnectProfile {
        profile_id: PROFILE.into(),
        config,
        prompt_password: creds.password,
        policy: PasswordPolicy::AlwaysAsk,
    }));
    loop {
        match next_event(&rt).await {
            RuntimeEvent::ProfileConnected { .. } => break,
            RuntimeEvent::ProfileConnectFailed { error, .. } => panic!("[{label}] {error}"),
            _ => {}
        }
    }

    run_sql(&rt, "DROP TABLE IF EXISTS toolrt_child").await;
    run_sql(&rt, "DROP TABLE IF EXISTS toolrt_parent").await;
    run_sql(&rt, "CREATE TABLE toolrt_parent (id INTEGER PRIMARY KEY)").await;
    run_sql(
        &rt,
        "CREATE TABLE toolrt_child (id INTEGER PRIMARY KEY, parent_id INTEGER, \
         FOREIGN KEY (parent_id) REFERENCES toolrt_parent (id))",
    )
    .await;

    // EXPLAIN: command from the view state, result routed back into it.
    let mut explain = ExplainViewState::new(engine);
    let command = explain
        .begin_command("SELECT * FROM toolrt_child", 100, PROFILE)
        .unwrap();
    assert!(rt.try_send(command));
    let event = next_tool_result(&rt).await;
    assert!(explain.apply_runtime_event(&event), "[{label}] routed");
    assert!(explain.error.is_none(), "[{label}] {:?}", explain.error);
    assert!(explain.plan.is_some(), "[{label}] plan");

    // Monitor: a refresh is a chain of tool queries.
    let mut monitor = MonitorViewState::new(PROFILE, engine);
    let mut next_id = 200u64;
    if engine == DbEngine::Sqlite {
        assert!(monitor.request_refresh(next_id).is_none());
        assert!(monitor.unsupported.is_some());
    } else {
        let mut command = monitor.request_refresh(next_id);
        let mut steps = 0;
        while let Some(cmd) = command {
            assert!(rt.try_send(cmd));
            let RuntimeEvent::ToolQueryResult {
                request_id,
                result,
                elapsed_ms,
                ..
            } = next_tool_result(&rt).await
            else {
                unreachable!();
            };
            command = monitor.on_tool_query_result(request_id, result, elapsed_ms, 1, || {
                next_id += 1;
                next_id
            });
            steps += 1;
            assert!(steps < 10, "[{label}] refresh chain does not terminate");
        }
        assert!(monitor.error.is_none(), "[{label}] {:?}", monitor.error);
        let snapshot = monitor.snapshot.as_ref().expect("snapshot");
        assert!(
            snapshot.sessions.iter().any(|s| s.is_self),
            "[{label}] own metadata connection is listed"
        );
    }

    // Diff: both sides load through LoadSchemaTables.
    let mut diff = DiffViewState::new();
    let endpoint = DiffEndpoint {
        profile_id: PROFILE.into(),
        profile_name: label.into(),
        engine,
        schema: schema.into(),
    };
    let mut requests = Vec::new();
    for side in [DiffSideId::Source, DiffSideId::Target] {
        if let DiffEffect::Load(load) = diff.apply(DiffViewAction::SetEndpoint {
            side,
            endpoint: endpoint.clone(),
        }) {
            requests = load;
        }
    }
    assert!(!requests.is_empty(), "[{label}] diff asks for tables");
    assert!(rt.try_send(RuntimeCommand::LoadSchemaTables {
        profile_id: PROFILE.into(),
        schema: schema.into(),
    }));
    let mut cache = SchemaCache::new();
    loop {
        match next_event(&rt).await {
            RuntimeEvent::TablesLoaded {
                profile_id,
                schema,
                tables,
                elapsed_ms,
            } => {
                assert!(diff.on_tables_loaded(&profile_id, &schema, &tables, elapsed_ms));
                cache.upsert_tables_batch(tables);
                break;
            }
            RuntimeEvent::MetadataError { error, .. } => panic!("[{label}] {error}"),
            _ => {}
        }
    }
    assert!(diff.diff.is_some(), "[{label}] diff computed");
    assert!(
        diff.statements.is_empty(),
        "[{label}] a schema equals itself: {:?}",
        diff.statements
    );

    // ER diagram from the same loaded cache.
    let mut er = ErViewState::new(schema);
    let built = er.build_graph(&cache);
    assert!(built.graph.nodes.len() >= 2, "[{label}] nodes");
    assert!(!built.graph.edges.is_empty(), "[{label}] FK edge");

    run_sql(&rt, "DROP TABLE toolrt_child").await;
    run_sql(&rt, "DROP TABLE toolrt_parent").await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_tools_through_runtime() {
    let path = std::env::temp_dir().join(format!("invoke-db-toolrt-{}.sqlite", std::process::id()));
    let config = ConnectionConfig {
        engine: DbEngine::Sqlite,
        endpoint: None,
        file_path: Some(path.to_string_lossy().into_owned()),
        database: String::new(),
        username: String::new(),
        ssl_mode: SslMode::Disable,
        connect_timeout_ms: 5_000,
        read_only: false,
    };
    exercise("sqlite", config, Credentials::default(), "main").await;
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn pg_tools_through_runtime() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::tool_runtime_it] skipping pg: DATABASE_URL not set");
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).unwrap();
    exercise("pg", config, creds, "public").await;
}

#[tokio::test]
async fn mysql_tools_through_runtime() {
    let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::tool_runtime_it] skipping mysql: MYSQL_URL not set");
        return;
    };
    let (config, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    let schema = config.database.clone();
    exercise("mysql", config, creds, &schema).await;
}
