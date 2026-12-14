//! Zero-network adapter from `db_core::schema::SchemaCache` to `db_sql::SchemaCatalog`.
//!
//! Autocomplete and schema-aware suggestions strictly read from this in-memory
//! snapshot and never perform network or disk I/O during typing.

use std::collections::HashSet;

use db_core::schema::{SchemaCache, TableInfo};
use db_sql::{CompletionColumn, CompletionTable, SchemaCatalog};

/// In-memory `db_sql::SchemaCatalog` built exclusively from `SchemaCache`.
///
/// Tables and views are sorted deterministically by `(name_lower, schema_lower)`
/// and preserve column ordinal order so autocomplete popups remain stable and
/// fast even on 10,000+ table schemas.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaCacheCatalog {
    tables: Vec<CompletionTable>,
    schemas: Vec<String>,
}

impl SchemaCacheCatalog {
    /// Create an empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a sorted, zero-network [`SchemaCacheCatalog`] from an in-memory [`SchemaCache`].
    ///
    /// Includes all cached tables, views, and materialized views with their columns
    /// and display data types, plus all cached schema names.
    pub fn from_schema_cache(cache: &SchemaCache) -> Self {
        let schemas = collect_sorted_schemas(cache);
        let mut tables = Vec::with_capacity(cache.table_count());

        for schema in &schemas {
            for table in cache.list_tables(schema) {
                tables.push(to_completion_table(table));
            }
            for view in cache.list_views(schema) {
                tables.push(to_completion_table(view));
            }
        }

        tables.sort_by(|a, b| {
            let a_name = a.name.to_ascii_lowercase();
            let b_name = b.name.to_ascii_lowercase();
            let a_schema = a.schema.as_deref().map(str::to_ascii_lowercase);
            let b_schema = b.schema.as_deref().map(str::to_ascii_lowercase);
            a_name
                .cmp(&b_name)
                .then_with(|| a_schema.cmp(&b_schema))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.schema.cmp(&b.schema))
        });

        Self { tables, schemas }
    }

    /// Number of tables and views in this catalog.
    pub fn table_count(&self) -> usize {
        self.tables.len()
    }

    /// Number of schemas in this catalog.
    pub fn schema_count(&self) -> usize {
        self.schemas.len()
    }

    /// `true` when neither tables nor schemas are cached.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.schemas.is_empty()
    }
}

impl SchemaCatalog for SchemaCacheCatalog {
    fn tables(&self) -> &[CompletionTable] {
        &self.tables
    }

    fn schemas(&self) -> &[String] {
        &self.schemas
    }
}

fn collect_sorted_schemas(cache: &SchemaCache) -> Vec<String> {
    let databases = cache.list_databases();

    // Pick a sentinel guaranteed not to match any cached database name so
    // `SchemaCache::list_schemas` returns every cached `SchemaInfo`.
    let mut sentinel = String::from("__invoke_db_all_schemas__");
    while databases
        .iter()
        .any(|db| db.name.eq_ignore_ascii_case(&sentinel))
    {
        sentinel.push('_');
    }

    let mut seen_lower = HashSet::new();
    let mut schemas = Vec::with_capacity(cache.schema_count());

    for schema in cache.list_schemas(&sentinel) {
        if schema.name.is_empty() {
            continue;
        }
        let key = schema.name.to_ascii_lowercase();
        if seen_lower.insert(key) {
            schemas.push(schema.name.clone());
        }
    }

    // Also include any schema names registered on databases even if no tables
    // have been loaded into them yet.
    for db in databases {
        for schema_name in &db.schemas {
            if schema_name.is_empty() {
                continue;
            }
            let key = schema_name.to_ascii_lowercase();
            if seen_lower.insert(key) {
                schemas.push(schema_name.clone());
            }
        }
    }

    schemas.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    schemas
}

/// Longest type label kept in a suggestion (MySQL `enum(...)` can be huge).
const MAX_TYPE_LEN: usize = 24;

