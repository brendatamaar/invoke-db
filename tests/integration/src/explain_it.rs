//! Phase 7 live integration tests (explain_it): EXPLAIN estimate + analyze
//! through `MetadataSession::query_text` on SQLite (always), Postgres
//! (`DATABASE_URL`) and MySQL (`MYSQL_URL`). Tables are prefixed `explain_`.

use db_core::driver::{DbDriver, MetadataSession, TextQueryOptions};
use db_core::explain::{ExplainMode, ExplainRefusal, QueryPlan, build_explain, parse_plan};

fn plain() -> TextQueryOptions {
    TextQueryOptions::default()
}

async fn exec(meta: &mut dyn MetadataSession, label: &str, sql: &str) {
    meta.query_text(sql, plain())
        .await
        .unwrap_or_else(|e| panic!("[{label}] {sql}: {e}"));
}

async fn scalar(meta: &mut dyn MetadataSession, sql: &str) -> String {
    let r = meta.query_text(sql, plain()).await.unwrap();
    r.rows[0][0].clone().unwrap_or_default()
}

async fn explain(
    meta: &mut dyn MetadataSession,
    engine: db_core::DbEngine,
    mode: ExplainMode,
    label: &str,
    stmt: &str,
) -> QueryPlan {
    let req = build_explain(engine, mode, stmt)
        .unwrap_or_else(|e| panic!("[{label}] build {mode:?} {stmt}: {e}"));
    let res = meta
        .query_text(&req.sql, req.query_options())
        .await
        .unwrap_or_else(|e| panic!("[{label}] run {}: {e}", req.sql));
    let plan = parse_plan(req.format, &res)
        .unwrap_or_else(|e| panic!("[{label}] parse {:?}: {e}\n{res:?}", req.format));
    eprintln!(
        "[explain_it:{label}] {mode:?} {stmt}\n{}",
        plan.nodes
            .iter()
            .map(|n| format!("{}{}", "  ".repeat(n.depth), n.label()))
            .collect::<Vec<_>>()
            .join("\n")
    );
    plan
}

fn has_node(plan: &QueryPlan, pred: impl Fn(&db_core::explain::PlanNode) -> bool) -> bool {
    plan.nodes.iter().any(pred)
}

fn mentions_relation(plan: &QueryPlan, rel: &str) -> bool {
    has_node(plan, |n| {
        n.relation
            .as_deref()
            .is_some_and(|r| r == rel || r.ends_with(&format!(".{rel}")))
            || n.alias.as_deref() == Some(rel)
    })
}

// --- SQLite -------------------------------------------------------------------

