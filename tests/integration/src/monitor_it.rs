//! Phase 7 live integration tests (monitor_it).
//!
//! Real lock contention on Postgres (`DATABASE_URL`) and MySQL (`MYSQL_URL`):
//! session A holds a row lock in an open transaction, session B blocks on the
//! same row in a spawned task. The monitor (running on a metadata session via
//! `query_text`) must see B blocked by A with A as root blocker, cancel B's
//! statement, then terminate A. SQLite asserts the typed `Unsupported` path.
//! Only sessions created by these tests are ever cancelled/terminated.

use std::time::{Duration, Instant};

use db_core::driver::{
    DbDriver, DbEngine, DbError, DbSession, MetadataSession, StatementResult, TextResult,
};
use db_core::monitor::{
    ActionError, ActionOutcome, MonitorSnapshot, SessionAction, SessionId, SessionState,
    SnapshotBuilder, action_sql, interpret_action_result, monitor_query_options, refresh_plan,
};
use invoke_db_app::monitor_ui::{MonitorAction, MonitorViewState};
use invoke_db_app::runtime::RuntimeCommand;

const PAGE: usize = 100;
const WAIT: Duration = Duration::from_secs(15);

async fn snapshot(meta: &mut dyn MetadataSession, engine: DbEngine) -> MonitorSnapshot {
    let mut builder = SnapshotBuilder::new(engine);
    for kind in refresh_plan(engine).expect("engine supports monitor") {
        let result = meta
            .query_text(kind.sql(), monitor_query_options())
            .await
            .map_err(|e| e.to_string());
        builder
            .apply(*kind, result.as_ref().map_err(String::as_str))
            .unwrap_or_else(|e| panic!("[{engine:?}] {}: {e}", kind.label()));
    }
    builder.finish()
}

fn first_text(res: StatementResult) -> String {
    res.first_page
        .expect("row-returning statement")
        .page
        .full_value_text(0, 0)
        .expect("non-null first cell")
}

async fn own_id(session: &mut dyn DbSession, sql: &str) -> SessionId {
    let res = session
        .execute_query(sql, PAGE)
        .await
        .expect("own id query");
    SessionId::parse(&first_text(res)).expect("numeric session id")
}

async fn run_action(
    meta: &mut dyn MetadataSession,
    snap: &MonitorSnapshot,
    action: SessionAction,
    id: SessionId,
) -> ActionOutcome {
    let sql = snap.action_sql(action, id).expect("action sql");
    let result = meta
        .query_text(&sql, monitor_query_options())
        .await
        .map_err(|e| e.to_string());
    interpret_action_result(
        snap.engine,
        action,
        id,
        result.as_ref().map_err(String::as_str),
    )
}

/// Drive the app-level `MonitorViewState` exactly like the runtime would:
/// interpret each `RunToolQuery` on the metadata session and feed the
/// `ToolQueryResult` back until no follow-up command is produced.
async fn drive_view(
    view: &mut MonitorViewState,
    meta: &mut dyn MetadataSession,
    first: Option<RuntimeCommand>,
    next_id: &mut u64,
) {
    let mut cmd = first;
    let mut guard = 0;
    while let Some(RuntimeCommand::RunToolQuery {
        request_id,
        profile_id,
        sql,
        opts,
    }) = cmd.take()
    {
        assert_eq!(profile_id, view.profile_id);
        guard += 1;
        assert!(guard < 16, "runaway follow-up commands");
        let started = Instant::now();
        let result = meta.query_text(&sql, opts).await.map_err(|e| e.to_string());
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        cmd = view.on_tool_query_result(request_id, result, elapsed, 1_000, || {
            *next_id += 1;
            *next_id
        });
    }
}

fn is_cancel_error(err: &DbError) -> bool {
    match err {
        DbError::Cancelled => true,
        DbError::QueryError { code, message } => {
            code.as_deref() == Some("57014")
                || code.as_deref() == Some("1317")
                || message.contains("interrupted")
                || message.contains("canceling statement")
        }
        _ => false,
    }
}

struct Contention<'a> {
    engine: DbEngine,
    label: &'a str,
    table: &'a str,
    own_id_sql: &'a str,
}