/// Compact display form of a column type for the autocomplete popup:
/// `character varying(255)` → `varchar(255)`, `timestamp(3) with time zone` →
/// `timestamptz(3)`, `double precision` → `float8`; anything else is kept and
/// only clipped when very long.
pub(crate) fn short_type(raw: &str) -> String {
    let mut t = raw.trim().to_string();

    if let Some(at) = t.find(" with time zone") {
        t.replace_range(at..at + " with time zone".len(), "");
        let p = t
            .find(|c| c == '(' || c == '[' || c == ' ')
            .unwrap_or(t.len());
        t.insert_str(p, "tz");
    }
    t = t.replace(" without time zone", "");

    for (long, short) in [
        ("character varying", "varchar"),
        ("character", "char"),
        ("double precision", "float8"),
        ("bit varying", "varbit"),
    ] {
        if let Some(rest) = t.strip_prefix(long)
            && !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_')
        {
            t = format!("{short}{rest}");
            break;
        }
    }

    if t.chars().count() > MAX_TYPE_LEN {
        t = t.chars().take(MAX_TYPE_LEN - 1).collect::<String>() + "…";
    }
    t
}

fn to_completion_table(info: &TableInfo) -> CompletionTable {
    let mut cols: Vec<(u32, CompletionColumn)> = info
        .columns
        .iter()
        .map(|col| {
            (
                col.ordinal,
                CompletionColumn {
                    name: col.name.clone(),
                    data_type: short_type(&col.data_type),
                },
            )
        })
        .collect();
    cols.sort_by_key(|(ordinal, _)| *ordinal);

    CompletionTable {
        schema: (!info.schema.is_empty()).then(|| info.schema.clone()),
        name: info.name.clone(),
        columns: cols.into_iter().map(|(_, c)| c).collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use db_core::schema::{ColumnInfo, DatabaseInfo, ObjectKind, TablePrivileges};
    use db_sql::{CompletionKind, complete, complete_tokens, tokenize};

    use super::*;

    fn make_table(schema: &str, name: &str, kind: ObjectKind, cols: &[(&str, &str)]) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind,
            columns: cols
                .iter()
                .enumerate()
                .map(|(idx, (col_name, col_type))| ColumnInfo {
                    name: (*col_name).into(),
                    data_type: (*col_type).into(),
                    nullable: idx != 0,
                    default_expr: None,
                    is_primary_key: idx == 0,
                    ordinal: (idx + 1) as u32,
                    privileges: None,
                })
                .collect(),
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        }
    }

    #[test]
    fn short_type_compacts_postgres_names_and_keeps_the_rest() {
        let cases = [
            ("timestamp without time zone", "timestamp"),
            ("timestamp(3) without time zone", "timestamp(3)"),
            ("timestamp with time zone", "timestamptz"),
            ("timestamp(6) with time zone", "timestamptz(6)"),
            ("time with time zone", "timetz"),
            ("time without time zone", "time"),
            ("character varying(255)", "varchar(255)"),
            ("character varying", "varchar"),
            ("character(3)", "char(3)"),
            ("double precision", "float8"),
            ("bit varying(8)", "varbit(8)"),
            ("character varying(20)[]", "varchar(20)[]"),
            ("timestamp without time zone[]", "timestamp[]"),
            // Kept as-is.
            ("integer", "integer"),
            ("numeric(12,2)", "numeric(12,2)"),
            ("int(11) unsigned", "int(11) unsigned"),
            ("text", "text"),
            ("characteristic", "characteristic"),
            ("", ""),
        ];
        for (raw, want) in cases {
            assert_eq!(short_type(raw), want, "{raw}");
        }
        let long = short_type("enum('draft','sent','paid','void','refunded')");
        assert_eq!(long.chars().count(), MAX_TYPE_LEN);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn builds_sorted_catalog_with_tables_views_and_schemas() {
        let mut cache = SchemaCache::new();
        cache.upsert_database(DatabaseInfo {
            name: "app".into(),
            schemas: vec!["public".into(), "analytics".into()],
        });
        cache.upsert_table(make_table(
            "public",
            "users",
            ObjectKind::Table,
            &[("id", "bigint"), ("email", "text")],
        ));
        cache.upsert_table(make_table(
            "analytics",
            "active_users_v",
            ObjectKind::View,
            &[("user_id", "bigint"), ("last_seen", "timestamptz")],
        ));
        cache.upsert_table(make_table(
            "analytics",
            "daily_rollup_mv",
            ObjectKind::MaterializedView,
            &[("day", "date"), ("total", "numeric")],
        ));

        let catalog = SchemaCacheCatalog::from_schema_cache(&cache);
        assert_eq!(catalog.schema_count(), 2);
        assert_eq!(catalog.schemas(), &["analytics", "public"]);
        assert_eq!(catalog.table_count(), 3);

        let names: Vec<&str> = catalog.tables().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["active_users_v", "daily_rollup_mv", "users"]);
        assert_eq!(catalog.tables()[2].columns[1].name, "email");
        assert_eq!(catalog.tables()[2].columns[1].data_type, "text");

        // Verify schema.table and alias.column autocomplete work purely in-memory.
        let sql_schema = "SELECT * FROM analytics.act";
        let schema_hits = complete(sql_schema, sql_schema.len(), &catalog);
        assert_eq!(schema_hits.len(), 1);
        assert_eq!(schema_hits[0].label, "active_users_v");
        assert_eq!(schema_hits[0].kind, CompletionKind::Table);

        let sql_alias = "SELECT v.las FROM analytics.active_users_v v";
        let cursor = sql_alias.find("las").unwrap() + 3;
        let col_hits = complete(sql_alias, cursor, &catalog);
        assert_eq!(col_hits.len(), 1);
        assert_eq!(col_hits[0].label, "last_seen");
        assert_eq!(col_hits[0].kind, CompletionKind::Column);
    }

    #[test]
    fn ten_thousand_tables_contextual_autocomplete_is_fast_and_accurate() {
        let mut cache = SchemaCache::new();
        cache.upsert_database(DatabaseInfo {
            name: "warehouse".into(),
            schemas: vec!["public".into(), "sales".into()],
        });

        cache.upsert_tables_batch((0..10_000).map(|i| {
            let schema = if i % 5 == 0 { "sales" } else { "public" };
            let kind = if i % 10 == 0 {
                ObjectKind::View
            } else {
                ObjectKind::Table
            };
            make_table(
                schema,
                &format!("tbl_{i:05}"),
                kind,
                &[
                    ("id", "bigint"),
                    ("account_id", "bigint"),
                    ("created_at", "timestamptz"),
                ],
            )
        }));

        let catalog = SchemaCacheCatalog::from_schema_cache(&cache);
        assert_eq!(catalog.table_count(), 10_000);
        assert_eq!(catalog.schema_count(), 2);

        // 1. FROM table prefix completion on 10,000 tables.
        let from_sql = "SELECT * FROM tbl_042";
        let from_tokens = tokenize(from_sql);
        let t0 = Instant::now();
        let from_items = complete_tokens(&from_tokens, from_sql.len(), &catalog);
        let from_elapsed = t0.elapsed();

        assert_eq!(from_items.len(), 80, "sales tables need `sales.`");
        assert_eq!(from_items[0].label, "tbl_04201");
        assert_eq!(from_items[79].label, "tbl_04299");
        assert!(
            from_elapsed.as_millis() < 200,
            "10k table FROM completion took {from_elapsed:?}"
        );

        // 2. JOIN table prefix completion.
        let join_sql = "SELECT * FROM tbl_00001 a JOIN tbl_0999";
        let join_tokens = tokenize(join_sql);
        let join_items = complete_tokens(&join_tokens, join_sql.len(), &catalog);
        assert_eq!(join_items.len(), 8);
        assert_eq!(join_items[0].label, "tbl_09991");
        assert_eq!(join_items[7].label, "tbl_09999");

        // 3. Alias column completion (`alias.`) on 10,000 tables.
        let alias_sql = "SELECT t. FROM tbl_07777 t";
        let alias_cursor = alias_sql.find("t.").unwrap() + 2;
        let alias_tokens = tokenize(alias_sql);
        let t1 = Instant::now();
        let alias_items = complete_tokens(&alias_tokens, alias_cursor, &catalog);
        let alias_elapsed = t1.elapsed();

        let col_labels: Vec<&str> = alias_items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(col_labels, vec!["id", "account_id", "created_at"]);
        assert!(
            alias_items.iter().all(|i| i.kind == CompletionKind::Column),
            "expected only column completions for alias."
        );
        assert!(
            alias_elapsed.as_millis() < 200,
            "10k table alias. completion took {alias_elapsed:?}"
        );

        // 4. Schema-qualified completion (`sales.`).
        let sales_sql = "SELECT * FROM sales.tbl_0000";
        let sales_tokens = tokenize(sales_sql);
        let sales_items = complete_tokens(&sales_tokens, sales_sql.len(), &catalog);
        let sales_labels: Vec<&str> = sales_items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(sales_labels, vec!["tbl_00000", "tbl_00005"]);
    }
}
