//! Foreign-Key navigation: map `SchemaCache` outgoing FKs onto grid columns
//! and generate safely quoted navigation queries to jump to referenced rows.

use std::collections::HashSet;

use db_core::driver::DbEngine;
use db_core::schema::SchemaCache;
use db_core::storage::ColumnMeta;
use db_sql::dialect::quote_ident;
use ui_kit::FkColumnHint;

use crate::grid_panel::edit_bridge::{format_qualified_table, quote_sql_string};
use crate::param_ui::dialect_for_engine;

/// Default row cap for foreign-key navigation queries.
pub const FK_NAVIGATION_LIMIT: usize = 100;

/// Generated SQL query for jumping from a foreign-key cell to its referenced target row(s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FkNavigationQuery {
    pub title: String,
    pub sql: String,
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
}

/// Map outgoing foreign keys of `(source_schema, source_table)` from [`SchemaCache`]
/// onto column indices of a result grid's `columns`.
pub fn extract_fk_column_hints(
    schema_cache: &SchemaCache,
    source_schema: &str,
    source_table: &str,
    columns: &[ColumnMeta],
) -> Vec<FkColumnHint> {
    let fks = schema_cache.outgoing_fks(source_schema, source_table);
    let mut seen_cols = HashSet::new();
    let mut hints = Vec::new();

    for fk in fks {
        for (src_col, tgt_col) in fk.source_columns.iter().zip(fk.target_columns.iter()) {
            if let Some(col_index) = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(src_col))
                && seen_cols.insert(col_index)
            {
                hints.push(FkColumnHint {
                    col_index,
                    constraint_name: fk.name.clone(),
                    target_schema: fk.target_schema.clone(),
                    target_table: fk.target_table.clone(),
                    target_column: tgt_col.clone(),
                });
            }
        }
    }

    hints.sort_by_key(|h| h.col_index);
    hints
}

/// Build a `SELECT * FROM schema.table WHERE col = '...' LIMIT 100;` query, quoted
/// for `engine`, for navigating to the referenced foreign-key target row.
pub fn build_fk_navigation_query(
    engine: DbEngine,
    target_schema: &str,
    target_table: &str,
    target_column: &str,
    raw_value: &str,
) -> Result<FkNavigationQuery, String> {
    let table_ident = format_qualified_table(engine, target_schema, target_table)?;
    let col_ident = quote_ident(dialect_for_engine(engine), target_column)
        .map_err(|e| format!("Invalid target column '{target_column}': {e}"))?;
    let val_literal = quote_sql_string(engine, raw_value);

    let sql =
        format!("SELECT * FROM {table_ident} WHERE {col_ident} = {val_literal} LIMIT {FK_NAVIGATION_LIMIT};");

    let display_val = truncate_preview(raw_value, 32);
    let title = if target_schema.trim().is_empty() {
        format!("{target_table} ({target_column} = {display_val})")
    } else {
        format!("{target_schema}.{target_table} ({target_column} = {display_val})")
    };

    Ok(FkNavigationQuery {
        title,
        sql,
        target_schema: target_schema.to_string(),
        target_table: target_table.to_string(),
        target_column: target_column.to_string(),
    })
}

fn truncate_preview(value: &str, max_chars: usize) -> String {
    let mut iter = value.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use db_core::schema::{ForeignKeyInfo, ObjectKind, TableInfo, TablePrivileges};

    use super::*;

    fn meta(name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            type_name: "bigint".into(),
            type_oid: 20,
        }
    }

    #[test]
    fn extracts_fk_column_hints_from_schema_cache() {
        let mut cache = SchemaCache::new();
        cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "orders".into(),
            kind: ObjectKind::Table,
            columns: Vec::new(),
            foreign_keys: vec![
                ForeignKeyInfo {
                    name: "orders_customer_id_fkey".into(),
                    source_schema: "public".into(),
                    source_table: "orders".into(),
                    source_columns: vec!["customer_id".into()],
                    target_schema: "crm".into(),
                    target_table: "customers".into(),
                    target_columns: vec!["id".into()],
                },
                ForeignKeyInfo {
                    name: "orders_org_id_fkey".into(),
                    source_schema: "public".into(),
                    source_table: "orders".into(),
                    source_columns: vec!["org_id".into()],
                    target_schema: "public".into(),
                    target_table: "orgs".into(),
                    target_columns: vec!["org_pk".into()],
                },
            ],
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        });

        let cols = vec![meta("id"), meta("ORG_ID"), meta("total"), meta("customer_id")];
        let hints = extract_fk_column_hints(&cache, "public", "orders", &cols);

        assert_eq!(hints.len(), 2);
        // Sorted by col_index.
        assert_eq!(hints[0].col_index, 1);
        assert_eq!(hints[0].constraint_name, "orders_org_id_fkey");
        assert_eq!(hints[0].target_table, "orgs");
        assert_eq!(hints[0].target_column, "org_pk");

        assert_eq!(hints[1].col_index, 3);
        assert_eq!(hints[1].constraint_name, "orders_customer_id_fkey");
        assert_eq!(hints[1].target_schema, "crm");
        assert_eq!(hints[1].target_table, "customers");
        assert_eq!(hints[1].target_column, "id");
    }

    #[test]
    fn builds_safely_quoted_and_escaped_fk_navigation_query() {
        use DbEngine::Postgres as Pg;
        let nav = build_fk_navigation_query(Pg, "public", "users", "id", "42").unwrap();
        assert_eq!(
            nav.sql,
            "SELECT * FROM \"public\".\"users\" WHERE \"id\" = '42' LIMIT 100;"
        );
        assert_eq!(nav.title, "public.users (id = 42)");
        assert_eq!(nav.target_schema, "public");
        assert_eq!(nav.target_table, "users");
        assert_eq!(nav.target_column, "id");

        // Quotes containing double quotes in identifiers and single quotes in values.
        let tricky = build_fk_navigation_query(
            Pg,
            "my\"schema",
            "user \"accounts\"",
            "login\"name",
            "o'reilly'; DROP TABLE users;--",
        )
        .unwrap();
        assert_eq!(
            tricky.sql,
            "SELECT * FROM \"my\"\"schema\".\"user \"\"accounts\"\"\" WHERE \"login\"\"name\" = 'o''reilly''; DROP TABLE users;--' LIMIT 100;"
        );

        // Empty table or column identifier is rejected.
        assert!(build_fk_navigation_query(Pg, "public", "", "id", "1").is_err());
        assert!(build_fk_navigation_query(Pg, "public", "users", "", "1").is_err());
        assert!(build_fk_navigation_query(Pg, "public", "bad\0tbl", "id", "1").is_err());
    }

    #[test]
    fn mysql_navigation_uses_backticks() {
        let nav =
            build_fk_navigation_query(DbEngine::MySql, "app", "we`ird", "id", "42").unwrap();
        assert_eq!(
            nav.sql,
            "SELECT * FROM `app`.`we``ird` WHERE `id` = '42' LIMIT 100;"
        );
        let escaped =
            build_fk_navigation_query(DbEngine::MySql, "app", "users", "code", "a\\b").unwrap();
        assert!(
            escaped.sql.contains("`code` = _utf8mb4 X'615C62'"),
            "{}",
            escaped.sql
        );
    }
}
