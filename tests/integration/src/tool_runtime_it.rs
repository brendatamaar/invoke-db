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

/// Phase 8: the import dialog state driven through the real runtime
/// (`PreviewImport` → `RunImport` on its own thread) into SQLite.
#[tokio::test]
async fn sqlite_import_through_runtime() {
    use invoke_db_app::import_ui::{
        ImportDialogAction, ImportDialogState, ImportEffect, ImportEvent,
    };

    let dir = std::env::temp_dir().join(format!("invoke-db-importrt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("db.sqlite");
    let csv_path = dir.join("people.csv");
    std::fs::write(
        &csv_path,
        "id,name,score\n1,Ana,1.5\n2,\"Budi, Jr\",\n3,Citra,7\n",
    )
    .unwrap();
    let config = ConnectionConfig {
        engine: DbEngine::Sqlite,
        endpoint: None,
        file_path: Some(db_path.to_string_lossy().into_owned()),
        database: String::new(),
        username: String::new(),
        ssl_mode: SslMode::Disable,
        connect_timeout_ms: 5_000,
        read_only: false,
    };
    let rt = AppRuntimeHandle::spawn(
        Arc::new(InMemoryCredStore::new()),
        ProfileStore::new(dir.join("profiles.json")),
    );
    assert!(rt.try_send(RuntimeCommand::ConnectProfile {
        profile_id: PROFILE.into(),
        config: config.clone(),
        prompt_password: None,
        policy: PasswordPolicy::AlwaysAsk,
    }));
    loop {
        match next_event(&rt).await {
            RuntimeEvent::ProfileConnected { .. } => break,
            RuntimeEvent::ProfileConnectFailed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
    run_sql(
        &rt,
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL)",
    )
    .await;
    assert!(rt.try_send(RuntimeCommand::LoadSchemaTables {
        profile_id: PROFILE.into(),
        schema: "main".into(),
    }));
    let table = loop {
        if let RuntimeEvent::TablesLoaded { tables, .. } = next_event(&rt).await {
            break tables
                .into_iter()
                .find(|t| t.name == "people")
                .expect("people");
        }
    };

    let mut dialog = ImportDialogState::for_table("sqlite", DbEngine::Sqlite, &table);
    dialog.path = csv_path.to_string_lossy().into_owned();
    let ImportEffect::LoadPreview(request) = dialog.apply(ImportDialogAction::LoadPreview) else {
        panic!("preview request expected");
    };
    assert!(rt.try_send(RuntimeCommand::PreviewImport { request }));
    loop {
        if let RuntimeEvent::ImportPreviewLoaded { result, .. } = next_event(&rt).await {
            dialog.apply_preview(result);
            break;
        }
    }
    let ImportEffect::Start(job) = dialog.apply(ImportDialogAction::Start) else {
        panic!("start expected: {:?}", dialog.error);
    };
    assert!(rt.try_send(RuntimeCommand::RunImport {
        profile_id: PROFILE.into(),
        config,
        prompt_password: None,
        policy: PasswordPolicy::AlwaysAsk,
        job: *job,
    }));
    loop {
        if let RuntimeEvent::Import { event, .. } = next_event(&rt).await {
            let finished = matches!(event, ImportEvent::Finished(_));
            dialog.apply_event(event);
            if finished {
                break;
            }
        }
    }
    let report = dialog.report().expect("report");
    assert!(report.committed(), "{report:?}");
    assert_eq!(report.rows_inserted, 3);

    assert!(rt.try_send(RuntimeCommand::RunToolQuery {
        request_id: 1,
        profile_id: PROFILE.into(),
        sql: "SELECT name, score FROM people ORDER BY id".into(),
        opts: TextQueryOptions::default(),
    }));
    let RuntimeEvent::ToolQueryResult { result, .. } = next_tool_result(&rt).await else {
        unreachable!();
    };
    let rows = result.unwrap();
    assert_eq!(rows.get(1, "name"), Some("Budi, Jr"));
    assert_eq!(rows.get(1, "score"), None, "empty → NULL");
    assert_eq!(
        rows.get(2, "score").and_then(|v| v.parse::<f64>().ok()),
        Some(7.0)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 8: backup dialog → `BackupDetectTool` → `RunBackup` through the real
/// runtime against Postgres (needs `DATABASE_URL` and the `IDB_PG_DUMP` shim).
#[tokio::test]
async fn pg_backup_through_runtime() {
    use db_core::backup::BackupOutcome;
    use invoke_db_app::backup_ui::{
        BackupDialogAction, BackupDialogEffect, BackupDialogState, BackupField, BackupMode,
    };

    let (Some(url), Some(_)) = (
        std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()),
        std::env::var("IDB_PG_DUMP").ok().filter(|v| !v.is_empty()),
    ) else {
        eprintln!(
            "[integration::tool_runtime_it] skipping pg backup: DATABASE_URL / IDB_PG_DUMP not set"
        );
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).unwrap();
    let dir = std::env::temp_dir().join(format!("invoke-db-backuprt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("dump.sql");

    let rt = AppRuntimeHandle::spawn(
        Arc::new(InMemoryCredStore::new()),
        ProfileStore::new(dir.join("profiles.json")),
    );
    let mut dialog = BackupDialogState::new(
        "pg",
        &config,
        BackupMode::Backup,
        std::time::SystemTime::now(),
    );
    dialog.set_field(BackupField::OutputPath, out.to_string_lossy());
    let mut effect = dialog.initial_effect();
    if effect.is_none() {
        effect = dialog.handle_action(BackupDialogAction::DetectTool);
    }
    if let Some(BackupDialogEffect::DetectTool {
        kind,
        explicit,
        server_version,
    }) = effect
    {
        assert!(rt.try_send(RuntimeCommand::BackupDetectTool {
            kind,
            explicit,
            server_version,
        }));
        loop {
            if let RuntimeEvent::BackupToolDetected { kind, result } = next_event(&rt).await {
                dialog.apply_tool_detected(kind, result);
                break;
            }
        }
    }
    let effect = dialog.handle_action(BackupDialogAction::Start);
    assert_eq!(
        effect,
        Some(BackupDialogEffect::Start),
        "{:?}",
        dialog.error
    );
    // The UI never holds the password: the runtime injects it.
    let spec = dialog
        .prepare_run(&config, &Credentials::default())
        .expect("run spec");
    assert!(rt.try_send(RuntimeCommand::RunBackup {
        profile_id: PROFILE.into(),
        config,
        prompt_password: creds.password,
        policy: PasswordPolicy::AlwaysAsk,
        spec,
        cancel: db_core::backup::CancelToken::new(),
    }));
    let mut logs = 0;
    let report = loop {
        match tokio::time::timeout(Duration::from_secs(120), rt.ev_rx.recv())
            .await
            .expect("backup timeout")
            .unwrap()
        {
            RuntimeEvent::Backup { .. } => logs += 1,
            RuntimeEvent::BackupFinished { result, .. } => break result.expect("ran"),
            _ => {}
        }
    };
    assert_eq!(report.outcome, BackupOutcome::Succeeded, "{:?}", report.log);
    assert!(logs > 0, "progress / log events streamed");
    let dump = std::fs::read_to_string(&out).unwrap();
    assert!(dump.contains("PostgreSQL database dump"));
    let _ = std::fs::remove_dir_all(&dir);
}