#[tokio::test]
async fn sqlite_explain_query_plan() {
    let path =
        std::env::temp_dir().join(format!("invoke-db-explain-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let cfg = db_core::driver::ConnectionConfig {
        engine: db_core::DbEngine::Sqlite,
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
    let m = meta.as_mut();
    let e = db_core::DbEngine::Sqlite;
    exec(
        m,
        "sqlite",
        "CREATE TABLE explain_c (id INTEGER PRIMARY KEY, name TEXT)",
    )
    .await;
    exec(
        m,
        "sqlite",
        "CREATE TABLE explain_o (id INTEGER PRIMARY KEY, cid INTEGER, amt INTEGER)",
    )
    .await;
    exec(m, "sqlite", "CREATE INDEX explain_o_cid ON explain_o(cid)").await;
    exec(
        m,
        "sqlite",
        "INSERT INTO explain_c VALUES (1,'a'),(2,'b'),(3,'c')",
    )
    .await;
    exec(
        m,
        "sqlite",
        "INSERT INTO explain_o VALUES (1,1,10),(2,1,20),(3,2,30),(4,3,5)",
    )
    .await;

    let plan = explain(
        m,
        e,
        ExplainMode::Estimate,
        "sqlite",
        "SELECT c.name, o.amt FROM explain_c c JOIN explain_o o ON o.cid = c.id WHERE c.id = 1 ORDER BY o.amt;",
    )
    .await;
    assert!(!plan.is_empty());
    assert!(has_node(&plan, |n| n.operation == "SEARCH"), "SEARCH node");
    assert!(
        has_node(&plan, |n| n.index.as_deref() == Some("explain_o_cid")),
        "uses explain_o_cid"
    );
    assert!(mentions_relation(&plan, "c") || mentions_relation(&plan, "explain_c"));
    assert!(has_node(&plan, |n| n.operation.contains("TEMP B-TREE")));

    // Update plan works in Estimate; Analyze is refused before reaching the DB.
    let upd = explain(
        m,
        e,
        ExplainMode::Estimate,
        "sqlite",
        "UPDATE explain_o SET amt = 0 WHERE cid = 1",
    )
    .await;
    assert!(has_node(&upd, |n| n.index.as_deref() == Some("explain_o_cid")));
    assert!(matches!(
        build_explain(e, ExplainMode::Analyze, "DELETE FROM explain_o"),
        Err(ExplainRefusal::AnalyzeUnsupported { .. })
    ));
    // Estimate never executes the statement.
    explain(
        m,
        e,
        ExplainMode::Estimate,
        "sqlite",
        "DELETE FROM explain_o WHERE cid = 1",
    )
    .await;
    assert_eq!(scalar(m, "SELECT COUNT(*) FROM explain_o").await, "4");

    drop(meta);
    let _ = std::fs::remove_file(&path);
}

// --- Postgres -------------------------------------------------------------------

#[tokio::test]
async fn pg_explain_estimate_and_analyze() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::explain_it] skipping pg: DATABASE_URL not set");
        return;
    };
    let (cfg, creds) = db_pg::connection_config_from_url(&url).unwrap();
    let mut meta = db_pg::PgDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    let m = meta.as_mut();
    let e = db_core::DbEngine::Postgres;
    let l = "pg";
    exec(m, l, "DROP TABLE IF EXISTS explain_o, explain_c").await;
    exec(
        m,
        l,
        "CREATE TABLE explain_c (id INT PRIMARY KEY, name TEXT)",
    )
    .await;
    exec(
        m,
        l,
        "CREATE TABLE explain_o (id INT PRIMARY KEY, cid INT, amt INT)",
    )
    .await;
    exec(m, l, "CREATE INDEX explain_o_cid ON explain_o(cid)").await;
    exec(
        m,
        l,
        "INSERT INTO explain_c SELECT g, 'n' || g FROM generate_series(1, 50) g",
    )
    .await;
    exec(
        m,
        l,
        "INSERT INTO explain_o SELECT g, g % 50 + 1, g FROM generate_series(1, 5000) g",
    )
    .await;
    exec(m, l, "ANALYZE explain_o").await;
    exec(m, l, "ANALYZE explain_c").await;

    let q = "SELECT c.name, SUM(o.amt) FROM explain_o o JOIN explain_c c ON c.id = o.cid \
             WHERE o.cid = 7 GROUP BY c.name";
    let est = explain(m, e, ExplainMode::Estimate, l, q).await;
    assert!(!est.analyzed());
    assert!(mentions_relation(&est, "explain_o") && mentions_relation(&est, "explain_c"));
    assert!(
        has_node(&est, |n| n.index.as_deref() == Some("explain_o_cid")),
        "index on cid used"
    );
    let em = est.metrics();
    assert!(em.total_cost.unwrap() > 0.0);
    assert!(em.hottest.is_some());

    let ana = explain(m, e, ExplainMode::Analyze, l, q).await;
    assert!(ana.analyzed());
    assert!(ana.execution_ms.is_some() && ana.planning_ms.is_some());
    let am = ana.metrics();
    assert!(am.total_ms.is_some());
    let root = &ana.nodes[ana.roots[0]];
    assert_eq!(root.actual_rows, Some(1.0), "one group");
    assert!(
        ana.nodes
            .iter()
            .any(|n| n.extra.iter().any(|(k, _)| k == "Shared Hit Blocks")),
        "BUFFERS present"
    );

    // Analyze of UPDATE / DELETE is rolled back.
    let before = scalar(
        m,
        "SELECT SUM(amt)::text || '/' || COUNT(*)::text FROM explain_o",
    )
    .await;
    let upd = explain(
        m,
        e,
        ExplainMode::Analyze,
        l,
        "UPDATE explain_o SET amt = amt + 1000 WHERE cid = 3",
    )
    .await;
    assert_eq!(upd.nodes[0].operation, "Update");
    assert_eq!(upd.nodes[0].relation.as_deref(), Some("explain_o"));
    assert!(upd.analyzed());
    let del = explain(
        m,
        e,
        ExplainMode::Analyze,
        l,
        "DELETE FROM explain_o WHERE id <= 2500;",
    )
    .await;
    assert_eq!(del.nodes[0].operation, "Delete");
    let after = scalar(
        m,
        "SELECT SUM(amt)::text || '/' || COUNT(*)::text FROM explain_o",
    )
    .await;
    assert_eq!(before, after, "Analyze UPDATE/DELETE must be rolled back");

    // Refusals never reach the server.
    assert!(matches!(
        build_explain(e, ExplainMode::Analyze, "DROP TABLE explain_o"),
        Err(ExplainRefusal::UnsafeForAnalyze { .. })
    ));
    assert!(matches!(
        build_explain(e, ExplainMode::Analyze, "DELETE FROM explain_o; COMMIT"),
        Err(ExplainRefusal::MultipleStatements(2))
    ));
    assert_eq!(
        scalar(m, "SELECT COUNT(*)::text FROM explain_o").await,
        "5000"
    );

    exec(m, l, "DROP TABLE explain_o, explain_c").await;
}

