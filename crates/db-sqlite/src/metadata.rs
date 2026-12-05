//! SQLite metadata session (`sqlite_master` + `PRAGMA` catalog queries) running
//! on Tokio's blocking pool so the async runtime is never blocked.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use db_core::driver::{
    BoxFuture, ConnectionConfig, DbError, MetadataSession, TextQueryOptions, TextResult,
};
use db_core::schema::{
    ColumnInfo, DatabaseInfo, ForeignKeyInfo, ObjectKind, SchemaInfo, TableInfo, TablePrivileges,
};
use db_sql::dialect::{Dialect, quote_ident};
use rusqlite::Connection;

use crate::ddl::load_ddl_sync;
use crate::decoder::map_sqlite_error;
use crate::open_connection;

/// Dedicated metadata session for a SQLite connection profile.
pub struct SqliteMetadataSession {
    conn: Arc<Mutex<Connection>>,
    effective_read_only: bool,
}

impl SqliteMetadataSession {
    /// Open a SQLite metadata connection on a blocking worker thread.
    pub async fn connect(config: &ConnectionConfig) -> Result<Self, DbError> {
        let cfg = config.clone();
        let (conn, effective_read_only) =
            tokio::task::spawn_blocking(move || open_connection(&cfg))
                .await
                .map_err(|e| DbError::Internal(format!("metadata connect join error: {e}")))??;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            effective_read_only,
        })
    }

    async fn with_conn<T, F>(&self, op: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, bool) -> Result<T, DbError> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        let read_only = self.effective_read_only;
        tokio::task::spawn_blocking(move || {
            let guard = conn
                .lock()
                .map_err(|_| DbError::Internal("SQLite metadata connection poisoned".into()))?;
            op(&guard, read_only)
        })
        .await
        .map_err(|e| DbError::Internal(format!("metadata blocking task join error: {e}")))?
    }
}

/// Run one statement and render every cell as text.
fn query_text_sync(conn: &Connection, sql: &str, max_rows: usize) -> Result<TextResult, DbError> {
    use rusqlite::types::ValueRef;
    let mut stmt = conn.prepare(sql).map_err(map_sqlite_error)?;
    let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let ncols = columns.len();
    let mut rows = stmt.query([]).map_err(map_sqlite_error)?;
    let mut out_rows = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite_error)? {
        if out_rows.len() >= max_rows {
            break;
        }
        let mut cells = Vec::with_capacity(ncols);
        for i in 0..ncols {
            let cell = match row.get_ref(i).map_err(map_sqlite_error)? {
                ValueRef::Null => None,
                ValueRef::Integer(v) => Some(v.to_string()),
                ValueRef::Real(v) => Some(v.to_string()),
                ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Some(format!("<blob {} bytes>", b.len())),
            };
            cells.push(cell);
        }
        out_rows.push(cells);
    }
    Ok(TextResult {
        columns,
        rows: out_rows,
    })
}

impl MetadataSession for SqliteMetadataSession {
    fn query_text<'a>(
        &'a mut self,
        sql: &'a str,
        opts: TextQueryOptions,
    ) -> BoxFuture<'a, Result<TextResult, DbError>> {
        let sql = sql.to_string();
        Box::pin(async move {
            self.with_conn(move |conn, _read_only| {
                if opts.rollback_after {
                    conn.execute_batch("BEGIN").map_err(map_sqlite_error)?;
                }
                let result = query_text_sync(conn, &sql, opts.max_rows);
                if opts.rollback_after {
                    let rollback = conn.execute_batch("ROLLBACK");
                    if result.is_ok() {
                        rollback.map_err(map_sqlite_error)?;
                    }
                }
                result
            })
            .await
        })
    }

    fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
        Box::pin(async move {
            self.with_conn(|conn, _| load_databases_sync(conn)).await
        })
    }

    fn load_schemas<'a>(
        &'a mut self,
        _database: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
        Box::pin(async move {
            self.with_conn(|conn, _| load_schemas_sync(conn)).await
        })
    }

    fn load_tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
        let schema_owned = schema.to_string();
        Box::pin(async move {
            self.with_conn(move |conn, read_only| {
                load_tables_sync(conn, &schema_owned, read_only)
            })
            .await
        })
    }

    fn load_ddl<'a>(
        &'a mut self,
        schema: &'a str,
        object_name: &'a str,
        kind: ObjectKind,
    ) -> BoxFuture<'a, Result<String, DbError>> {
        let schema_owned = schema.to_string();
        let obj_owned = object_name.to_string();
        Box::pin(async move {
            self.with_conn(move |conn, _| load_ddl_sync(conn, &schema_owned, &obj_owned, kind))
                .await
        })
    }
}