async fn exercise_contention(
    c: Contention<'_>,
    driver: &dyn DbDriver,
    cfg: &db_core::driver::ConnectionConfig,
    creds: &db_core::driver::Credentials,
) {
    let label = c.label;
    let table = c.table;
    let mut meta = driver
        .open_metadata_session(cfg, creds)
        .await
        .unwrap_or_else(|e| panic!("[{label}] metadata session: {e}"));
    let meta = meta.as_mut();
    let plain = Default::default();
    meta.query_text(&format!("DROP TABLE IF EXISTS {table}"), plain)
        .await
        .unwrap();
    meta.query_text(
        &format!("CREATE TABLE {table} (id INT PRIMARY KEY, v INT NOT NULL)"),
        plain,
    )
    .await
    .unwrap();
    meta.query_text(&format!("INSERT INTO {table} VALUES (1, 0)"), plain)
        .await
        .unwrap();

    // Session A: hold a row lock in an open transaction.
    let mut a = driver.open_session(cfg, creds).await.expect("session A");
    let a_id = own_id(a.as_mut(), c.own_id_sql).await;
    a.begin_tx().await.expect("A begin");
    a.execute_query(&format!("UPDATE {table} SET v = 1 WHERE id = 1"), PAGE)
        .await
        .expect("A update");

    // Session B: block on the same row in a spawned task.
    let mut b = driver.open_session(cfg, creds).await.expect("session B");
    let b_id = own_id(b.as_mut(), c.own_id_sql).await;
    assert_ne!(a_id, b_id);
    let b_sql = format!("UPDATE {table} SET v = 2 WHERE id = 1");
    let b_task = tokio::spawn(async move {
        let r = b.execute_query(&b_sql, PAGE).await;
        (b, r)
    });

    // Monitor: wait until B shows up blocked by A.
    let deadline = Instant::now() + WAIT;
    let snap = loop {
        let snap = snapshot(meta, c.engine).await;
        if snap.session(b_id).is_some_and(|s| {
            // Wait for a consistent picture (MySQL stages are separate
            // statements; the process list may lag the lock-wait view).
            s.blocked_by.contains(&a_id) && s.query.as_deref().is_some_and(|q| q.contains(table))
        }) {
            break snap;
        }
        assert!(
            Instant::now() < deadline,
            "[{label}] B ({b_id}) never seen blocked by A ({a_id}); warnings={:?} sessions={:#?}",
            snap.warnings,
            snap.sessions
                .iter()
                .filter(|s| s.id == a_id || s.id == b_id)
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(snap.warnings.is_empty(), "[{label}] {:?}", snap.warnings);

    let sa = snap.session(a_id).expect("A listed");
    let sb = snap.session(b_id).expect("B listed");
    assert_eq!(
        sa.state,
        SessionState::IdleInTransaction,
        "[{label}] A idle in tx"
    );
    assert!(sa.xact_ms.is_some(), "[{label}] A xact duration");
    assert_eq!(sb.state, SessionState::Active, "[{label}] B active");
    assert!(
        sb.query.as_deref().is_some_and(|q| q.contains(table)),
        "[{label}] B query text: {:?}",
        sb.query
    );
    assert!(
        snap.analysis.is_root_blocker(a_id),
        "[{label}] A is root blocker"
    );
    assert_eq!(snap.analysis.roots_of(b_id), vec![a_id], "[{label}]");
    assert_eq!(snap.analysis.chain(b_id), vec![b_id, a_id], "[{label}]");
    assert!(!sb.locks.is_empty(), "[{label}] B lock details");
    assert!(
        sb.locks.iter().any(|l| !l.granted),
        "[{label}] B has a waiting lock: {:?}",
        sb.locks
    );
    eprintln!(
        "[{label}] B waits: {}",
        sb.locks
            .iter()
            .map(|l| l.describe())
            .collect::<Vec<_>>()
            .join("; ")
    );

    // Own connection is flagged and refused.
    let me = snap.self_id().expect("[monitor] own session flagged");
    assert!(me != a_id && me != b_id);
    assert_eq!(
        snap.action_sql(SessionAction::Terminate, me),
        Err(ActionError::SelfSession(me))
    );

    // The app-level view state sees the same picture through RunToolQuery.
    let mut view = MonitorViewState::new("it-profile", c.engine);
    let mut next_id = 100;
    let first = view.request_refresh(next_id);
    drive_view(&mut view, meta, first, &mut next_id).await;
    assert!(
        view.error.is_none(),
        "[{label}] view error {:?}",
        view.error
    );
    let vs = view.snapshot.as_ref().expect("view snapshot");
    assert!(vs.analysis.is_root_blocker(a_id), "[{label}] view root");
    view.handle_action(MonitorAction::Select(b_id), || 0);
    view.handle_action(MonitorAction::JumpToBlocker(b_id), || 0);
    assert_eq!(view.selected, Some(a_id), "[{label}] jump to blocker");
    // Terminate through the view asks for confirmation first (no command).
    next_id += 1;
    let id_for_confirm = next_id;
    assert!(
        view.handle_action(MonitorAction::Terminate(me), || id_for_confirm)
            .is_none()
    );
    assert!(view.error.is_some(), "[{label}] self terminate refused");

    // Cancel B: its statement fails with a cancel error, the session lives.
    let outcome = run_action(meta, &snap, SessionAction::Cancel, b_id).await;
    assert!(
        matches!(outcome, ActionOutcome::Done(_)),
        "[{label}] cancel: {outcome:?}"
    );
    let (mut b, b_result) = tokio::time::timeout(WAIT, b_task)
        .await
        .unwrap_or_else(|_| panic!("[{label}] B not released by cancel"))
        .expect("B task");
    let err = b_result.expect_err("B statement must fail after cancel");
    assert!(is_cancel_error(&err), "[{label}] cancel error, got {err:?}");
    b.ping().await.expect("B survives a cancel");

    // Terminate A (through the view: confirm step then command) and check it disappears.
    let snap = snapshot(meta, c.engine).await;
    assert!(
        !snap.analysis.is_blocked(b_id),
        "[{label}] B no longer blocked"
    );
    view.error = None;
    let first = view.request_refresh({
        next_id += 1;
        next_id
    });
    drive_view(&mut view, meta, first, &mut next_id).await;
    assert!(
        view.handle_action(MonitorAction::Terminate(a_id), || 0)
            .is_none(),
        "[{label}] terminate needs confirm"
    );
    assert_eq!(view.confirm_terminate, Some(a_id));
    next_id += 1;
    let confirm_id = next_id;
    let cmd = view.handle_action(MonitorAction::ConfirmTerminate, || confirm_id);
    assert!(cmd.is_some(), "[{label}] confirm produces a command");
    drive_view(&mut view, meta, cmd, &mut next_id).await;
    assert!(
        view.notice.as_ref().is_some_and(|n| !n.is_error),
        "[{label}] terminate notice {:?} / error {:?}",
        view.notice,
        view.error
    );

    let deadline = Instant::now() + WAIT;
    loop {
        let snap = snapshot(meta, c.engine).await;
        if snap.session(a_id).is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "[{label}] A ({a_id}) still listed after terminate"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        a.ping().await.is_err(),
        "[{label}] A connection is dead after terminate"
    );
    drop(a);

    // Lock released: B can now update the row.
    b.execute_query(&format!("UPDATE {table} SET v = 3 WHERE id = 1"), PAGE)
        .await
        .expect("B update after A terminated");
    let _ = b.close().await;
    meta.query_text(&format!("DROP TABLE {table}"), plain)
        .await
        .unwrap();
}

#[tokio::test]
async fn pg_monitor_detects_blocking_cancel_and_terminate() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::monitor_it] skipping pg: DATABASE_URL not set");
        return;
    };
    let (cfg, creds) = db_pg::connection_config_from_url(&url).unwrap();
    exercise_contention(
        Contention {
            engine: DbEngine::Postgres,
            label: "pg",
            table: "monitor_pg_lock",
            own_id_sql: "SELECT pg_backend_pid()::text",
        },
        &db_pg::PgDriver::new(),
        &cfg,
        &creds,
    )
    .await;
}

