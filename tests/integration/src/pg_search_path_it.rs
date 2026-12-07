//! Live PostgreSQL test (`DATABASE_URL`, needs CREATE ROLE): an edit of a result
//! whose table was typed without a schema goes to the table the server read,
//! also when the role's `search_path` does not start at `public`.

use std::panic::AssertUnwindSafe;
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::driver::{
    ConnectionConfig, Credentials, DbDriver, DbEngine, DbSession, TextQueryOptions,
};
use db_core::schema::SchemaCache;
use db_core::storage::ResultTable;
use futures_util::FutureExt;
use invoke_db_app::grid_panel::{
    EditableTableTarget, GridEditController, SEARCH_PATH_NAMES_SQL, SearchPathNames,
    unqualified_schema,
};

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

struct Names {
    schema: String,
    role: String,
    shared: String,
    public_only: String,
}

#[tokio::test]
async fn pg_unqualified_edits_follow_the_role_search_path() {
    let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        eprintln!(
            "[integration::pg_search_path_it] skipping pg_unqualified_edits_follow_the_role_search_path: DATABASE_URL is not set"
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
    let names = Names {
        schema: format!("path_{n}"),
        role: format!("path_r_{n}"),
        shared: format!("users_{n}"),
        public_only: format!("orders_{n}"),
    };
    let outcome = AssertUnwindSafe(body(&driver, &config, &mut admin, &names))
        .catch_unwind()
        .await;
    // Cleanup runs whether or not the assertions passed.
    for sql in [
        format!("DROP SCHEMA IF EXISTS {} CASCADE", names.schema),
        format!("DROP TABLE IF EXISTS public.{}", names.shared),
        format!("DROP TABLE IF EXISTS public.{}", names.public_only),
        format!("DROP OWNED BY {}", names.role),
        format!("DROP ROLE IF EXISTS {}", names.role),
    ] {
        let _ = admin.execute_query(&sql, PAGE).await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn body(
    driver: &db_pg::PgDriver,
    config: &ConnectionConfig,
    admin: &mut Box<dyn DbSession>,
    names: &Names,
) {
    let Names {
        schema,
        role,
        shared,
        public_only,
    } = names;
    let password = format!("pw{role}x");
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE ROLE {role} LOGIN PASSWORD '{password}'"),
        format!("GRANT USAGE ON SCHEMA {schema} TO {role}"),
        format!("CREATE TABLE {schema}.{shared} (id int PRIMARY KEY, name text)"),
        format!("CREATE TABLE public.{shared} (id int PRIMARY KEY, name text)"),
        format!("CREATE TABLE public.{public_only} (id int PRIMARY KEY)"),
        format!("INSERT INTO {schema}.{shared} VALUES (1, 'in_schema')"),
        format!("INSERT INTO public.{shared} VALUES (1, 'in_public')"),
        format!("GRANT ALL ON {schema}.{shared}, public.{shared}, public.{public_only} TO {role}"),
        format!("ALTER ROLE {role} SET search_path = {schema}, public"),
    ] {
        exec(admin, &sql).await;
    }

    let mut role_config = config.clone();
    role_config.username = role.clone();
    let creds = Credentials {
        password: Some(password),
    };
    let mut meta = driver
        .open_metadata_session(&role_config, &creds)
        .await
        .expect("role metadata session");
    let answer = meta
        .query_text(
            SEARCH_PATH_NAMES_SQL,
            TextQueryOptions {
                max_rows: 200_000,
                rollback_after: false,
            },
        )
        .await
        .expect("search_path lookup");
    let found = SearchPathNames::from_rows(&answer.rows);
    let resolve = |table: &str| {
        unqualified_schema(
            DbEngine::Postgres,
            &role_config.database,
            Some(&found),
            table,
        )
    };
    assert_eq!(resolve(shared).as_deref(), Some(schema.as_str()));
    assert_eq!(resolve(public_only).as_deref(), Some("public"));

    // What a query tab does: read by bare name, edit the resolved table.
    let mut tab = driver
        .open_session(&role_config, &creds)
        .await
        .expect("role tab session");
    let first = tab
        .execute_query(&format!("SELECT id, name FROM {shared}"), PAGE)
        .await
        .expect("select by bare name");
    let mut rows = ResultTable::new();
    rows.set_schema(first.schema.expect("columns").columns);
    rows.push_page(first.first_page.expect("page").page);
    let target_schema = resolve(shared).expect("resolved");
    let mut cache = SchemaCache::new();
    cache.upsert_tables_batch(meta.load_tables(&target_schema).await.expect("load_tables"));
    let target =
        EditableTableTarget::discover(DbEngine::Postgres, &target_schema, shared, &rows, &cache)
            .expect("editable table");
    let mut edits = GridEditController::from_table_and_schema(target, &rows, &cache);
    edits.stage_update(0, 1, Some("edited".into())).unwrap();
    let batch = edits.open_review().expect("review SQL");
    for span in db_sql::executable_statements(&batch) {
        exec(&mut tab, span.trimmed_text(&batch)).await;
    }

    let value = meta
        .query_text(
            &format!(
                "SELECT (SELECT name FROM {schema}.{shared}), (SELECT name FROM public.{shared})"
            ),
            TextQueryOptions::default(),
        )
        .await
        .expect("read back");
    assert_eq!(
        value.rows,
        [[Some("edited".to_string()), Some("in_public".to_string())]]
    );
}