fn list_attached_database_names(conn: &Connection) -> Result<Vec<String>, DbError> {
    let mut stmt = conn
        .prepare("PRAGMA database_list")
        .map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(map_sqlite_error)?;

    let mut names = Vec::new();
    for row in rows {
        names.push(row.map_err(map_sqlite_error)?);
    }
    Ok(names)
}

fn load_databases_sync(conn: &Connection) -> Result<Vec<DatabaseInfo>, DbError> {
    let names = list_attached_database_names(conn)?;
    Ok(names
        .into_iter()
        .map(|name| DatabaseInfo {
            schemas: vec![name.clone()],
            name,
        })
        .collect())
}

fn load_schemas_sync(conn: &Connection) -> Result<Vec<SchemaInfo>, DbError> {
    let db_names = list_attached_database_names(conn)?;
    let mut schemas = Vec::with_capacity(db_names.len());

    for schema_name in db_names {
        let q_schema = quote_ident_err(&schema_name)?;
        let sql = format!(
            "SELECT name, type FROM {q_schema}.sqlite_master \
             WHERE type IN ('table', 'view') \
               AND name NOT LIKE 'sqlite_%' \
             ORDER BY name"
        );
        let mut stmt = conn.prepare(&sql).map_err(map_sqlite_error)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(map_sqlite_error)?;

        let mut tables = Vec::new();
        let mut views = Vec::new();
        for row in rows {
            let (name, obj_type) = row.map_err(map_sqlite_error)?;
            if obj_type.eq_ignore_ascii_case("view") {
                views.push(name);
            } else {
                tables.push(name);
            }
        }

        schemas.push(SchemaInfo {
            name: schema_name,
            tables,
            views,
            functions: Vec::new(),
        });
    }

    Ok(schemas)
}

fn load_tables_sync(
    conn: &Connection,
    schema: &str,
    effective_read_only: bool,
) -> Result<Vec<TableInfo>, DbError> {
    let schema_name = if schema.trim().is_empty() {
        "main"
    } else {
        schema
    };
    let q_schema = quote_ident_err(schema_name)?;

    let objects_sql = format!(
        "SELECT name, type FROM {q_schema}.sqlite_master \
         WHERE type IN ('table', 'view') \
           AND name NOT LIKE 'sqlite_%' \
         ORDER BY name"
    );

    let mut obj_stmt = conn.prepare(&objects_sql).map_err(map_sqlite_error)?;
    let obj_rows = obj_stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(map_sqlite_error)?;

    let mut objects = Vec::new();
    for row in obj_rows {
        objects.push(row.map_err(map_sqlite_error)?);
    }

    let mut out = Vec::with_capacity(objects.len());
    for (name, obj_type) in objects {
        let kind = if obj_type.eq_ignore_ascii_case("view") {
            ObjectKind::View
        } else {
            ObjectKind::Table
        };

        let columns = load_columns_sync(conn, &q_schema, &name)?;
        let foreign_keys = if kind == ObjectKind::Table {
            load_foreign_keys_sync(conn, schema_name, &q_schema, &name)?
        } else {
            Vec::new()
        };

        let privileges = if effective_read_only || kind != ObjectKind::Table {
            TablePrivileges::read_only()
        } else {
            TablePrivileges::all()
        };

        out.push(TableInfo {
            schema: schema_name.to_string(),
            name,
            kind,
            columns,
            foreign_keys,
            privileges,
            estimated_rows: None,
        });
    }

    Ok(out)
}

fn load_columns_sync(
    conn: &Connection,
    q_schema: &str,
    table_name: &str,
) -> Result<Vec<ColumnInfo>, DbError> {
    let q_table = quote_ident_err(table_name)?;
    let sql = format!("PRAGMA {q_schema}.table_info({q_table})");
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| {
            let cid: i64 = row.get(0)?;
            let name: String = row.get(1)?;
            let data_type: String = row.get(2)?;
            let notnull: i64 = row.get(3)?;
            let default_expr: Option<String> = row.get(4)?;
            let pk: i64 = row.get(5)?;
            Ok(ColumnInfo {
                name,
                data_type,
                nullable: notnull == 0,
                default_expr,
                is_primary_key: pk > 0,
                ordinal: u32::try_from(cid).unwrap_or(0).saturating_add(1),
                privileges: None,
            })
        })
        .map_err(map_sqlite_error)?;

    let mut columns = Vec::new();
    for row in rows {
        columns.push(row.map_err(map_sqlite_error)?);
    }
    Ok(columns)
}

struct FkRow {
    seq: i64,
    target_table: String,
    from_col: String,
    to_col: Option<String>,
}

