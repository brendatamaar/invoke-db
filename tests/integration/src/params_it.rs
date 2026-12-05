//! Phase 6 (`B3`/`B4`) integration tests: `:name` bind parameters through
//! `DbSession::execute_query_with_params` and `${name}` identifier
//! substitution, on live SQLite (always), Postgres (`DATABASE_URL`) and MySQL
//! (`MYSQL_URL`). Gated tests print a skip notice and return when unset.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::driver::{
    ConnectionConfig, Credentials, DbDriver, DbError, DbSession, NamedParam, ParamValue,
    StatementResult,
};
use db_core::storage::ResultPage;
use db_sql::{Dialect, substitute_identifiers};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn text(name: &str, value: &str) -> NamedParam {
    (name.to_string(), ParamValue::Text(value.to_string()))
}

fn null(name: &str) -> NamedParam {
    (name.to_string(), ParamValue::Null)
}

fn cell(page: &ResultPage, col: usize, row: usize) -> String {
    let mut out = String::new();
    page.columns[col].format_cell(row, 256, &mut out);
    out
}

fn first_page(result: StatementResult) -> ResultPage {
    result.first_page.expect("row-returning statement").page
}

fn unique_suffix() -> u128 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    nanos ^ u128::from(std::process::id())
}

fn subst(dialect: Dialect, sql: &str, vars: &[(&str, &str)]) -> String {
    let values: BTreeMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    substitute_identifiers(dialect, sql, &values).expect("valid identifiers")
}

