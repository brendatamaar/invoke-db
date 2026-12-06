//! Live PostgreSQL test (`DATABASE_URL`, needs CREATE ROLE): `load_tables` column privileges.
//!
//! `load_tables` only asks the server for per-column privileges on tables whose table-level
//! SELECT/INSERT/UPDATE grants are incomplete (the 10,000-table list target depends on it) and
//! takes the table-level value everywhere else. This test proves the result is identical to
//! asking `has_column_privilege` for every column, using a restricted role that has: all
//! privileges, only column-level grants, only table-level SELECT, and nothing.

use std::panic::AssertUnwindSafe;
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::driver::{ConnectionConfig, Credentials, DbDriver, DbSession, TextQueryOptions};
use db_core::schema::{ColumnPrivileges, TableInfo};
use futures_util::FutureExt;

const PAGE: usize = 100;

fn unique_suffix() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    ((nanos ^ u128::from(std::process::id())) % 1_000_000_000) as u64
}

async fn exec(session: &mut Box<dyn DbSession>, sql: &str) {
    session
        .execute_query(sql, PAGE)
        .await
        .unwrap_or_else(|e| panic!("executing `{sql}` failed: {e}"));
}

fn column<'a>(tables: &'a [TableInfo], table: &str, column: &str) -> &'a ColumnPrivileges {
    tables
        .iter()
        .find(|t| t.name == table)
        .unwrap_or_else(|| panic!("table {table} not loaded"))
        .columns
        .iter()
        .find(|c| c.name == column)
        .unwrap_or_else(|| panic!("column {table}.{column} not loaded"))
        .privileges
        .as_ref()
        .unwrap_or_else(|| panic!("{table}.{column}: privileges missing"))
}

#[tokio::test]
async fn pg_load_tables_column_privileges_match_has_column_privilege() {
    let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        eprintln!(
            "[integration::pg_privileges_it] skipping pg_load_tables_column_privileges_match_has_column_privilege: DATABASE_URL is not set"
        );
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).expect("DATABASE_URL");
    let driver = db_pg::PgDriver::new();
    let mut admin = driver
        .open_session(&config, &creds)
        .await
        .expect("admin session");

    let n = unique_suffix();
    let schema = format!("priv_{n}");
    let role = format!("priv_r_{n}");
    let password = format!("pw{n}x");

    let outcome = AssertUnwindSafe(body(
        &driver, &config, &mut admin, &schema, &role, &password,
    ))
    .catch_unwind()
    .await;
    // Cleanup runs whether or not the assertions passed.
    let _ = admin
        .execute_query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"), PAGE)
        .await;
    let _ = admin
        .execute_query(&format!("DROP OWNED BY \"{role}\""), PAGE)
        .await;
    let _ = admin
        .execute_query(&format!("DROP ROLE IF EXISTS \"{role}\""), PAGE)
        .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn body(
    driver: &db_pg::PgDriver,
    config: &ConnectionConfig,
    admin: &mut Box<dyn DbSession>,
    schema: &str,
    role: &str,
    password: &str,
) {
    for sql in [
        format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"),
        format!("CREATE SCHEMA \"{schema}\""),
        format!("CREATE ROLE \"{role}\" LOGIN PASSWORD '{password}'"),
        format!("GRANT USAGE ON SCHEMA \"{schema}\" TO \"{role}\""),
        format!("CREATE TABLE \"{schema}\".t_full (a int, b text)"),
        format!("CREATE TABLE \"{schema}\".t_cols (a int, b text, c text)"),
        format!("CREATE TABLE \"{schema}\".t_sel (a int, b text)"),
        format!("CREATE TABLE \"{schema}\".t_none (a int)"),
        format!("GRANT ALL ON \"{schema}\".t_full TO \"{role}\""),
        format!("GRANT SELECT (a), UPDATE (b), INSERT (c) ON \"{schema}\".t_cols TO \"{role}\""),
        format!("GRANT SELECT ON \"{schema}\".t_sel TO \"{role}\""),
    ] {
        exec(admin, &sql).await;
    }

    let mut role_config = config.clone();
    role_config.username = role.to_string();
    let role_creds = Credentials {
        password: Some(password.to_string()),
    };
    let mut meta = driver
        .open_metadata_session(&role_config, &role_creds)
        .await
        .expect("restricted metadata session");
    let tables = meta.load_tables(schema).await.expect("load_tables");

    // Oracle: ask the server for every column, as the old query did.
    let oracle = meta
        .query_text(
            &format!(
                "SELECT c.relname::text, a.attname::text, \
                        has_column_privilege(c.oid, a.attnum, 'SELECT'), \
                        has_column_privilege(c.oid, a.attnum, 'INSERT'), \
                        has_column_privilege(c.oid, a.attnum, 'UPDATE') \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
                 WHERE n.nspname = '{schema}' AND c.relkind = 'r' \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY 1, a.attnum"
            ),
            TextQueryOptions::default(),
        )
        .await
        .expect("oracle query");
    assert_eq!(oracle.rows.len(), 8, "2+3+2+1 columns: {:?}", oracle.rows);
    for row in &oracle.rows {
        let cell = |i: usize| row[i].clone().unwrap_or_default();
        let (table, col) = (cell(0), cell(1));
        let got = column(&tables, &table, &col);
        assert_eq!(
            (got.can_select, got.can_insert, got.can_update),
            (cell(2) == "t", cell(3) == "t", cell(4) == "t"),
            "{table}.{col}: load_tables disagrees with has_column_privilege"
        );
    }

    // Explicit expectations (they also pin the interesting cases).
    let full = column(&tables, "t_full", "a");
    assert!(full.can_select && full.can_insert && full.can_update);
    // Column-only grants: table-level privileges are NOT held, columns differ individually.
    let tbl = |name: &str| tables.iter().find(|t| t.name == name).unwrap();
    assert!(!tbl("t_cols").privileges.can_select);
    let a = column(&tables, "t_cols", "a");
    assert_eq!(
        (a.can_select, a.can_insert, a.can_update),
        (true, false, false)
    );
    let b = column(&tables, "t_cols", "b");
    assert_eq!(
        (b.can_select, b.can_insert, b.can_update),
        (false, false, true)
    );
    let c = column(&tables, "t_cols", "c");
    assert_eq!(
        (c.can_select, c.can_insert, c.can_update),
        (false, true, false)
    );
    // Table-level SELECT only: columns can select, nothing else.
    let s = column(&tables, "t_sel", "b");
    assert_eq!(
        (s.can_select, s.can_insert, s.can_update),
        (true, false, false)
    );
    let none = column(&tables, "t_none", "a");
    assert_eq!(
        (none.can_select, none.can_insert, none.can_update),
        (false, false, false)
    );
}