fn load_foreign_keys_sync(
    conn: &Connection,
    schema_name: &str,
    q_schema: &str,
    table_name: &str,
) -> Result<Vec<ForeignKeyInfo>, DbError> {
    let q_table = quote_ident_err(table_name)?;
    let sql = format!("PRAGMA {q_schema}.foreign_key_list({q_table})");
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                FkRow {
                    seq: row.get(1)?,
                    target_table: row.get(2)?,
                    from_col: row.get(3)?,
                    to_col: row.get(4)?,
                },
            ))
        })
        .map_err(map_sqlite_error)?;

    let mut grouped: BTreeMap<i64, Vec<FkRow>> = BTreeMap::new();
    for row in rows {
        let (id, part) = row.map_err(map_sqlite_error)?;
        grouped.entry(id).or_default().push(part);
    }

    let mut fks = Vec::with_capacity(grouped.len());
    for (fk_id, mut parts) in grouped {
        parts.sort_by_key(|p| p.seq);
        let Some(first) = parts.first() else {
            continue;
        };
        let target_table = first.target_table.clone();
        let source_columns: Vec<String> = parts.iter().map(|p| p.from_col.clone()).collect();

        let has_implicit_target = parts.iter().any(|p| p.to_col.is_none());
        let target_columns = if has_implicit_target {
            let pks = load_primary_key_columns_sync(conn, q_schema, &target_table)?;
            if pks.len() == parts.len() {
                pks
            } else {
                parts
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        p.to_col
                            .clone()
                            .or_else(|| pks.get(i).cloned())
                            .unwrap_or_default()
                    })
                    .collect()
            }
        } else {
            parts
                .into_iter()
                .map(|p| p.to_col.unwrap_or_default())
                .collect()
        };

        fks.push(ForeignKeyInfo {
            name: format!("fk_{table_name}_{fk_id}"),
            source_schema: schema_name.to_string(),
            source_table: table_name.to_string(),
            source_columns,
            target_schema: schema_name.to_string(),
            target_table,
            target_columns,
        });
    }

    Ok(fks)
}

fn load_primary_key_columns_sync(
    conn: &Connection,
    q_schema: &str,
    table_name: &str,
) -> Result<Vec<String>, DbError> {
    let q_table = quote_ident_err(table_name)?;
    let sql = format!("PRAGMA {q_schema}.table_info({q_table})");
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(5)?, row.get::<_, String>(1)?))
        })
        .map_err(map_sqlite_error)?;

    let mut pk_cols: Vec<(i64, String)> = Vec::new();
    for row in rows {
        let (pk_order, col_name) = row.map_err(map_sqlite_error)?;
        if pk_order > 0 {
            pk_cols.push((pk_order, col_name));
        }
    }
    pk_cols.sort_by_key(|(order, _)| *order);
    Ok(pk_cols.into_iter().map(|(_, name)| name).collect())
}

fn quote_ident_err(ident: &str) -> Result<String, DbError> {
    quote_ident(Dialect::Sqlite, ident).map_err(|e| DbError::QueryError {
        code: None,
        message: format!("invalid SQLite identifier '{ident}': {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_composite_foreign_keys_by_id_in_seq_order() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tenants (
                org_id INTEGER NOT NULL,
                env_id INTEGER NOT NULL,
                name TEXT,
                PRIMARY KEY (org_id, env_id)
            );
            CREATE TABLE workloads (
                id INTEGER PRIMARY KEY,
                org_id INTEGER NOT NULL,
                env_id INTEGER NOT NULL,
                FOREIGN KEY (org_id, env_id) REFERENCES tenants (org_id, env_id)
            );
            CREATE VIEW workload_summary AS SELECT id, org_id FROM workloads;",
        )
        .unwrap();

        let dbs = load_databases_sync(&conn).unwrap();
        assert!(dbs.iter().any(|d| d.name == "main"));

        let schemas = load_schemas_sync(&conn).unwrap();
        let main = schemas.iter().find(|s| s.name == "main").unwrap();
        assert_eq!(main.tables, vec!["tenants", "workloads"]);
        assert_eq!(main.views, vec!["workload_summary"]);

        let tables = load_tables_sync(&conn, "main", false).unwrap();
        let workloads = tables.iter().find(|t| t.name == "workloads").unwrap();
        assert_eq!(workloads.privileges, TablePrivileges::all());
        assert_eq!(workloads.foreign_keys.len(), 1);
        assert_eq!(
            workloads.foreign_keys[0].source_columns,
            vec!["org_id", "env_id"]
        );
        assert_eq!(workloads.foreign_keys[0].target_table, "tenants");
        assert_eq!(
            workloads.foreign_keys[0].target_columns,
            vec!["org_id", "env_id"]
        );

        let view = tables.iter().find(|t| t.name == "workload_summary").unwrap();
        assert_eq!(view.kind, ObjectKind::View);
        assert_eq!(view.privileges, TablePrivileges::read_only());

        let ro_tables = load_tables_sync(&conn, "main", true).unwrap();
        let ro_workloads = ro_tables.iter().find(|t| t.name == "workloads").unwrap();
        assert_eq!(ro_workloads.privileges, TablePrivileges::read_only());
    }
}
