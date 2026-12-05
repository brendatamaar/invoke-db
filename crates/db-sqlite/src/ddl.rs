//! SQLite DDL extraction from `sqlite_master` (`CREATE TABLE`/`VIEW`, plus
//! associated `CREATE INDEX` and `CREATE TRIGGER` statements).

use db_core::driver::DbError;
use db_core::schema::ObjectKind;
use db_sql::dialect::{Dialect, quote_ident};
use rusqlite::{Connection, OptionalExtension};

use crate::decoder::map_sqlite_error;

/// Load DDL for a SQLite table or view from `<schema>.sqlite_master`, including
/// any associated `CREATE INDEX` and `CREATE TRIGGER` statements belonging to `tbl_name`.
pub fn load_ddl_sync(
    conn: &Connection,
    schema: &str,
    object_name: &str,
    kind: ObjectKind,
) -> Result<String, DbError> {
    let schema_name = if schema.trim().is_empty() {
        "main"
    } else {
        schema
    };

    let master_type = match kind {
        ObjectKind::Table => "table",
        ObjectKind::View | ObjectKind::MaterializedView => "view",
        ObjectKind::Function | ObjectKind::Procedure => {
            return Err(DbError::Unsupported(
                "SQLite does not store server-side functions or procedures in sqlite_master".into(),
            ));
        }
    };

    let q_schema = quote_ident(Dialect::Sqlite, schema_name).map_err(|e| DbError::QueryError {
        code: None,
        message: format!("invalid schema identifier '{schema_name}': {e}"),
    })?;

    let main_sql_query = format!(
        "SELECT sql FROM {q_schema}.sqlite_master \
         WHERE type = ?1 AND name = ?2 COLLATE NOCASE"
    );

    let main_ddl: Option<String> = conn
        .query_row(&main_sql_query, [master_type, object_name], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()
        .map_err(map_sqlite_error)?
        .flatten();

    let Some(main_ddl) = main_ddl else {
        return Err(DbError::QueryError {
            code: None,
            message: format!("SQLite object '{schema_name}.{object_name}' not found"),
        });
    };

    let mut statements = vec![ensure_semicolon(&main_ddl)];

    let extras_query = format!(
        "SELECT sql FROM {q_schema}.sqlite_master \
         WHERE type IN ('index', 'trigger') \
           AND tbl_name = ?1 COLLATE NOCASE \
           AND sql IS NOT NULL \
         ORDER BY CASE type WHEN 'index' THEN 0 ELSE 1 END, name"
    );

    let mut stmt = conn.prepare(&extras_query).map_err(map_sqlite_error)?;
    let extra_rows = stmt
        .query_map([object_name], |row| row.get::<_, String>(0))
        .map_err(map_sqlite_error)?;

    for row in extra_rows {
        let ddl = row.map_err(map_sqlite_error)?;
        statements.push(ensure_semicolon(&ddl));
    }

    Ok(statements.join("\n\n"))
}

fn ensure_semicolon(sql: &str) -> String {
    let trimmed = sql.trim();
    if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_table_index_and_trigger_ddl_with_semicolons() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (
                id INTEGER PRIMARY KEY,
                email TEXT NOT NULL UNIQUE
            );
            CREATE INDEX idx_accounts_email ON accounts (email);
            CREATE TRIGGER trg_accounts_noop AFTER INSERT ON accounts BEGIN SELECT 1; END;
            CREATE VIEW active_accounts AS SELECT id, email FROM accounts;",
        )
        .unwrap();

        let table_ddl = load_ddl_sync(&conn, "main", "accounts", ObjectKind::Table).unwrap();
        assert!(table_ddl.contains("CREATE TABLE accounts"));
        assert!(table_ddl.contains("CREATE INDEX idx_accounts_email"));
        assert!(table_ddl.contains("CREATE TRIGGER trg_accounts_noop"));
        assert!(table_ddl.ends_with(';'));

        let view_ddl = load_ddl_sync(&conn, "main", "active_accounts", ObjectKind::View).unwrap();
        assert!(view_ddl.contains("CREATE VIEW active_accounts"));
        assert!(view_ddl.ends_with(';'));
    }
}
