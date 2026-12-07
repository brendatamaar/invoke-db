//! Dedicated MySQL metadata session (`information_schema` batched queries,
//! grant aggregation, and `SHOW CREATE` DDL).
//!
//! All catalog queries are batched per database/schema (zero N+1 queries).

use std::collections::{BTreeMap, HashMap, HashSet};

use db_core::driver::{
    BoxFuture, ConnectionConfig, Credentials, DbError, MetadataSession, TextQueryOptions, TextResult,
};
use db_core::schema::{
    ColumnInfo, ColumnPrivileges, DatabaseInfo, ForeignKeyInfo, ObjectKind, SchemaInfo, TableInfo,
    TablePrivileges,
};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Row, Value};

use crate::ddl::{extract_show_create_ddl, show_create_sql};
use crate::decoder::{format_mysql_value_text, map_mysql_error};
use crate::session::connect_mysql_conn;

/// Row from `information_schema.USER_PRIVILEGES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPrivilegeRow {
    pub grantee: String,
    pub privilege_type: String,
}

/// Row from `information_schema.SCHEMA_PRIVILEGES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaPrivilegeRow {
    pub grantee: String,
    pub table_schema: String,
    pub privilege_type: String,
}

/// Row from `information_schema.TABLE_PRIVILEGES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TablePrivilegeRow {
    pub grantee: String,
    pub table_schema: String,
    pub table_name: String,
    pub privilege_type: String,
}

/// Row from `information_schema.COLUMN_PRIVILEGES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnPrivilegeRow {
    pub grantee: String,
    pub table_schema: String,
    pub table_name: String,
    pub column_name: String,
    pub privilege_type: String,
}

/// Aggregated effective MySQL privileges for a single schema.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AggregatedPrivileges {
    pub global: TablePrivileges,
    pub schema: TablePrivileges,
    /// Normalized (lowercase) table name -> table-level grants (excluding global/schema).
    pub table_grants: HashMap<String, TablePrivileges>,
    /// Normalized (lowercase) `(table_name, column_name)` -> column-level grants.
    pub column_grants: HashMap<(String, String), ColumnPrivileges>,
}

impl AggregatedPrivileges {
    /// Compute effective [`TablePrivileges`] for `table` by OR-ing global, schema, and table grants.
    pub fn table_privileges(&self, table: &str) -> TablePrivileges {
        let mut eff = or_table_privs(self.global, self.schema);
        if let Some(&tbl) = self.table_grants.get(&table.to_ascii_lowercase()) {
            eff = or_table_privs(eff, tbl);
        }
        eff
    }

    /// Compute effective [`ColumnPrivileges`] for `(table, column)` by OR-ing effective
    /// table privileges with any column-specific grants.
    pub fn column_privileges(&self, table: &str, column: &str) -> ColumnPrivileges {
        let tbl = self.table_privileges(table);
        let mut eff = ColumnPrivileges {
            can_select: tbl.can_select,
            can_insert: tbl.can_insert,
            can_update: tbl.can_update,
        };
        let key = (table.to_ascii_lowercase(), column.to_ascii_lowercase());
        if let Some(&col) = self.column_grants.get(&key) {
            eff.can_select |= col.can_select;
            eff.can_insert |= col.can_insert;
            eff.can_update |= col.can_update;
        }
        eff
    }
}

/// Parse a MySQL grantee string (e.g. `'app'@'%'`, `` `role`@`localhost` ``, or `root@localhost`)
/// into a canonical `(user, host_lowercase)` pair.
pub fn parse_mysql_grantee(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    match trimmed.rsplit_once('@') {
        Some((user, host)) => (
            unquote_grantee_part(user),
            unquote_grantee_part(host).to_ascii_lowercase(),
        ),
        None => (unquote_grantee_part(trimmed), String::new()),
    }
}

