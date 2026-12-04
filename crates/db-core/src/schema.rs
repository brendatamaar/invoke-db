//! Indexed in-memory schema cache (`database -> schema -> table/view/function`,
//! columns, outgoing/incoming foreign keys, and table/column privileges).
//!
//! Reads never touch the network and use secondary indexes so 10,000+ table
//! schemas stay sub-millisecond for schema browser rendering and autocomplete.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

/// Kind of object stored in a schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
}

/// Table-level privileges (UI hint only; server still enforces RLS/triggers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TablePrivileges {
    pub can_select: bool,
    pub can_insert: bool,
    pub can_update: bool,
    pub can_delete: bool,
}

impl TablePrivileges {
    pub const fn all() -> Self {
        Self {
            can_select: true,
            can_insert: true,
            can_update: true,
            can_delete: true,
        }
    }

    pub const fn read_only() -> Self {
        Self {
            can_select: true,
            can_insert: false,
            can_update: false,
            can_delete: false,
        }
    }

    pub const fn none() -> Self {
        Self {
            can_select: false,
            can_insert: false,
            can_update: false,
            can_delete: false,
        }
    }
}

/// Optional column-level privilege overrides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ColumnPrivileges {
    pub can_select: bool,
    pub can_insert: bool,
    pub can_update: bool,
}

/// Metadata for a single table/view column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_expr: Option<String>,
    pub is_primary_key: bool,
    pub ordinal: u32,
    pub privileges: Option<ColumnPrivileges>,
}

/// Foreign key relationship between two tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub source_schema: String,
    pub source_table: String,
    pub source_columns: Vec<String>,
    pub target_schema: String,
    pub target_table: String,
    pub target_columns: Vec<String>,
}

/// Parameter metadata for a database function or stored procedure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionParam {
    pub name: String,
    pub data_type: String,
    pub mode: String,
}

/// Metadata for a database function or stored procedure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionInfo {
    pub schema: String,
    pub name: String,
    pub return_type: String,
    pub params: Vec<FunctionParam>,
}

/// Full metadata for a table, view, or materialized view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableInfo {
    pub schema: String,
    pub name: String,
    pub kind: ObjectKind,
    pub columns: Vec<ColumnInfo>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
    pub privileges: TablePrivileges,
    pub estimated_rows: Option<i64>,
}

/// Schema summary node in the catalog hierarchy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaInfo {
    pub name: String,
    pub tables: Vec<String>,
    pub views: Vec<String>,
    pub functions: Vec<String>,
}

/// Database node in the catalog hierarchy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub schemas: Vec<String>,
}

type QualifiedKey = (String, String);

fn normalize(s: &str) -> String {
    s.to_ascii_lowercase()
}

fn qualified_key(schema: &str, name: &str) -> QualifiedKey {
    (normalize(schema), normalize(name))
}

/// Indexed in-memory metadata catalog designed for fast browser listing,
/// prefix search, FK navigation (both outgoing & incoming), and grant checks.
#[derive(Debug, Default, Clone)]
pub struct SchemaCache {
    databases: BTreeMap<String, DatabaseInfo>,
    schemas: BTreeMap<String, SchemaInfo>,
    tables: HashMap<QualifiedKey, TableInfo>,
    /// Sorted table names (normalized) per normalized schema for `ObjectKind::Table`.
    tables_by_schema: HashMap<String, BTreeSet<String>>,
    /// Sorted view / matview names (normalized) per normalized schema.
    views_by_schema: HashMap<String, BTreeSet<String>>,
    /// Normalized table name -> set of normalized schemas containing it.
    schemas_by_table_name: HashMap<String, BTreeSet<String>>,
    /// Sorted `(name_lower, schema_lower)` keys enabling O(log N + k) prefix search.
    name_prefix_index: BTreeSet<(String, String)>,
    /// Reverse FK index: `(target_schema_lower, target_table_lower)` -> list of `(source_schema_lower, source_table_lower, fk_idx)`.
    incoming_fks: HashMap<QualifiedKey, Vec<(String, String, usize)>>,
    /// Functions keyed by `(schema_lower, func_lower)`.
    functions: HashMap<QualifiedKey, FunctionInfo>,
    /// Sorted function names (normalized) per normalized schema.
    functions_by_schema: HashMap<String, BTreeSet<String>>,
}