// --- MySQL ------------------------------------------------------------------------

#[tokio::test]
async fn mysql_explain_estimate_and_analyze() {
    let Some(url) = std::env::var("MYSQL_URL").ok().filter(|v| !v.is_empty()) else {
        eprintln!("[integration::explain_it] skipping mysql: MYSQL_URL not set");
        return;
    };
    let (cfg, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    let mut meta = db_mysql::MysqlDriver::new()
        .open_metadata_session(&cfg, &creds)
        .await
        .unwrap();
    let m = meta.as_mut();
    let e = db_core::DbEngine::MySql;
    let l = "mysql";
    exec(m, l, "DROP TABLE IF EXISTS explain_o, explain_c").await;
    exec(
        m,
        l,
        "CREATE TABLE explain_c (id INT PRIMARY KEY, name VARCHAR(20)) ENGINE=InnoDB",
    )
    .await;
    exec(
        m,
        l,
        "CREATE TABLE explain_o (id INT PRIMARY KEY, cid INT, amt INT, KEY explain_o_cid (cid)) \
         ENGINE=InnoDB",
    )
    .await;
    exec(
        m,
        l,
        "INSERT INTO explain_c VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e')",
    )
    .await;
    exec(
        m,
        l,
        "INSERT INTO explain_o VALUES (1,1,10),(2,1,20),(3,2,30),(4,3,5),(5,3,7),(6,4,1),\
         (7,4,2),(8,5,3),(9,5,4),(10,5,5)",
    )
    .await;
    exec(m, l, "ANALYZE TABLE explain_o, explain_c").await;

    let q = "SELECT c.name, SUM(o.amt) FROM explain_o o JOIN explain_c c ON c.id = o.cid \
             WHERE o.cid = 3 GROUP BY c.name";
    let est = explain(m, e, ExplainMode::Estimate, l, q).await;
    assert!(!est.analyzed());
    assert!(est.nodes[0].operation.starts_with("Query Block"));
    assert!(mentions_relation(&est, "o") && mentions_relation(&est, "c"));
    assert!(
        has_node(&est, |n| n.index.as_deref() == Some("explain_o_cid")),
        "index on cid used"
    );
    assert!(est.metrics().total_cost.unwrap() > 0.0);

    let ana = explain(m, e, ExplainMode::Analyze, l, q).await;
    assert!(ana.analyzed());
    assert!(has_node(&ana, |n| n.relation.as_deref() == Some("o")
        && n.index.as_deref() == Some("explain_o_cid")));
    let am = ana.metrics();
    assert!(am.total_ms.is_some());
    assert!(am.hottest.is_some());

    // Analyze of a multi-table DELETE executes it — inside a rolled-back tx.
    let before = scalar(m, "SELECT CONCAT(SUM(amt), '/', COUNT(*)) FROM explain_o").await;
    let del = explain(
        m,
        e,
        ExplainMode::Analyze,
        l,
        "DELETE o FROM explain_o o JOIN explain_c c ON c.id = o.cid WHERE c.name IN ('a', 'e')",
    )
    .await;
    assert!(del.analyzed());
    assert!(has_node(&del, |n| n.operation.starts_with("Delete")));
    let upd = explain(
        m,
        e,
        ExplainMode::Analyze,
        l,
        "UPDATE explain_o o JOIN explain_c c ON c.id = o.cid SET o.amt = o.amt + 1000 \
         WHERE c.name = 'b'",
    )
    .await;
    // Multi-table UPDATE runs through the iterator executor on 8.0.18+, a
    // single-table one yields the "not executable" note; either way it is
    // rolled back.
    assert!(upd.analyzed() || !upd.notes.is_empty());
    let single = explain(
        m,
        e,
        ExplainMode::Analyze,
        l,
        "UPDATE explain_o SET amt = 0 WHERE cid = 1",
    )
    .await;
    assert!(single.analyzed() || !single.notes.is_empty());
    let after = scalar(m, "SELECT CONCAT(SUM(amt), '/', COUNT(*)) FROM explain_o").await;
    assert_eq!(before, after, "Analyze UPDATE/DELETE must be rolled back");

    // Estimate of an UPDATE.
    let upd_est = explain(
        m,
        e,
        ExplainMode::Estimate,
        l,
        "UPDATE explain_o SET amt = 0 WHERE cid = 1",
    )
    .await;
    assert!(has_node(&upd_est, |n| n.operation.starts_with("Update:")));

    assert!(matches!(
        build_explain(e, ExplainMode::Analyze, "TRUNCATE explain_o"),
        Err(ExplainRefusal::UnsafeForAnalyze { .. })
    ));
    assert_eq!(scalar(m, "SELECT COUNT(*) FROM explain_o").await, "10");

    exec(m, l, "DROP TABLE explain_o, explain_c").await;
}
