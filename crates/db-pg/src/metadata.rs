//! Dedicated PostgreSQL metadata session (`pg_catalog` batched queries + DDL generation).
//!
//! All catalog queries are batched per database/schema (zero N+1 queries) to meet
//! the `< 500 ms` target for 10,000+ table schemas.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use db_core::driver::{
    BoxFuture, ConnectionConfig, Credentials, DbError, MetadataSession, TextQueryOptions, TextResult,
};
use db_core::schema::{
    ColumnInfo, ColumnPrivileges, DatabaseInfo, ForeignKeyInfo, ObjectKind, SchemaInfo, TableInfo,
    TablePrivileges,
};
use db_transport::Transport;
use tokio_postgres::{Client, SimpleQueryMessage};

use crate::ddl::{
    DdlColumnSpec, DdlConstraintSpec, render_materialized_view_ddl, render_routine_ddl,
    render_table_ddl, render_view_ddl,
};
use crate::decoder::map_pg_error;
use crate::session::connect_pg_client;

/// Dedicated PostgreSQL metadata connection implementing [`db_core::MetadataSession`].
pub struct PgMetadataSession {
    client: Client,
    transport: Arc<dyn Transport>,
    config: ConnectionConfig,
    creds: Credentials,
}

impl PgMetadataSession {
    /// Open a dedicated metadata connection routed through `transport`.
    pub async fn connect(
        transport: Arc<dyn Transport>,
        config: &ConnectionConfig,
        creds: &Credentials,
    ) -> Result<Self, DbError> {
        let (client, _endpoint) = connect_pg_client(&transport, config, creds).await?;
        Ok(Self {
            client,
            transport,
            config: config.clone(),
            creds: creds.clone(),
        })
    }

    async fn load_schemas_on_client(client: &Client) -> Result<Vec<SchemaInfo>, DbError> {
        const SQL_NAMESPACES: &str = "\
            SELECT nspname::text \
            FROM pg_catalog.pg_namespace \
            WHERE nspname NOT LIKE 'pg_toast%' \
              AND nspname NOT LIKE 'pg_temp%' \
            ORDER BY nspname";

        const SQL_RELATIONS: &str = "\
            SELECT n.nspname::text, c.relname::text, c.relkind::text \
            FROM pg_catalog.pg_class c \
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
            WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') \
              AND n.nspname NOT LIKE 'pg_toast%' \
              AND n.nspname NOT LIKE 'pg_temp%' \
            ORDER BY n.nspname, c.relname";

        const SQL_FUNCTIONS: &str = "\
            SELECT DISTINCT n.nspname::text AS nsp, p.proname::text AS fn \
            FROM pg_catalog.pg_proc p \
            JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
            WHERE n.nspname NOT LIKE 'pg_toast%' \
              AND n.nspname NOT LIKE 'pg_temp%' \
            ORDER BY nsp, fn";

        let ns_rows = client
            .query(SQL_NAMESPACES, &[])
            .await
            .map_err(|e| map_pg_error(&e))?;

        let mut schemas: BTreeMap<String, SchemaInfo> = BTreeMap::new();
        for row in ns_rows {
            let name: String = row.get(0);
            schemas.insert(
                name.clone(),
                SchemaInfo {
                    name,
                    tables: Vec::new(),
                    views: Vec::new(),
                    functions: Vec::new(),
                },
            );
        }

        let rel_rows = client
            .query(SQL_RELATIONS, &[])
            .await
            .map_err(|e| map_pg_error(&e))?;
        for row in rel_rows {
            let nsp: String = row.get(0);
            let rel: String = row.get(1);
            let relkind: String = row.get(2);
            if let Some(schema) = schemas.get_mut(&nsp) {
                match relkind.as_str() {
                    "r" | "p" | "f" => schema.tables.push(rel),
                    "v" | "m" => schema.views.push(rel),
                    _ => {}
                }
            }
        }

        let fn_rows = client
            .query(SQL_FUNCTIONS, &[])
            .await
            .map_err(|e| map_pg_error(&e))?;
        for row in fn_rows {
            let nsp: String = row.get(0);
            let proname: String = row.get(1);
            if let Some(schema) = schemas.get_mut(&nsp) {
                schema.functions.push(proname);
            }
        }

        Ok(schemas.into_values().collect())
    }