impl SchemaCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list_databases(&self) -> Vec<&DatabaseInfo> {
        self.databases.values().collect()
    }

    pub fn list_schemas(&self, database: &str) -> Vec<&SchemaInfo> {
        let db_key = normalize(database);
        if let Some(db) = self.databases.get(&db_key) {
            db.schemas
                .iter()
                .filter_map(|s| self.schemas.get(&normalize(s)))
                .collect()
        } else {
            self.schemas.values().collect()
        }
    }

    pub fn list_tables(&self, schema: &str) -> Vec<&TableInfo> {
        let sk = normalize(schema);
        let Some(names) = self.tables_by_schema.get(&sk) else {
            return Vec::new();
        };
        names
            .iter()
            .filter_map(|name| self.tables.get(&(sk.clone(), name.clone())))
            .collect()
    }

    pub fn list_views(&self, schema: &str) -> Vec<&TableInfo> {
        let sk = normalize(schema);
        let Some(names) = self.views_by_schema.get(&sk) else {
            return Vec::new();
        };
        names
            .iter()
            .filter_map(|name| self.tables.get(&(sk.clone(), name.clone())))
            .collect()
    }

    pub fn list_functions(&self, schema: &str) -> Vec<&FunctionInfo> {
        let sk = normalize(schema);
        let Some(names) = self.functions_by_schema.get(&sk) else {
            return Vec::new();
        };
        names
            .iter()
            .filter_map(|name| self.functions.get(&(sk.clone(), name.clone())))
            .collect()
    }

    pub fn get_table(&self, schema: &str, table: &str) -> Option<&TableInfo> {
        self.tables.get(&qualified_key(schema, table))
    }

    pub fn get_function(&self, schema: &str, name: &str) -> Option<&FunctionInfo> {
        self.functions.get(&qualified_key(schema, name))
    }

    /// O(1) index lookup for tables matching `name` across all schemas.
    pub fn find_tables_by_name(&self, name: &str) -> Vec<&TableInfo> {
        let nk = normalize(name);
        let Some(schemas) = self.schemas_by_table_name.get(&nk) else {
            return Vec::new();
        };
        schemas
            .iter()
            .filter_map(|sk| self.tables.get(&(sk.clone(), nk.clone())))
            .collect()
    }

    /// O(log N + limit) case-insensitive prefix search over all cached tables/views.
    pub fn search_tables_prefix(&self, prefix: &str, limit: usize) -> Vec<&TableInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let p = normalize(prefix);
        let start = (p.clone(), String::new());
        let mut out = Vec::with_capacity(limit.min(64));
        for (name_lower, schema_lower) in self.name_prefix_index.range(start..) {
            if !name_lower.starts_with(&p) {
                break;
            }
            if let Some(info) = self.tables.get(&(schema_lower.clone(), name_lower.clone())) {
                out.push(info);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn columns_of(&self, schema: &str, table: &str) -> &[ColumnInfo] {
        self.get_table(schema, table)
            .map_or(&[], |t| t.columns.as_slice())
    }

    pub fn outgoing_fks(&self, schema: &str, table: &str) -> &[ForeignKeyInfo] {
        self.get_table(schema, table)
            .map_or(&[], |t| t.foreign_keys.as_slice())
    }

    /// O(1) reverse foreign-key lookup: all FKs in other tables referencing `(schema, table)`.
    pub fn incoming_fks(&self, schema: &str, table: &str) -> Vec<&ForeignKeyInfo> {
        let key = qualified_key(schema, table);
        let Some(refs) = self.incoming_fks.get(&key) else {
            return Vec::new();
        };
        refs.iter()
            .filter_map(|(src_s, src_t, idx)| {
                self.tables
                    .get(&(src_s.clone(), src_t.clone()))
                    .and_then(|t| t.foreign_keys.get(*idx))
            })
            .collect()
    }

    pub fn table_privileges(&self, schema: &str, table: &str) -> Option<TablePrivileges> {
        self.get_table(schema, table).map(|t| t.privileges)
    }

    pub fn can_edit_column(&self, schema: &str, table: &str, column: &str) -> bool {
        let Some(tbl) = self.get_table(schema, table) else {
            return false;
        };
        let Some(col) = tbl
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(column))
        else {
            return false;
        };
        match col.privileges {
            Some(cp) => cp.can_update,
            None => tbl.privileges.can_update,
        }
    }

    pub fn upsert_database(&mut self, db: DatabaseInfo) {
        self.databases.insert(normalize(&db.name), db);
    }

    pub fn upsert_schema(&mut self, schema: SchemaInfo) {
        self.schemas.insert(normalize(&schema.name), schema);
    }

    pub fn upsert_table(&mut self, table: TableInfo) {
        let sk = normalize(&table.schema);
        let nk = normalize(&table.name);
        let qk = (sk.clone(), nk.clone());

        // Remove stale secondary index entries if replacing an existing table.
        if self.tables.contains_key(&qk) {
            self.remove_table(&table.schema, &table.name);
        }

        // Ensure schema entry exists so incremental loads populate schema lists cleanly.
        self.schemas
            .entry(sk.clone())
            .or_insert_with(|| SchemaInfo {
                name: table.schema.clone(),
                ..SchemaInfo::default()
            });

        match table.kind {
            ObjectKind::Table => {
                self.tables_by_schema
                    .entry(sk.clone())
                    .or_default()
                    .insert(nk.clone());
            }
            ObjectKind::View | ObjectKind::MaterializedView => {
                self.views_by_schema
                    .entry(sk.clone())
                    .or_default()
                    .insert(nk.clone());
            }
            ObjectKind::Function | ObjectKind::Procedure => {}
        }

        self.schemas_by_table_name
            .entry(nk.clone())
            .or_default()
            .insert(sk.clone());
        self.name_prefix_index.insert((nk.clone(), sk.clone()));

        for (idx, fk) in table.foreign_keys.iter().enumerate() {
            let target_key = qualified_key(&fk.target_schema, &fk.target_table);
            self.incoming_fks
                .entry(target_key)
                .or_default()
                .push((sk.clone(), nk.clone(), idx));
        }

        self.tables.insert(qk, table);
    }

    pub fn upsert_tables_batch(&mut self, tables: impl IntoIterator<Item = TableInfo>) {
        for table in tables {
            self.upsert_table(table);
        }
    }

    pub fn upsert_function(&mut self, func: FunctionInfo) {
        let sk = normalize(&func.schema);
        let nk = normalize(&func.name);
        self.schemas
            .entry(sk.clone())
            .or_insert_with(|| SchemaInfo {
                name: func.schema.clone(),
                ..SchemaInfo::default()
            });
        self.functions_by_schema
            .entry(sk.clone())
            .or_default()
            .insert(nk.clone());
        self.functions.insert((sk, nk), func);
    }

    pub fn remove_table(&mut self, schema: &str, table: &str) -> Option<TableInfo> {
        let sk = normalize(schema);
        let nk = normalize(table);
        let qk = (sk.clone(), nk.clone());
        let removed = self.tables.remove(&qk)?;

        if let Some(set) = self.tables_by_schema.get_mut(&sk) {
            set.remove(&nk);
        }
        if let Some(set) = self.views_by_schema.get_mut(&sk) {
            set.remove(&nk);
        }
        if let Some(schemas) = self.schemas_by_table_name.get_mut(&nk) {
            schemas.remove(&sk);
            if schemas.is_empty() {
                self.schemas_by_table_name.remove(&nk);
            }
        }
        self.name_prefix_index.remove(&(nk.clone(), sk.clone()));

        for fk in &removed.foreign_keys {
            let target_key = qualified_key(&fk.target_schema, &fk.target_table);
            if let Some(list) = self.incoming_fks.get_mut(&target_key) {
                list.retain(|(s, t, _)| !(s == &sk && t == &nk));
                if list.is_empty() {
                    self.incoming_fks.remove(&target_key);
                }
            }
        }

        Some(removed)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn table_count(&self) -> usize {
        self.tables.len()
    }

    pub fn schema_count(&self) -> usize {
        self.schemas.len()
    }

    pub fn function_count(&self) -> usize {
        self.functions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_table(schema: &str, name: &str) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind: ObjectKind::Table,
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: true,
                    ordinal: 1,
                    privileges: None,
                },
                ColumnInfo {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 2,
                    privileges: Some(ColumnPrivileges {
                        can_select: true,
                        can_insert: true,
                        can_update: false,
                    }),
                },
            ],
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: Some(100),
        }
    }

    #[test]
    fn indexes_10k_tables_and_searches_prefixes_fast() {
        let mut cache = SchemaCache::new();
        cache.upsert_database(DatabaseInfo {
            name: "app".into(),
            schemas: vec!["public".into()],
        });
        cache.upsert_tables_batch((0..10_000).map(|i| TableInfo {
            schema: "public".into(),
            name: format!("tbl_{i:05}"),
            kind: ObjectKind::Table,
            columns: Vec::new(),
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::read_only(),
            estimated_rows: None,
        }));

        assert_eq!(cache.table_count(), 10_000);
        assert_eq!(cache.list_tables("PUBLIC").len(), 10_000);
        assert!(cache.get_table("public", "TBL_09999").is_some());

        let hits = cache.search_tables_prefix("tbl_042", 20);
        assert_eq!(hits.len(), 20);
        assert_eq!(hits[0].name, "tbl_04200");
        assert_eq!(hits[19].name, "tbl_04219");
    }

    #[test]
    fn outgoing_and_incoming_fks_and_column_privileges() {
        let mut cache = SchemaCache::new();
        let users = sample_table("public", "users");
        let mut orders = sample_table("public", "orders");
        orders.foreign_keys.push(ForeignKeyInfo {
            name: "orders_user_id_fkey".into(),
            source_schema: "public".into(),
            source_table: "orders".into(),
            source_columns: vec!["user_id".into()],
            target_schema: "public".into(),
            target_table: "users".into(),
            target_columns: vec!["id".into()],
        });

        cache.upsert_table(users);
        cache.upsert_table(orders);

        assert_eq!(cache.outgoing_fks("public", "orders").len(), 1);
        let incoming = cache.incoming_fks("PUBLIC", "USERS");
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].source_table, "orders");

        // Column-level override denies update on email, while id inherits table grant.
        assert!(cache.can_edit_column("public", "users", "id"));
        assert!(!cache.can_edit_column("public", "users", "email"));
        assert!(!cache.can_edit_column("public", "users", "missing"));

        // Removing source table cleans up reverse FK index.
        cache.remove_table("public", "orders");
        assert!(cache.incoming_fks("public", "users").is_empty());
    }
}