#[tokio::test]
async fn mysql_monitor_detects_blocking_cancel_and_terminate() {
    let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::monitor_it] skipping mysql: MYSQL_URL not set");
        return;
    };
    let (cfg, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    exercise_contention(
        Contention {
            engine: DbEngine::MySql,
            label: "mysql",
            table: "monitor_my_lock",
            own_id_sql: "SELECT CAST(CONNECTION_ID() AS CHAR)",
        },
        &db_mysql::MysqlDriver::new(),
        &cfg,
        &creds,
    )
    .await;
}

#[tokio::test]
async fn sqlite_monitor_is_unsupported() {
    let unsupported = refresh_plan(DbEngine::Sqlite).expect_err("sqlite has no sessions");
    assert_eq!(unsupported.engine, DbEngine::Sqlite);
    assert!(!unsupported.reason.is_empty());
    assert!(matches!(
        action_sql(
            DbEngine::Sqlite,
            SessionAction::Terminate,
            SessionId::new(1).unwrap()
        ),
        Err(ActionError::Unsupported(_))
    ));

    let mut view = MonitorViewState::new("sqlite-profile", DbEngine::Sqlite);
    assert!(view.unsupported.is_some());
    assert!(view.request_refresh(1).is_none(), "no query is ever sent");
    assert!(!view.refresh_due(u64::MAX));

    // And the live SQLite metadata session is never asked for sessions:
    // the plan is rejected before any SQL exists.
    let path =
        std::env::temp_dir().join(format!("invoke-db-monitor-{}.sqlite", std::process::id()));
    let cfg = db_core::driver::ConnectionConfig {
        engine: DbEngine::Sqlite,
        endpoint: None,
        file_path: Some(path.to_string_lossy().into_owned()),
        database: String::new(),
        username: String::new(),
        ssl_mode: db_core::driver::SslMode::Disable,
        connect_timeout_ms: 5_000,
        read_only: false,
    };
    let mut meta = db_sqlite::SqliteDriver::new()
        .open_metadata_session(&cfg, &Default::default())
        .await
        .unwrap();
    let r: TextResult = meta
        .query_text("SELECT 1 AS ok", Default::default())
        .await
        .unwrap();
    assert_eq!(r.get(0, "ok"), Some("1"), "sqlite metadata session works");
    drop(meta);
    let _ = std::fs::remove_file(&path);
}