    async fn load_table_ddl(&self, schema: &str, table: &str) -> Result<String, DbError> {
        const SQL_EXISTS: &str = "\
            SELECT c.oid \
            FROM pg_catalog.pg_class c \
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
            WHERE n.nspname = $1 \
              AND c.relname = $2 \
              AND c.relkind IN ('r', 'p', 'f')";

        let exists = self
            .client
            .query_opt(SQL_EXISTS, &[&schema, &table])
            .await
            .map_err(|e| map_pg_error(&e))?;
        let Some(rel_row) = exists else {
            return Err(DbError::QueryError {
                code: None,
                message: format!("table {schema}.{table} not found"),
            });
        };
        let table_oid: u32 = rel_row.get(0);

        const SQL_COLUMNS: &str = "\
            SELECT \
                a.attname::text, \
                pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type, \
                NOT a.attnotnull AS nullable, \
                pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_expr, \
                a.attidentity::text, \
                a.attgenerated::text \
            FROM pg_catalog.pg_attribute a \
            LEFT JOIN pg_catalog.pg_attrdef ad \
                   ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
            WHERE a.attrelid = $1 \
              AND a.attnum > 0 \
              AND NOT a.attisdropped \
            ORDER BY a.attnum";

        const SQL_CONSTRAINTS: &str = "\
            SELECT \
                con.conname::text, \
                pg_catalog.pg_get_constraintdef(con.oid, true) AS definition \
            FROM pg_catalog.pg_constraint con \
            WHERE con.conrelid = $1 \
              AND con.contype IN ('p', 'u', 'f', 'c') \
            ORDER BY \
                CASE con.contype \
                    WHEN 'p' THEN 0 \
                    WHEN 'u' THEN 1 \
                    WHEN 'f' THEN 2 \
                    WHEN 'c' THEN 3 \
                    ELSE 4 \
                END, \
                con.conname";

        const SQL_INDEXES: &str = "\
            SELECT pg_catalog.pg_get_indexdef(i.indexrelid) \
            FROM pg_catalog.pg_index i \
            LEFT JOIN pg_catalog.pg_constraint con ON con.conindid = i.indexrelid \
            WHERE i.indrelid = $1 \
              AND con.oid IS NULL \
            ORDER BY i.indexrelid";

        let col_rows = self
            .client
            .query(SQL_COLUMNS, &[&table_oid])
            .await
            .map_err(|e| map_pg_error(&e))?;
        let columns: Vec<DdlColumnSpec> = col_rows
            .into_iter()
            .map(|r| {
                let identity_raw: String = r.get(4);
                let generated_raw: String = r.get(5);
                DdlColumnSpec {
                    name: r.get(0),
                    data_type: r.get(1),
                    nullable: r.get(2),
                    default_expr: r.get(3),
                    identity: (!identity_raw.is_empty()).then_some(identity_raw),
                    generated: (!generated_raw.is_empty()).then_some(generated_raw),
                }
            })
            .collect();

        let con_rows = self
            .client
            .query(SQL_CONSTRAINTS, &[&table_oid])
            .await
            .map_err(|e| map_pg_error(&e))?;
        let constraints: Vec<DdlConstraintSpec> = con_rows
            .into_iter()
            .map(|r| DdlConstraintSpec {
                name: r.get(0),
                definition: r.get(1),
            })
            .collect();

        let idx_rows = self
            .client
            .query(SQL_INDEXES, &[&table_oid])
            .await
            .map_err(|e| map_pg_error(&e))?;
        let indexes: Vec<String> = idx_rows.into_iter().map(|r| r.get(0)).collect();

        render_table_ddl(schema, table, &columns, &constraints, &indexes)
    }

    async fn load_view_ddl(
        &self,
        schema: &str,
        view: &str,
        materialized: bool,
    ) -> Result<String, DbError> {
        let relkind = if materialized { "m" } else { "v" };
        const SQL_VIEW: &str = "\
            SELECT c.oid, pg_catalog.pg_get_viewdef(c.oid, true) \
            FROM pg_catalog.pg_class c \
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
            WHERE n.nspname = $1 \
              AND c.relname = $2 \
              AND c.relkind::text = $3";

        let row = self
            .client
            .query_opt(SQL_VIEW, &[&schema, &view, &relkind])
            .await
            .map_err(|e| map_pg_error(&e))?
            .ok_or_else(|| DbError::QueryError {
                code: None,
                message: format!("view {schema}.{view} not found"),
            })?;

        let view_oid: u32 = row.get(0);
        let select_sql: String = row.get(1);

        if materialized {
            const SQL_MATVIEW_INDEXES: &str = "\
                SELECT pg_catalog.pg_get_indexdef(i.indexrelid) \
                FROM pg_catalog.pg_index i \
                WHERE i.indrelid = $1 \
                ORDER BY i.indexrelid";
            let idx_rows = self
                .client
                .query(SQL_MATVIEW_INDEXES, &[&view_oid])
                .await
                .map_err(|e| map_pg_error(&e))?;
            let indexes: Vec<String> = idx_rows.into_iter().map(|r| r.get(0)).collect();
            render_materialized_view_ddl(schema, view, &select_sql, &indexes)
        } else {
            render_view_ddl(schema, view, &select_sql)
        }
    }