fn unquote_grantee_part(part: &str) -> String {
    let s = part.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else if s.len() >= 2 && s.starts_with('`') && s.ends_with('`') {
        s[1..s.len() - 1].replace("``", "`")
    } else {
        s.to_string()
    }
}

/// Parse MySQL 8 `CURRENT_ROLE()` output (e.g. `"NONE"` or `` "`r1`@`%`,`r2`@`localhost`" ``)
/// into individual grantee strings.
pub fn parse_current_roles(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NONE") {
        return Vec::new();
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("NONE"))
        .map(ToString::to_string)
        .collect()
}

/// Unescape MySQL `SCHEMA_PRIVILEGES.TABLE_SCHEMA` escaped wildcards (`\_` -> `_`, `\%` -> `%`).
fn unescape_mysql_schema_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn or_table_privs(a: TablePrivileges, b: TablePrivileges) -> TablePrivileges {
    TablePrivileges {
        can_select: a.can_select || b.can_select,
        can_insert: a.can_insert || b.can_insert,
        can_update: a.can_update || b.can_update,
        can_delete: a.can_delete || b.can_delete,
    }
}

fn apply_table_privilege(privs: &mut TablePrivileges, privilege_type: &str) {
    match privilege_type.trim().to_ascii_uppercase().as_str() {
        "SELECT" => privs.can_select = true,
        "INSERT" => privs.can_insert = true,
        "UPDATE" => privs.can_update = true,
        "DELETE" => privs.can_delete = true,
        "ALL" | "ALL PRIVILEGES" => {
            privs.can_select = true;
            privs.can_insert = true;
            privs.can_update = true;
            privs.can_delete = true;
        }
        _ => {}
    }
}

fn apply_column_privilege(privs: &mut ColumnPrivileges, privilege_type: &str) {
    match privilege_type.trim().to_ascii_uppercase().as_str() {
        "SELECT" => privs.can_select = true,
        "INSERT" => privs.can_insert = true,
        "UPDATE" => privs.can_update = true,
        "ALL" | "ALL PRIVILEGES" => {
            privs.can_select = true;
            privs.can_insert = true;
            privs.can_update = true;
        }
        _ => {}
    }
}

/// Pure, unit-testable helper that aggregates MySQL grants across
/// `USER_PRIVILEGES`, `SCHEMA_PRIVILEGES`, `TABLE_PRIVILEGES`, and `COLUMN_PRIVILEGES`
/// for the given `active_grantees` (from `CURRENT_USER()` + active roles) and `target_schema`.
///
/// When `active_grantees` is empty, all supplied rows are accepted (for callers that already
/// filtered by grantee in SQL).
pub fn aggregate_mysql_privileges(
    active_grantees: &[String],
    target_schema: &str,
    user_privs: &[UserPrivilegeRow],
    schema_privs: &[SchemaPrivilegeRow],
    table_privs: &[TablePrivilegeRow],
    column_privs: &[ColumnPrivilegeRow],
) -> AggregatedPrivileges {
    let grantee_set: HashSet<(String, String)> = active_grantees
        .iter()
        .map(|g| parse_mysql_grantee(g))
        .collect();
    let matches_grantee = |grantee: &str| -> bool {
        grantee_set.is_empty() || grantee_set.contains(&parse_mysql_grantee(grantee))
    };

    let mut agg = AggregatedPrivileges::default();

    for row in user_privs {
        if matches_grantee(&row.grantee) {
            apply_table_privilege(&mut agg.global, &row.privilege_type);
        }
    }

    for row in schema_privs {
        if !matches_grantee(&row.grantee) {
            continue;
        }
        let unescaped = unescape_mysql_schema_pattern(&row.table_schema);
        if row.table_schema.eq_ignore_ascii_case(target_schema)
            || unescaped.eq_ignore_ascii_case(target_schema)
        {
            apply_table_privilege(&mut agg.schema, &row.privilege_type);
        }
    }

    for row in table_privs {
        if !matches_grantee(&row.grantee) || !row.table_schema.eq_ignore_ascii_case(target_schema) {
            continue;
        }
        let entry = agg
            .table_grants
            .entry(row.table_name.to_ascii_lowercase())
            .or_default();
        apply_table_privilege(entry, &row.privilege_type);
    }

    for row in column_privs {
        if !matches_grantee(&row.grantee) || !row.table_schema.eq_ignore_ascii_case(target_schema) {
            continue;
        }
        let key = (
            row.table_name.to_ascii_lowercase(),
            row.column_name.to_ascii_lowercase(),
        );
        let entry = agg.column_grants.entry(key).or_default();
        apply_column_privilege(entry, &row.privilege_type);
    }

    agg
}