/// Temp SQLite file removed on drop.
struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "invoke_db_params_it_{label}_{}_{id}.db",
            std::process::id()
        )))
    }

    fn config(&self) -> ConnectionConfig {
        db_sqlite::connection_config_from_path(self.0.to_string_lossy().into_owned(), false)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

async fn sqlite_session(db: &TempDb) -> Box<dyn DbSession> {
    db_sqlite::SqliteDriver::new()
        .open_session(&db.config(), &Credentials::default())
        .await
        .expect("open SQLite session")
}

#[tokio::test]
async fn sqlite_binds_text_int_null_and_duplicates() {
    let db = TempDb::new("bind");
    let mut s = sqlite_session(&db).await;
    s.execute_query("CREATE TABLE t (id INTEGER, name TEXT, note TEXT)", 100)
        .await
        .unwrap();

    let ins = s
        .execute_query_with_params(
            "INSERT INTO t (id, name, note) VALUES (:id, :name, :note)",
            &[text("id", "7"), text("name", "Bob"), null("note")],
            100,
        )
        .await
        .unwrap();
    assert_eq!(ins.affected_rows, Some(1));

    // INTEGER affinity stored the text '7' as an integer; NULL stayed NULL.
    let page = first_page(
        s.execute_query_with_params(
            "SELECT typeof(id), name, note IS NULL FROM t WHERE id = :id",
            &[text("id", "7")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(page.row_count, 1);
    assert_eq!(cell(&page, 0, 0), "integer");
    assert_eq!(cell(&page, 1, 0), "Bob");
    assert_eq!(cell(&page, 2, 0), "1");

    // Duplicate `:a` binds the same value at every occurrence.
    let page = first_page(
        s.execute_query_with_params(
            "SELECT :a || '-' || :b || '-' || :a",
            &[text("b", "y"), text("a", "x"), text("unused", "z")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "x-y-x");

    // Parameters inside strings and comments are never bound.
    let page = first_page(
        s.execute_query_with_params(
            "SELECT ':x' AS s, :y AS y /* :c */ -- :z",
            &[text("y", "ok")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), ":x");
    assert_eq!(cell(&page, 1, 0), "ok");

    // NULL in a comparison-free expression.
    let page = first_page(
        s.execute_query_with_params("SELECT :n IS NULL", &[null("n")], 100)
            .await
            .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "1");

    s.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_missing_param_is_query_error_and_session_survives() {
    let db = TempDb::new("missing");
    let mut s = sqlite_session(&db).await;
    let err = s
        .execute_query_with_params("SELECT :a, :b", &[text("a", "1")], 100)
        .await
        .unwrap_err();
    match err {
        DbError::QueryError { message, .. } => assert!(message.contains(":b"), "{message}"),
        other => panic!("expected QueryError, got {other:?}"),
    }
    // No params in SQL + no params passed: plain path.
    let page = first_page(
        s.execute_query_with_params("SELECT 1", &[], 100)
            .await
            .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "1");
    s.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_identifier_substitution_quotes_names_needing_quoting() {
    let db = TempDb::new("subst");
    let mut s = sqlite_session(&db).await;
    let table = "my \"odd\" table";
    let vars = [("table", table), ("col", "select")];

    let create = subst(
        Dialect::Sqlite,
        "CREATE TABLE ${table} (${col} TEXT)",
        &vars,
    );
    assert_eq!(
        create,
        "CREATE TABLE \"my \"\"odd\"\" table\" (\"select\" TEXT)"
    );
    s.execute_query(&create, 100).await.unwrap();

    let insert = subst(
        Dialect::Sqlite,
        "INSERT INTO ${table} (${col}) VALUES (:v)",
        &vars,
    );
    s.execute_query_with_params(&insert, &[text("v", "hello ${table}")], 100)
        .await
        .unwrap();

    // `${table}` inside the string literal is untouched by substitution.
    let select = subst(
        Dialect::Sqlite,
        "SELECT ${col}, '${table}' FROM ${table} WHERE ${col} = :v",
        &vars,
    );
    let page = first_page(
        s.execute_query_with_params(&select, &[text("v", "hello ${table}")], 100)
            .await
            .unwrap(),
    );
    assert_eq!(page.row_count, 1);
    assert_eq!(cell(&page, 0, 0), "hello ${table}");
    assert_eq!(cell(&page, 1, 0), "${table}");

    // Invalid identifiers are rejected before anything runs.
    let empty: BTreeMap<String, String> = [("table".to_string(), String::new())].into();
    assert!(substitute_identifiers(Dialect::Sqlite, "SELECT * FROM ${table}", &empty).is_err());
    s.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_params_stream_pages_and_respect_transactions() {
    let db = TempDb::new("stream");
    let mut s = sqlite_session(&db).await;
    s.execute_query("CREATE TABLE n (x INTEGER)", 100)
        .await
        .unwrap();
    s.execute_query(
        "INSERT INTO n WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1200) SELECT x FROM c",
        100,
    )
    .await
    .unwrap();

    // Values are bound as TEXT (documented in db_sqlite::params): the INTEGER
    // column's affinity makes `x > '100'` numeric, while an affinity-free
    // expression needs an explicit CAST.
    let page = first_page(
        s.execute_query_with_params(
            "SELECT :v = 5, CAST(:v AS INTEGER) = 5",
            &[text("v", "5")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "0");
    assert_eq!(cell(&page, 1, 0), "1");

    let first = s
        .execute_query_with_params(
            "SELECT x FROM n WHERE x > :min ORDER BY x",
            &[text("min", "100")],
            db_sqlite::INITIAL_PAGE_ROWS,
        )
        .await
        .unwrap()
        .first_page
        .unwrap();
    assert_eq!(first.page.row_count, 100);
    assert!(!first.eof);
    assert_eq!(cell(&first.page, 0, 0), "101");
    let second = s.fetch_next_page(db_sqlite::NEXT_PAGE_ROWS).await.unwrap();
    assert_eq!(second.page.row_count, 500);
    assert!(!second.eof);
    let third = s.fetch_next_page(db_sqlite::NEXT_PAGE_ROWS).await.unwrap();
    assert_eq!(third.page.row_count, 500);
    let fourth = s.fetch_next_page(db_sqlite::NEXT_PAGE_ROWS).await.unwrap();
    assert!(fourth.eof);
    assert_eq!(first.page.row_count + 1000 + fourth.page.row_count, 1100);

    // Parameterised writes inside an explicit transaction roll back.
    s.begin_tx().await.unwrap();
    s.execute_query_with_params("DELETE FROM n WHERE x <= :max", &[text("max", "1000")], 100)
        .await
        .unwrap();
    s.rollback_tx().await.unwrap();
    let page = first_page(
        s.execute_query("SELECT count(*) FROM n", 100)
            .await
            .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "1200");
    s.close().await.unwrap();
}

// ---------------------------------------------------------------- Postgres

fn live_pg_config(test_name: &str) -> Option<(ConnectionConfig, Credentials)> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[integration::params_it] skipping {test_name}: DATABASE_URL is not set");
            return None;
        }
    };
    Some(
        db_pg::connection_config_from_url(&url)
            .unwrap_or_else(|e| panic!("invalid DATABASE_URL for {test_name}: {e}")),
    )
}

#[test]
fn offline_pg_rewrite_reuses_numbers_and_skips_casts() {
    let params = [text("a", "1"), text("b", "2")];
    let (sql, values) = db_pg::resolve_pg_params("SELECT :a::int, ':a', :b, :a -- :c", &params)
        .unwrap()
        .unwrap();
    assert_eq!(sql, "SELECT $1::int, ':a', $2, $1 -- :c");
    assert_eq!(values.len(), 2);
    assert!(matches!(
        db_pg::resolve_pg_params("SELECT :zz", &params),
        Err(DbError::QueryError { .. })
    ));
}

#[tokio::test]
async fn pg_live_text_format_binding_casts_duplicates_and_streaming() {
    let Some((config, creds)) = live_pg_config("pg_live_text_format_binding") else {
        return;
    };
    let mut s = db_pg::PgDriver::new()
        .open_session(&config, &creds)
        .await
        .expect("open PG session");

    // `:a::int` is a parameter followed by a cast; duplicates reuse `$1`.
    let page = first_page(
        s.execute_query_with_params(
            "SELECT :a::int + 1, :a::int, ':a' AS lit /* :c */",
            &[text("a", "41")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "42");
    assert_eq!(cell(&page, 1, 0), "41");
    assert_eq!(cell(&page, 2, 0), ":a");

    // Text-format binding into int / date / bool / text columns.
    let table = format!("invoke_params_{}", unique_suffix());
    let vars = [("t", table.as_str())];
    s.execute_query(
        &subst(
            Dialect::Postgres,
            "CREATE TEMP TABLE ${t} (i int, d date, b bool, s text)",
            &vars,
        ),
        100,
    )
    .await
    .unwrap();
    let ins = s
        .execute_query_with_params(
            &subst(
                Dialect::Postgres,
                "INSERT INTO ${t} VALUES (:i, :d, :b, :s), (:i, :d, :b, :none)",
                &vars,
            ),
            &[
                text("i", "7"),
                text("d", "2024-02-29"),
                text("b", "true"),
                text("s", "it's"),
                null("none"),
            ],
            100,
        )
        .await
        .unwrap();
    assert_eq!(ins.affected_rows, Some(2));
    let page = first_page(
        s.execute_query_with_params(
            &subst(
                Dialect::Postgres,
                "SELECT i::text, d::text, b::text, coalesce(s, 'NULL') FROM ${t} WHERE i = :i AND d = :d AND b = :b ORDER BY s NULLS LAST",
                &vars,
            ),
            &[text("i", "7"), text("d", "2024-02-29"), text("b", "true")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(page.row_count, 2);
    assert_eq!(cell(&page, 0, 0), "7");
    assert_eq!(cell(&page, 1, 0), "2024-02-29");
    assert_eq!(cell(&page, 2, 0), "true");
    assert_eq!(cell(&page, 3, 0), "it's");
    assert_eq!(cell(&page, 3, 1), "NULL");

    // Server rejects text that does not parse as the inferred type.
    assert!(matches!(
        s.execute_query_with_params("SELECT :x::int", &[text("x", "abc")], 100)
            .await,
        Err(DbError::QueryError { .. })
    ));

    // Portal streaming 100 -> 500 with a bound parameter.
    let first = s
        .execute_query_with_params(
            "SELECT g FROM generate_series(1, :n::int) AS g",
            &[text("n", "1200")],
            db_pg::INITIAL_PAGE_ROWS,
        )
        .await
        .unwrap()
        .first_page
        .unwrap();
    assert_eq!(first.page.row_count, 100);
    assert!(!first.eof);
    let mut total = first.page.row_count;
    loop {
        let batch = s.fetch_next_page(db_pg::NEXT_PAGE_ROWS).await.unwrap();
        assert!(batch.page.row_count <= 500);
        total += batch.page.row_count;
        if batch.eof {
            break;
        }
    }
    assert_eq!(total, 1200);

    // Explicit transaction + params.
    s.begin_tx().await.unwrap();
    s.execute_query_with_params(
        &subst(Dialect::Postgres, "DELETE FROM ${t} WHERE i = :i", &vars),
        &[text("i", "7")],
        100,
    )
    .await
    .unwrap();
    s.rollback_tx().await.unwrap();
    let page = first_page(
        s.execute_query(
            &subst(Dialect::Postgres, "SELECT count(*) FROM ${t}", &vars),
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "2");
    s.close().await.unwrap();
}

// ------------------------------------------------------------------- MySQL

fn live_mysql_config(test_name: &str) -> Option<(ConnectionConfig, Credentials)> {
    let url = match std::env::var("MYSQL_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[integration::params_it] skipping {test_name}: MYSQL_URL is not set");
            return None;
        }
    };
    Some(
        db_mysql::connection_config_from_url(&url)
            .unwrap_or_else(|e| panic!("invalid MYSQL_URL for {test_name}: {e}")),
    )
}

#[test]
fn offline_mysql_positional_order_and_duplicates() {
    let (sql, values) = db_mysql::resolve_mysql_params(
        "SELECT :a, :b, ':a', :a /* :c */",
        &[text("b", "B"), text("a", "A")],
    )
    .unwrap()
    .unwrap();
    assert_eq!(sql, "SELECT ?, ?, ':a', ? /* :c */");
    assert_eq!(values.len(), 3);
    assert_eq!(values[0], values[2]);
}

#[tokio::test]
async fn mysql_live_positional_order_duplicates_and_streaming() {
    let Some((config, creds)) = live_mysql_config("mysql_live_positional_order") else {
        return;
    };
    let mut s = db_mysql::MysqlDriver::new()
        .open_session(&config, &creds)
        .await
        .expect("open MySQL session");

    let page = first_page(
        s.execute_query_with_params(
            "SELECT CONCAT(:a, '-', :b, '-', :a) AS v, ':a' AS lit, :n IS NULL AS isnull -- :z",
            &[text("b", "B"), text("a", "A"), null("n")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(cell(&page, 0, 0), "A-B-A");
    assert_eq!(cell(&page, 1, 0), ":a");
    assert_eq!(cell(&page, 2, 0), "1");

    let table = format!("invoke_params_{}", unique_suffix());
    let vars = [("t", table.as_str())];
    s.execute_query(
        &subst(
            Dialect::MySql,
            "CREATE TEMPORARY TABLE ${t} (i INT, s VARCHAR(32))",
            &vars,
        ),
        100,
    )
    .await
    .unwrap();
    let ins = s
        .execute_query_with_params(
            &subst(
                Dialect::MySql,
                "INSERT INTO ${t} VALUES (:i, :s), (:i + 1, :s)",
                &vars,
            ),
            &[text("s", "x`y"), text("i", "10")],
            100,
        )
        .await
        .unwrap();
    assert_eq!(ins.affected_rows, Some(2));
    let page = first_page(
        s.execute_query_with_params(
            &subst(
                Dialect::MySql,
                "SELECT i, s FROM ${t} WHERE i >= :i ORDER BY i",
                &vars,
            ),
            &[text("i", "10")],
            100,
        )
        .await
        .unwrap(),
    );
    assert_eq!(page.row_count, 2);
    assert_eq!(cell(&page, 0, 1), "11");
    assert_eq!(cell(&page, 1, 0), "x`y");

    // Binary-protocol streaming 100 -> 500 -> rest.
    let first = s
        .execute_query_with_params(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 900) SELECT x FROM c WHERE x > :min",
            &[text("min", "0")],
            db_mysql::INITIAL_PAGE_ROWS,
        )
        .await
        .unwrap()
        .first_page
        .unwrap();
    assert_eq!(first.page.row_count, 100);
    let second = s.fetch_next_page(db_mysql::NEXT_PAGE_ROWS).await.unwrap();
    assert_eq!(second.page.row_count, 500);
    let third = s.fetch_next_page(db_mysql::NEXT_PAGE_ROWS).await.unwrap();
    assert_eq!(third.page.row_count, 300);
    assert!(third.eof);

    assert!(matches!(
        s.execute_query_with_params("SELECT :missing", &[], 100)
            .await,
        Err(DbError::QueryError { .. })
    ));
    s.close().await.unwrap();
}