    async fn load_routine_ddl(
        &self,
        schema: &str,
        routine: &str,
        is_procedure: bool,
    ) -> Result<String, DbError> {
        let sql = if is_procedure {
            "\
            SELECT pg_catalog.pg_get_functiondef(p.oid) \
            FROM pg_catalog.pg_proc p \
            JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
            WHERE n.nspname = $1 \
              AND p.proname = $2 \
              AND p.prokind = 'p' \
            ORDER BY p.oid"
        } else {
            "\
            SELECT pg_catalog.pg_get_functiondef(p.oid) \
            FROM pg_catalog.pg_proc p \
            JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
            WHERE n.nspname = $1 \
              AND p.proname = $2 \
              AND p.prokind <> 'p' \
            ORDER BY p.oid"
        };

        let rows = self
            .client
            .query(sql, &[&schema, &routine])
            .await
            .map_err(|e| map_pg_error(&e))?;

        if rows.is_empty() {
            return Err(DbError::QueryError {
                code: None,
                message: format!("routine {schema}.{routine} not found"),
            });
        }

        let defs: Vec<String> = rows.into_iter().map(|r| r.get(0)).collect();
        Ok(render_routine_ddl(&defs))
    }
}

/// Collect simple-query messages into a [`TextResult`] (last result set wins).
fn simple_messages_to_text(msgs: Vec<SimpleQueryMessage>, max_rows: usize) -> TextResult {
    let mut out = TextResult::default();
    let mut fresh_set = true;
    for msg in msgs {
        match msg {
            SimpleQueryMessage::RowDescription(cols) => {
                out = TextResult {
                    columns: cols.iter().map(|c| c.name().to_string()).collect(),
                    rows: Vec::new(),
                };
                fresh_set = false;
            }
            SimpleQueryMessage::Row(row) => {
                if fresh_set {
                    out = TextResult {
                        columns: row.columns().iter().map(|c| c.name().to_string()).collect(),
                        rows: Vec::new(),
                    };
                    fresh_set = false;
                }
                if out.rows.len() < max_rows {
                    out.rows
                        .push((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect());
                }
            }
            SimpleQueryMessage::CommandComplete(_) => fresh_set = true,
            _ => {}
        }
    }
    out
}

impl MetadataSession for PgMetadataSession {
    fn query_text<'a>(
        &'a mut self,
        sql: &'a str,
        opts: TextQueryOptions,
    ) -> BoxFuture<'a, Result<TextResult, DbError>> {
        Box::pin(async move {
            if opts.rollback_after {
                self.client
                    .batch_execute("BEGIN")
                    .await
                    .map_err(|e| map_pg_error(&e))?;
            }
            let result = self
                .client
                .simple_query(sql)
                .await
                .map_err(|e| map_pg_error(&e));
            if opts.rollback_after {
                // Always roll back, even after an error (EXPLAIN ANALYZE executes).
                let rollback = self.client.batch_execute("ROLLBACK").await;
                if result.is_ok() {
                    rollback.map_err(|e| map_pg_error(&e))?;
                }
            }
            Ok(simple_messages_to_text(result?, opts.max_rows))
        })
    }

    fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
        Box::pin(async move {
            let configured_db = self.config.database.trim();
            if !configured_db.is_empty() {
                return Ok(vec![DatabaseInfo {
                    name: configured_db.to_string(),
                    schemas: Vec::new(),
                }]);
            }
            const SQL: &str = "\
                SELECT datname::text \
                FROM pg_catalog.pg_database \
                WHERE NOT datistemplate \
                ORDER BY datname";
            let rows = self
                .client
                .query(SQL, &[])
                .await
                .map_err(|e| map_pg_error(&e))?;
            Ok(rows
                .into_iter()
                .map(|r| DatabaseInfo {
                    name: r.get(0),
                    schemas: Vec::new(),
                })
                .collect())
        })
    }

    fn load_schemas<'a>(
        &'a mut self,
        database: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
        Box::pin(async move {
            if database.is_empty() || database == self.config.database {
                Self::load_schemas_on_client(&self.client).await
            } else {
                let mut alt_config = self.config.clone();
                alt_config.database = database.to_string();
                let (alt_client, _endpoint) =
                    connect_pg_client(&self.transport, &alt_config, &self.creds).await?;
                Self::load_schemas_on_client(&alt_client).await
            }
        })
    }

    fn load_tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
        Box::pin(async move {
            const SQL_TABLES: &str = "\
                SELECT \
                    c.oid, \
                    c.relname::text, \
                    c.relkind::text, \
                    CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END AS estimated_rows, \
                    has_table_privilege(c.oid, 'SELECT') AS can_select, \
                    has_table_privilege(c.oid, 'INSERT') AS can_insert, \
                    has_table_privilege(c.oid, 'UPDATE') AS can_update, \
                    has_table_privilege(c.oid, 'DELETE') AS can_delete \
                FROM pg_catalog.pg_class c \
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                WHERE n.nspname = $1 \
                  AND c.relkind IN ('r', 'p', 'f', 'v', 'm') \
                ORDER BY c.relname";

            let table_rows = self
                .client
                .query(SQL_TABLES, &[&schema])
                .await
                .map_err(|e| map_pg_error(&e))?;

            if table_rows.is_empty() {
                return Ok(Vec::new());
            }

            let mut tables: Vec<TableInfo> = Vec::with_capacity(table_rows.len());
            let mut oid_to_idx: HashMap<u32, usize> = HashMap::with_capacity(table_rows.len());
            // Tables whose table-level SELECT/INSERT/UPDATE grants are not all held: only for these
            // can a column-level grant differ from the table-level one, so only these need the
            // (expensive, per-column) `has_column_privilege` calls below.
            let mut needs_column_privilege_check: Vec<u32> = Vec::new();

            for row in table_rows {
                let oid: u32 = row.get(0);
                let name: String = row.get(1);
                let relkind: String = row.get(2);
                let estimated_rows: Option<i64> = row.get(3);
                let privileges = TablePrivileges {
                    can_select: row.get(4),
                    can_insert: row.get(5),
                    can_update: row.get(6),
                    can_delete: row.get(7),
                };
                let kind = match relkind.as_str() {
                    "v" => ObjectKind::View,
                    "m" => ObjectKind::MaterializedView,
                    _ => ObjectKind::Table,
                };
                if !(privileges.can_select && privileges.can_insert && privileges.can_update) {
                    needs_column_privilege_check.push(oid);
                }
                oid_to_idx.insert(oid, tables.len());
                tables.push(TableInfo {
                    schema: schema.to_string(),
                    name,
                    kind,
                    columns: Vec::new(),
                    foreign_keys: Vec::new(),
                    privileges,
                    estimated_rows,
                });
            }

            // Batched primary-key lookup across the entire schema.
            const SQL_PKS: &str = "\
                SELECT con.conrelid, con.conkey \
                FROM pg_catalog.pg_constraint con \
                JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                WHERE n.nspname = $1 \
                  AND con.contype = 'p'";

            let pk_rows = self
                .client
                .query(SQL_PKS, &[&schema])
                .await
                .map_err(|e| map_pg_error(&e))?;
            let mut pk_cols: HashSet<(u32, i16)> = HashSet::new();
            for row in pk_rows {
                let rel_oid: u32 = row.get(0);
                let conkey: Vec<i16> = row.get(1);
                for attnum in conkey {
                    pk_cols.insert((rel_oid, attnum));
                }
            }

            // Batched column + default + column privilege lookup across the entire schema.
            const SQL_COLUMNS: &str = "\
                SELECT \
                    c.oid, \
                    a.attnum, \
                    a.attname::text, \
                    pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type, \
                    NOT a.attnotnull AS nullable, \
                    pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_expr, \
                    CASE WHEN c.oid = ANY($2::oid[]) \
                         THEN has_column_privilege(c.oid, a.attnum, 'SELECT') END AS can_select, \
                    CASE WHEN c.oid = ANY($2::oid[]) \
                         THEN has_column_privilege(c.oid, a.attnum, 'INSERT') END AS can_insert, \
                    CASE WHEN c.oid = ANY($2::oid[]) \
                         THEN has_column_privilege(c.oid, a.attnum, 'UPDATE') END AS can_update \
                FROM pg_catalog.pg_class c \
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
                LEFT JOIN pg_catalog.pg_attrdef ad \
                       ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                WHERE n.nspname = $1 \
                  AND c.relkind IN ('r', 'p', 'f', 'v', 'm') \
                  AND a.attnum > 0 \
                  AND NOT a.attisdropped \
                ORDER BY c.oid, a.attnum";

            let col_rows = self
                .client
                .query(SQL_COLUMNS, &[&schema, &needs_column_privilege_check])
                .await
                .map_err(|e| map_pg_error(&e))?;
            for row in col_rows {
                let rel_oid: u32 = row.get(0);
                let Some(&idx) = oid_to_idx.get(&rel_oid) else {
                    continue;
                };
                let attnum: i16 = row.get(1);
                // `has_column_privilege` is true whenever the table-level privilege is held, so a
                // NULL here (check skipped) means "same as the table".
                let table_privs = tables[idx].privileges;
                tables[idx].columns.push(ColumnInfo {
                    name: row.get(2),
                    data_type: row.get(3),
                    nullable: row.get(4),
                    default_expr: row.get(5),
                    is_primary_key: pk_cols.contains(&(rel_oid, attnum)),
                    ordinal: u32::try_from(attnum).unwrap_or(0),
                    privileges: Some(ColumnPrivileges {
                        can_select: row
                            .get::<_, Option<bool>>(6)
                            .unwrap_or(table_privs.can_select),
                        can_insert: row
                            .get::<_, Option<bool>>(7)
                            .unwrap_or(table_privs.can_insert),
                        can_update: row
                            .get::<_, Option<bool>>(8)
                            .unwrap_or(table_privs.can_update),
                    }),
                });
            }

            // Batched foreign-key lookup across the entire schema (supports cross-schema targets).
            const SQL_FKS: &str = "\
                SELECT \
                    con.conrelid, \
                    con.conname::text, \
                    src_ns.nspname::text, \
                    src_cls.relname::text, \
                    ARRAY( \
                        SELECT sa.attname::text \
                        FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) \
                        JOIN pg_catalog.pg_attribute sa \
                          ON sa.attrelid = con.conrelid AND sa.attnum = k.attnum \
                        ORDER BY k.ord \
                    ) AS source_columns, \
                    tgt_ns.nspname::text, \
                    tgt_cls.relname::text, \
                    ARRAY( \
                        SELECT ta.attname::text \
                        FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord) \
                        JOIN pg_catalog.pg_attribute ta \
                          ON ta.attrelid = con.confrelid AND ta.attnum = k.attnum \
                        ORDER BY k.ord \
                    ) AS target_columns \
                FROM pg_catalog.pg_constraint con \
                JOIN pg_catalog.pg_class src_cls ON src_cls.oid = con.conrelid \
                JOIN pg_catalog.pg_namespace src_ns ON src_ns.oid = src_cls.relnamespace \
                JOIN pg_catalog.pg_class tgt_cls ON tgt_cls.oid = con.confrelid \
                JOIN pg_catalog.pg_namespace tgt_ns ON tgt_ns.oid = tgt_cls.relnamespace \
                WHERE src_ns.nspname = $1 \
                  AND con.contype = 'f' \
                ORDER BY con.conrelid, con.conname";

            let fk_rows = self
                .client
                .query(SQL_FKS, &[&schema])
                .await
                .map_err(|e| map_pg_error(&e))?;
            for row in fk_rows {
                let rel_oid: u32 = row.get(0);
                let Some(&idx) = oid_to_idx.get(&rel_oid) else {
                    continue;
                };
                tables[idx].foreign_keys.push(ForeignKeyInfo {
                    name: row.get(1),
                    source_schema: row.get(2),
                    source_table: row.get(3),
                    source_columns: row.get(4),
                    target_schema: row.get(5),
                    target_table: row.get(6),
                    target_columns: row.get(7),
                });
            }

            Ok(tables)
        })
    }

    fn load_ddl<'a>(
        &'a mut self,
        schema: &'a str,
        object_name: &'a str,
        kind: ObjectKind,
    ) -> BoxFuture<'a, Result<String, DbError>> {
        Box::pin(async move {
            match kind {
                ObjectKind::Table => self.load_table_ddl(schema, object_name).await,
                ObjectKind::View => self.load_view_ddl(schema, object_name, false).await,
                ObjectKind::MaterializedView => self.load_view_ddl(schema, object_name, true).await,
                ObjectKind::Function => self.load_routine_ddl(schema, object_name, false).await,
                ObjectKind::Procedure => self.load_routine_ddl(schema, object_name, true).await,
            }
        })
    }
}