/// Resilient cell extraction helpers for `information_schema` rows across MySQL 5.7/8.x/MariaDB.
fn row_opt_string(row: &Row, idx: usize) -> Option<String> {
    match row.as_ref(idx) {
        None | Some(Value::NULL) => None,
        Some(Value::Bytes(raw)) => Some(String::from_utf8_lossy(raw).into_owned()),
        Some(other) => {
            let mut out = String::new();
            format_mysql_value_text(
                mysql_async::consts::ColumnType::MYSQL_TYPE_VAR_STRING,
                other,
                &mut out,
            );
            Some(out)
        }
    }
}

fn row_string(row: &Row, idx: usize) -> String {
    row_opt_string(row, idx).unwrap_or_default()
}

fn row_opt_i64(row: &Row, idx: usize) -> Option<i64> {
    match row.as_ref(idx) {
        None | Some(Value::NULL) => None,
        Some(Value::Int(v)) => Some(*v),
        Some(Value::UInt(v)) => i64::try_from(*v).ok(),
        Some(Value::Bytes(raw)) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok()),
        Some(Value::Float(v)) => Some(*v as i64),
        Some(Value::Double(v)) => Some(*v as i64),
        _ => None,
    }
}

fn row_u32(row: &Row, idx: usize) -> u32 {
    match row.as_ref(idx) {
        Some(Value::Int(v)) => u32::try_from(*v).unwrap_or(0),
        Some(Value::UInt(v)) => u32::try_from(*v).unwrap_or(0),
        Some(Value::Bytes(raw)) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

/// Dedicated MySQL metadata connection implementing [`db_core::MetadataSession`].
pub struct MysqlMetadataSession {
    conn: Conn,
    configured_database: String,
}

impl MysqlMetadataSession {
    /// Open a dedicated metadata connection to MySQL.
    pub async fn connect(config: &ConnectionConfig, creds: &Credentials) -> Result<Self, DbError> {
        let (conn, _opts) = connect_mysql_conn(config, creds).await?;
        Ok(Self {
            conn,
            configured_database: config.database.clone(),
        })
    }

    async fn load_active_grantees(&mut self) -> Vec<String> {
        let mut grantees = Vec::new();
        if let Ok(Some(row)) = self.conn.query_first::<Row, _>("SELECT CURRENT_USER()").await {
            let cur = row_string(&row, 0);
            if !cur.is_empty() {
                grantees.push(cur);
            }
        }
        // Best-effort MySQL 8 active role discovery (ignored on MySQL 5.7 or servers without roles).
        if let Ok(Some(row)) = self.conn.query_first::<Row, _>("SELECT CURRENT_ROLE()").await {
            let roles_raw = row_string(&row, 0);
            grantees.extend(parse_current_roles(&roles_raw));
        }
        grantees
    }

    async fn load_privileges_for_schema(
        &mut self,
        schema: &str,
    ) -> Result<AggregatedPrivileges, DbError> {
        let active_grantees = self.load_active_grantees().await;

        const SQL_USER_PRIVS: &str = "\
            SELECT GRANTEE, PRIVILEGE_TYPE \
            FROM information_schema.USER_PRIVILEGES";
        const SQL_SCHEMA_PRIVS: &str = "\
            SELECT GRANTEE, TABLE_SCHEMA, PRIVILEGE_TYPE \
            FROM information_schema.SCHEMA_PRIVILEGES";
        const SQL_TABLE_PRIVS: &str = "\
            SELECT GRANTEE, TABLE_SCHEMA, TABLE_NAME, PRIVILEGE_TYPE \
            FROM information_schema.TABLE_PRIVILEGES \
            WHERE TABLE_SCHEMA = ?";
        const SQL_COLUMN_PRIVS: &str = "\
            SELECT GRANTEE, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, PRIVILEGE_TYPE \
            FROM information_schema.COLUMN_PRIVILEGES \
            WHERE TABLE_SCHEMA = ?";

        let user_rows: Vec<Row> = self
            .conn
            .query(SQL_USER_PRIVS)
            .await
            .map_err(|e| map_mysql_error(&e))?;
        let user_privs: Vec<UserPrivilegeRow> = user_rows
            .iter()
            .map(|r| UserPrivilegeRow {
                grantee: row_string(r, 0),
                privilege_type: row_string(r, 1),
            })
            .collect();

        let schema_rows: Vec<Row> = self
            .conn
            .query(SQL_SCHEMA_PRIVS)
            .await
            .map_err(|e| map_mysql_error(&e))?;
        let schema_privs: Vec<SchemaPrivilegeRow> = schema_rows
            .iter()
            .map(|r| SchemaPrivilegeRow {
                grantee: row_string(r, 0),
                table_schema: row_string(r, 1),
                privilege_type: row_string(r, 2),
            })
            .collect();

        let table_rows: Vec<Row> = self
            .conn
            .exec(SQL_TABLE_PRIVS, (schema,))
            .await
            .map_err(|e| map_mysql_error(&e))?;
        let table_privs: Vec<TablePrivilegeRow> = table_rows
            .iter()
            .map(|r| TablePrivilegeRow {
                grantee: row_string(r, 0),
                table_schema: row_string(r, 1),
                table_name: row_string(r, 2),
                privilege_type: row_string(r, 3),
            })
            .collect();

        let col_rows: Vec<Row> = self
            .conn
            .exec(SQL_COLUMN_PRIVS, (schema,))
            .await
            .map_err(|e| map_mysql_error(&e))?;
        let column_privs: Vec<ColumnPrivilegeRow> = col_rows
            .iter()
            .map(|r| ColumnPrivilegeRow {
                grantee: row_string(r, 0),
                table_schema: row_string(r, 1),
                table_name: row_string(r, 2),
                column_name: row_string(r, 3),
                privilege_type: row_string(r, 4),
            })
            .collect();

        Ok(aggregate_mysql_privileges(
            &active_grantees,
            schema,
            &user_privs,
            &schema_privs,
            &table_privs,
            &column_privs,
        ))
    }
}

/// Run `sql` and collect its LAST non-empty result set as text.
async fn query_text_mysql(
    conn: &mut Conn,
    sql: &str,
    max_rows: usize,
) -> Result<TextResult, DbError> {
    let mut result = conn.query_iter(sql).await.map_err(|e| map_mysql_error(&e))?;
    let mut out = TextResult::default();
    loop {
        let columns = result.columns();
        let rows: Vec<Row> = result.collect().await.map_err(|e| map_mysql_error(&e))?;
        if let Some(cols) = columns
            && !cols.is_empty()
        {
            let mut text_rows = Vec::with_capacity(rows.len().min(max_rows));
            for row in rows.into_iter().take(max_rows) {
                let mut cells = Vec::with_capacity(cols.len());
                for (i, col) in cols.iter().enumerate() {
                    let cell = match row.as_ref(i) {
                        None | Some(Value::NULL) => None,
                        Some(Value::Bytes(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
                        Some(other) => {
                            let mut s = String::new();
                            format_mysql_value_text(col.column_type(), other, &mut s);
                            Some(s)
                        }
                    };
                    cells.push(cell);
                }
                text_rows.push(cells);
            }
            out = TextResult {
                columns: cols.iter().map(|c| c.name_str().into_owned()).collect(),
                rows: text_rows,
            };
        }
        if result.is_empty() {
            break;
        }
    }
    Ok(out)
}

impl MetadataSession for MysqlMetadataSession {
    fn query_text<'a>(
        &'a mut self,
        sql: &'a str,
        opts: TextQueryOptions,
    ) -> BoxFuture<'a, Result<TextResult, DbError>> {
        Box::pin(async move {
            if opts.rollback_after {
                self.conn
                    .query_drop("START TRANSACTION")
                    .await
                    .map_err(|e| map_mysql_error(&e))?;
            }
            let result = query_text_mysql(&mut self.conn, sql, opts.max_rows).await;
            if opts.rollback_after {
                let rollback = self.conn.query_drop("ROLLBACK").await;
                if result.is_ok() {
                    rollback.map_err(|e| map_mysql_error(&e))?;
                }
            }
            result
        })
    }

    fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
        Box::pin(async move {
            let configured_db = self.configured_database.trim();
            if !configured_db.is_empty() {
                let name = configured_db.to_string();
                return Ok(vec![DatabaseInfo {
                    schemas: vec![name.clone()],
                    name,
                }]);
            }
            const SQL: &str = "\
                SELECT SCHEMA_NAME \
                FROM information_schema.SCHEMATA \
                ORDER BY SCHEMA_NAME";
            let rows: Vec<Row> = self.conn.query(SQL).await.map_err(|e| map_mysql_error(&e))?;
            Ok(rows
                .iter()
                .map(|r| {
                    let name = row_string(r, 0);
                    DatabaseInfo {
                        schemas: vec![name.clone()],
                        name,
                    }
                })
                .collect())
        })
    }

    fn load_schemas<'a>(
        &'a mut self,
        database: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
        Box::pin(async move {
            let (schema_rows, table_rows, routine_rows): (Vec<Row>, Vec<Row>, Vec<Row>) =
                if database.is_empty() {
                    const SQL_SCHEMAS: &str = "\
                        SELECT SCHEMA_NAME \
                        FROM information_schema.SCHEMATA \
                        ORDER BY SCHEMA_NAME";
                    const SQL_TABLES: &str = "\
                        SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE \
                        FROM information_schema.TABLES \
                        ORDER BY TABLE_SCHEMA, TABLE_NAME";
                    const SQL_ROUTINES: &str = "\
                        SELECT DISTINCT ROUTINE_SCHEMA, ROUTINE_NAME \
                        FROM information_schema.ROUTINES \
                        ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME";

                    let s = self
                        .conn
                        .query(SQL_SCHEMAS)
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    let t = self
                        .conn
                        .query(SQL_TABLES)
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    let r = self
                        .conn
                        .query(SQL_ROUTINES)
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    (s, t, r)
                } else {
                    const SQL_SCHEMAS: &str = "\
                        SELECT SCHEMA_NAME \
                        FROM information_schema.SCHEMATA \
                        WHERE SCHEMA_NAME = ? \
                        ORDER BY SCHEMA_NAME";
                    const SQL_TABLES: &str = "\
                        SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE \
                        FROM information_schema.TABLES \
                        WHERE TABLE_SCHEMA = ? \
                        ORDER BY TABLE_NAME";
                    const SQL_ROUTINES: &str = "\
                        SELECT DISTINCT ROUTINE_SCHEMA, ROUTINE_NAME \
                        FROM information_schema.ROUTINES \
                        WHERE ROUTINE_SCHEMA = ? \
                        ORDER BY ROUTINE_NAME";

                    let s = self
                        .conn
                        .exec(SQL_SCHEMAS, (database,))
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    let t = self
                        .conn
                        .exec(SQL_TABLES, (database,))
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    let r = self
                        .conn
                        .exec(SQL_ROUTINES, (database,))
                        .await
                        .map_err(|e| map_mysql_error(&e))?;
                    (s, t, r)
                };

            let mut schemas: BTreeMap<String, SchemaInfo> = BTreeMap::new();
            for row in &schema_rows {
                let name = row_string(row, 0);
                schemas.insert(
                    name.to_ascii_lowercase(),
                    SchemaInfo {
                        name,
                        tables: Vec::new(),
                        views: Vec::new(),
                        functions: Vec::new(),
                    },
                );
            }

            for row in &table_rows {
                let sch = row_string(row, 0);
                let tbl = row_string(row, 1);
                let table_type = row_string(row, 2);
                if let Some(info) = schemas.get_mut(&sch.to_ascii_lowercase()) {
                    if table_type.eq_ignore_ascii_case("BASE TABLE") {
                        info.tables.push(tbl);
                    } else if table_type.eq_ignore_ascii_case("VIEW")
                        || table_type.eq_ignore_ascii_case("SYSTEM VIEW")
                    {
                        info.views.push(tbl);
                    }
                }
            }

            for row in &routine_rows {
                let sch = row_string(row, 0);
                let routine = row_string(row, 1);
                if let Some(info) = schemas.get_mut(&sch.to_ascii_lowercase()) {
                    info.functions.push(routine);
                }
            }

            Ok(schemas.into_values().collect())
        })
    }

    fn load_tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
        Box::pin(async move {
            const SQL_TABLES: &str = "\
                SELECT TABLE_NAME, TABLE_TYPE, TABLE_ROWS \
                FROM information_schema.TABLES \
                WHERE TABLE_SCHEMA = ? \
                ORDER BY TABLE_NAME";

            let table_rows: Vec<Row> = self
                .conn
                .exec(SQL_TABLES, (schema,))
                .await
                .map_err(|e| map_mysql_error(&e))?;

            if table_rows.is_empty() {
                return Ok(Vec::new());
            }

            let privileges = self.load_privileges_for_schema(schema).await?;

            let mut tables: Vec<TableInfo> = Vec::with_capacity(table_rows.len());
            let mut name_to_idx: HashMap<String, usize> = HashMap::with_capacity(table_rows.len());

            for row in &table_rows {
                let name = row_string(row, 0);
                let table_type = row_string(row, 1);
                let estimated_rows = row_opt_i64(row, 2);
                let kind = if table_type.eq_ignore_ascii_case("VIEW")
                    || table_type.eq_ignore_ascii_case("SYSTEM VIEW")
                {
                    ObjectKind::View
                } else {
                    ObjectKind::Table
                };
                let table_privs = privileges.table_privileges(&name);
                name_to_idx.insert(name.to_ascii_lowercase(), tables.len());
                tables.push(TableInfo {
                    schema: schema.to_string(),
                    name,
                    kind,
                    columns: Vec::new(),
                    foreign_keys: Vec::new(),
                    privileges: table_privs,
                    estimated_rows,
                });
            }

            // Batched column lookup for the entire schema (zero N+1).
            const SQL_COLUMNS: &str = "\
                SELECT \
                    TABLE_NAME, \
                    COLUMN_NAME, \
                    COLUMN_TYPE, \
                    IS_NULLABLE, \
                    COLUMN_DEFAULT, \
                    COLUMN_KEY, \
                    ORDINAL_POSITION \
                FROM information_schema.COLUMNS \
                WHERE TABLE_SCHEMA = ? \
                ORDER BY TABLE_NAME, ORDINAL_POSITION";

            let col_rows: Vec<Row> = self
                .conn
                .exec(SQL_COLUMNS, (schema,))
                .await
                .map_err(|e| map_mysql_error(&e))?;

            for row in &col_rows {
                let table_name = row_string(row, 0);
                let Some(&idx) = name_to_idx.get(&table_name.to_ascii_lowercase()) else {
                    continue;
                };
                let col_name = row_string(row, 1);
                let data_type = row_string(row, 2);
                let nullable = row_string(row, 3).eq_ignore_ascii_case("YES");
                let default_expr = row_opt_string(row, 4);
                let is_primary_key = row_string(row, 5).eq_ignore_ascii_case("PRI");
                let ordinal = row_u32(row, 6);
                let col_privs = privileges.column_privileges(&table_name, &col_name);

                tables[idx].columns.push(ColumnInfo {
                    name: col_name,
                    data_type,
                    nullable,
                    default_expr,
                    is_primary_key,
                    ordinal,
                    privileges: Some(col_privs),
                });
            }

            // Batched foreign-key lookup for the entire schema (groups multi-column FKs cleanly).
            const SQL_FKS: &str = "\
                SELECT \
                    CONSTRAINT_NAME, \
                    TABLE_SCHEMA, \
                    TABLE_NAME, \
                    COLUMN_NAME, \
                    REFERENCED_TABLE_SCHEMA, \
                    REFERENCED_TABLE_NAME, \
                    REFERENCED_COLUMN_NAME \
                FROM information_schema.KEY_COLUMN_USAGE \
                WHERE TABLE_SCHEMA = ? \
                  AND REFERENCED_TABLE_NAME IS NOT NULL \
                ORDER BY TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION";

            let fk_rows: Vec<Row> = self
                .conn
                .exec(SQL_FKS, (schema,))
                .await
                .map_err(|e| map_mysql_error(&e))?;

            let mut fk_map: BTreeMap<(String, String), ForeignKeyInfo> = BTreeMap::new();
            for row in &fk_rows {
                let constraint_name = row_string(row, 0);
                let source_schema = row_string(row, 1);
                let source_table = row_string(row, 2);
                let source_column = row_string(row, 3);
                let target_schema = row_string(row, 4);
                let target_table = row_string(row, 5);
                let target_column = row_string(row, 6);

                let key = (
                    source_table.to_ascii_lowercase(),
                    constraint_name.to_ascii_lowercase(),
                );
                let entry = fk_map.entry(key).or_insert_with(|| ForeignKeyInfo {
                    name: constraint_name,
                    source_schema,
                    source_table,
                    source_columns: Vec::new(),
                    target_schema,
                    target_table,
                    target_columns: Vec::new(),
                });
                entry.source_columns.push(source_column);
                entry.target_columns.push(target_column);
            }

            for ((tbl_key, _), fk) in fk_map {
                if let Some(&idx) = name_to_idx.get(&tbl_key) {
                    tables[idx].foreign_keys.push(fk);
                }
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
            let sql = show_create_sql(schema, object_name, kind)?;
            let row = self
                .conn
                .query_first::<Row, _>(&sql)
                .await
                .map_err(|e| map_mysql_error(&e))?
                .ok_or_else(|| DbError::QueryError {
                    code: None,
                    message: format!("object {schema}.{object_name} not found"),
                })?;
            extract_show_create_ddl(&row, kind)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_grantees_and_roles_consistently() {
        assert_eq!(
            parse_mysql_grantee("'app_user'@'LOCALHOST'"),
            ("app_user".into(), "localhost".into())
        );
        assert_eq!(
            parse_mysql_grantee("app_user@localhost"),
            ("app_user".into(), "localhost".into())
        );
        assert_eq!(
            parse_mysql_grantee("`analyst`@`%`"),
            ("analyst".into(), "%".into())
        );
        assert_eq!(
            parse_current_roles("NONE"),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_current_roles("`r_read`@`%`,`r_write`@`localhost`"),
            vec!["`r_read`@`%`".to_string(), "`r_write`@`localhost`".to_string()]
        );
    }

    #[test]
    fn aggregates_user_schema_table_and_column_privileges_with_grantee_filtering() {
        let active = vec!["app_user@%".to_string(), "`writer_role`@`%`".to_string()];

        let user_privs = vec![
            // Belongs to another user (must be ignored!).
            UserPrivilegeRow {
                grantee: "'root'@'localhost'".into(),
                privilege_type: "DELETE".into(),
            },
            // Active user has global SELECT.
            UserPrivilegeRow {
                grantee: "'app_user'@'%'".into(),
                privilege_type: "SELECT".into(),
            },
        ];

        let schema_privs = vec![
            // Escaped underscore in schema name matches target_schema `my_app`.
            SchemaPrivilegeRow {
                grantee: "'writer_role'@'%'".into(),
                table_schema: "my\\_app".into(),
                privilege_type: "INSERT".into(),
            },
            // Different schema must be ignored.
            SchemaPrivilegeRow {
                grantee: "'app_user'@'%'".into(),
                table_schema: "other_db".into(),
                privilege_type: "DELETE".into(),
            },
        ];

        let table_privs = vec![
            TablePrivilegeRow {
                grantee: "'app_user'@'%'".into(),
                table_schema: "my_app".into(),
                table_name: "orders".into(),
                privilege_type: "UPDATE".into(),
            },
            TablePrivilegeRow {
                grantee: "'app_user'@'%'".into(),
                table_schema: "my_app".into(),
                table_name: "audit_log".into(),
                privilege_type: "DELETE".into(),
            },
        ];

        let column_privs = vec![ColumnPrivilegeRow {
            grantee: "'app_user'@'%'".into(),
            table_schema: "my_app".into(),
            table_name: "users".into(),
            column_name: "email".into(),
            privilege_type: "UPDATE".into(),
        }];

        let agg = aggregate_mysql_privileges(
            &active,
            "my_app",
            &user_privs,
            &schema_privs,
            &table_privs,
            &column_privs,
        );

        // `orders`: global SELECT + schema INSERT (via role) + table UPDATE, no DELETE.
        assert_eq!(
            agg.table_privileges("orders"),
            TablePrivileges {
                can_select: true,
                can_insert: true,
                can_update: true,
                can_delete: false,
            }
        );

        // `users`: global SELECT + schema INSERT; table UPDATE is false,
        // but column `email` has explicit UPDATE while column `id` does not!
        assert_eq!(
            agg.table_privileges("users"),
            TablePrivileges {
                can_select: true,
                can_insert: true,
                can_update: false,
                can_delete: false,
            }
        );
        assert_eq!(
            agg.column_privileges("users", "id"),
            ColumnPrivileges {
                can_select: true,
                can_insert: true,
                can_update: false,
            }
        );
        assert_eq!(
            agg.column_privileges("users", "email"),
            ColumnPrivileges {
                can_select: true,
                can_insert: true,
                can_update: true,
            }
        );

        // `audit_log`: global SELECT + schema INSERT + table DELETE.
        assert_eq!(
            agg.table_privileges("audit_log"),
            TablePrivileges {
                can_select: true,
                can_insert: true,
                can_update: false,
                can_delete: true,
            }
        );
    }

    #[test]
    fn all_privileges_grants_full_dml() {
        let agg = aggregate_mysql_privileges(
            &["admin@localhost".into()],
            "prod",
            &[UserPrivilegeRow {
                grantee: "'admin'@'localhost'".into(),
                privilege_type: "ALL PRIVILEGES".into(),
            }],
            &[],
            &[],
            &[],
        );

        assert_eq!(agg.table_privileges("any_table"), TablePrivileges::all());
        assert_eq!(
            agg.column_privileges("any_table", "any_col"),
            ColumnPrivileges {
                can_select: true,
                can_insert: true,
                can_update: true,
            }
        );
    }
}
