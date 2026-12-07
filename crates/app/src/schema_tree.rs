//! Pure flattening builder from [`ProfileRuntimeState`]'s `SchemaCache` into
//! `Vec<ui_kit::TreeNode>` for `VirtualTreeElement`.
//!
//! Designed to stay sub-millisecond even with 10,000+ tables in a schema and
//! case-insensitive substring filtering.

use std::collections::HashSet;

use db_core::schema::{ColumnInfo, ObjectKind, TableInfo};
use gpui::SharedString;
use ui_kit::{TreeNode, TreeNodeKind};

use crate::profiles::ProfileRuntimeState;

const SEP: char = '\u{1f}';

/// Category folder beneath a schema node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderKind {
    Tables,
    Views,
    Functions,
}

impl FolderKind {
    const fn tag(self) -> &'static str {
        match self {
            Self::Tables => "tables",
            Self::Views => "views",
            Self::Functions => "functions",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Tables => "Tables",
            Self::Views => "Views",
            Self::Functions => "Functions",
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "tables" => Some(Self::Tables),
            "views" => Some(Self::Views),
            "functions" => Some(Self::Functions),
            _ => None,
        }
    }
}

/// Parsed semantic target for any schema tree node ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeTarget {
    Database {
        database: String,
    },
    Schema {
        database: String,
        schema: String,
    },
    Folder {
        database: String,
        schema: String,
        kind: FolderKind,
    },
    Object {
        schema: String,
        name: String,
        kind: ObjectKind,
    },
    Column {
        schema: String,
        table: String,
        column: String,
    },
}

fn object_kind_tag(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Table => "table",
        ObjectKind::View => "view",
        ObjectKind::MaterializedView => "matview",
        ObjectKind::Function => "function",
        ObjectKind::Procedure => "procedure",
    }
}

fn object_kind_from_tag(tag: &str) -> Option<ObjectKind> {
    match tag {
        "table" => Some(ObjectKind::Table),
        "view" => Some(ObjectKind::View),
        "matview" => Some(ObjectKind::MaterializedView),
        "function" => Some(ObjectKind::Function),
        "procedure" => Some(ObjectKind::Procedure),
        _ => None,
    }
}

fn tree_kind_for_object(kind: ObjectKind) -> TreeNodeKind {
    match kind {
        ObjectKind::Table => TreeNodeKind::Table,
        ObjectKind::View => TreeNodeKind::View,
        ObjectKind::MaterializedView => TreeNodeKind::MaterializedView,
        ObjectKind::Function => TreeNodeKind::Function,
        ObjectKind::Procedure => TreeNodeKind::Procedure,
    }
}

pub fn database_node_id(database: &str) -> SharedString {
    SharedString::from(format!("db{SEP}{database}"))
}

pub fn schema_node_id(database: &str, schema: &str) -> SharedString {
    SharedString::from(format!("schema{SEP}{database}{SEP}{schema}"))
}

pub fn folder_node_id(database: &str, schema: &str, kind: FolderKind) -> SharedString {
    SharedString::from(format!("folder{SEP}{database}{SEP}{schema}{SEP}{}", kind.tag()))
}

pub fn object_node_id(schema: &str, kind: ObjectKind, name: &str) -> SharedString {
    SharedString::from(format!(
        "obj{SEP}{schema}{SEP}{}{SEP}{name}",
        object_kind_tag(kind)
    ))
}

pub fn column_node_id(schema: &str, table: &str, column: &str) -> SharedString {
    SharedString::from(format!("col{SEP}{schema}{SEP}{table}{SEP}{column}"))
}

/// Parse a `TreeNode.id` emitted by [`build_schema_tree`] back into a [`NodeTarget`].
pub fn parse_node_id(id: &str) -> Option<NodeTarget> {
    let mut parts = id.split(SEP);
    let prefix = parts.next()?;
    match prefix {
        "db" => {
            let database = parts.next()?.to_string();
            if parts.next().is_some() {
                return None;
            }
            Some(NodeTarget::Database { database })
        }
        "schema" => {
            let database = parts.next()?.to_string();
            let schema = parts.next()?.to_string();
            if parts.next().is_some() {
                return None;
            }
            Some(NodeTarget::Schema { database, schema })
        }
        "folder" => {
            let database = parts.next()?.to_string();
            let schema = parts.next()?.to_string();
            let kind = FolderKind::from_tag(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            Some(NodeTarget::Folder {
                database,
                schema,
                kind,
            })
        }
        "obj" => {
            let schema = parts.next()?.to_string();
            let kind = object_kind_from_tag(parts.next()?)?;
            let name = parts.next()?.to_string();
            if parts.next().is_some() {
                return None;
            }
            Some(NodeTarget::Object { schema, name, kind })
        }
        "col" => {
            let schema = parts.next()?.to_string();
            let table = parts.next()?.to_string();
            let column = parts.next()?.to_string();
            if parts.next().is_some() {
                return None;
            }
            Some(NodeTarget::Column {
                schema,
                table,
                column,
            })
        }
        _ => None,
    }
}

/// Zero-allocation ASCII case-insensitive substring match (`needle` must already be lowercase).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn format_column_detail(col: &ColumnInfo) -> SharedString {
    if col.is_primary_key {
        SharedString::from(format!("{} · PK", col.data_type))
    } else if !col.nullable {
        SharedString::from(format!("{} · NOT NULL", col.data_type))
    } else {
        SharedString::from(col.data_type.clone())
    }
}

fn push_table_node(
    out: &mut Vec<TreeNode>,
    table: &TableInfo,
    expanded_nodes: &HashSet<SharedString>,
    filtering: bool,
) {
    let id = object_node_id(&table.schema, table.kind, &table.name);
    let has_columns = !table.columns.is_empty();
    let expanded = has_columns && !filtering && expanded_nodes.contains(&id);
    let detail = if has_columns {
        Some(SharedString::from(table.columns.len().to_string()))
    } else {
        None
    };

    out.push(TreeNode {
        id: id.clone(),
        label: SharedString::from(table.name.clone()),
        detail,
        kind: tree_kind_for_object(table.kind),
        depth: 3,
        expandable: has_columns,
        expanded,
        loading: false,
        status: None,
    });

    if expanded {
        for col in &table.columns {
            out.push(TreeNode {
                id: column_node_id(&table.schema, &table.name, &col.name),
                label: SharedString::from(col.name.clone()),
                detail: Some(format_column_detail(col)),
                kind: TreeNodeKind::Column,
                depth: 4,
                expandable: false,
                expanded: false,
                loading: false,
                status: None,
            });
        }
    }
}

/// Flatten the profile's [`db_core::schema::SchemaCache`] into visible [`TreeNode`] rows.
///
/// Hierarchy:
/// `Database (0) -> Schema (1) -> Folder[Tables|Views|Functions] (2) -> Object (3) -> Column (4)`.
///
/// When `filter` is non-empty, performs a case-insensitive substring filter and automatically
/// expands databases, schemas, and folders containing matching objects.
pub fn build_schema_tree(profile: &ProfileRuntimeState, filter: &str) -> Vec<TreeNode> {
    let cache = &profile.schema_cache;
    let needle_trimmed = filter.trim();
    let filtering = !needle_trimmed.is_empty();
    let needle_lower = if filtering {
        needle_trimmed.to_ascii_lowercase()
    } else {
        String::new()
    };

    let dbs = cache.list_databases();
    let fallback_db_name: Option<String> = if dbs.is_empty() && cache.schema_count() > 0 {
        let name = if profile.profile.config.database.is_empty() {
            "default".to_string()
        } else {
            profile.profile.config.database.clone()
        };
        Some(name)
    } else {
        None
    };

    let db_names: Vec<&str> = if let Some(ref fb) = fallback_db_name {
        vec![fb.as_str()]
    } else {
        dbs.iter().map(|d| d.name.as_str()).collect()
    };

    let mut out = Vec::with_capacity(if filtering { 128 } else { 256 });

    for db_name in db_names {
        let db_id = database_node_id(db_name);
        let schemas = cache.list_schemas(db_name);
        let db_expanded = filtering || profile.expanded_nodes.contains(&db_id);

        if filtering {
            let db_node_idx = out.len();
            let mut db_has_match = contains_ascii_ci(db_name, &needle_lower);
            out.push(TreeNode {
                id: db_id,
                label: SharedString::from(db_name.to_string()),
                detail: (!schemas.is_empty())
                    .then(|| SharedString::from(schemas.len().to_string())),
                kind: TreeNodeKind::Database,
                depth: 0,
                expandable: true,
                expanded: true,
                loading: false,
                status: None,
            });

            for schema in &schemas {
                let schema_matches = append_schema_filtered(
                    &mut out,
                    profile,
                    db_name,
                    schema,
                    &needle_lower,
                );
                db_has_match |= schema_matches;
            }

            if !db_has_match {
                out.truncate(db_node_idx);
            }
            continue;
        }

        out.push(TreeNode {
            id: db_id,
            label: SharedString::from(db_name.to_string()),
            detail: (!schemas.is_empty())
                .then(|| SharedString::from(schemas.len().to_string())),
            kind: TreeNodeKind::Database,
            depth: 0,
            expandable: true,
            expanded: db_expanded,
            loading: false,
            status: None,
        });

        if !db_expanded {
            continue;
        }

        for schema in schemas {
            append_schema_unfiltered(&mut out, profile, db_name, schema);
        }
    }

    out
}

fn append_schema_unfiltered(
    out: &mut Vec<TreeNode>,
    profile: &ProfileRuntimeState,
    db_name: &str,
    schema: &db_core::schema::SchemaInfo,
) {
    let cache = &profile.schema_cache;
    let schema_id = schema_node_id(db_name, &schema.name);
    let expanded = profile.expanded_nodes.contains(&schema_id);
    let loading = profile.loading_schemas.contains(&schema.name);

    let tables = cache.list_tables(&schema.name);
    let views = cache.list_views(&schema.name);
    let functions = cache.list_functions(&schema.name);

    let table_count = if !tables.is_empty() {
        tables.len()
    } else {
        schema.tables.len()
    };
    let view_count = if !views.is_empty() {
        views.len()
    } else {
        schema.views.len()
    };
    let fn_count = if !functions.is_empty() {
        functions.len()
    } else {
        schema.functions.len()
    };

    let detail = if loading {
        Some(SharedString::from("loading…"))
    } else if profile.loaded_schemas.contains(&schema.name)
        || table_count + view_count + fn_count > 0
    {
        Some(SharedString::from((table_count + view_count + fn_count).to_string()))
    } else {
        None
    };

    out.push(TreeNode {
        id: schema_id,
        label: SharedString::from(schema.name.clone()),
        detail,
        kind: TreeNodeKind::Schema,
        depth: 1,
        expandable: true,
        expanded,
        loading,
        status: None,
    });

    if !expanded {
        return;
    }

    // Tables folder
    let tables_folder_id = folder_node_id(db_name, &schema.name, FolderKind::Tables);
    let tables_expanded = profile.expanded_nodes.contains(&tables_folder_id);
    out.push(TreeNode {
        id: tables_folder_id,
        label: SharedString::from(FolderKind::Tables.label()),
        detail: Some(SharedString::from(table_count.to_string())),
        kind: TreeNodeKind::Folder,
        depth: 2,
        expandable: table_count > 0,
        expanded: tables_expanded && table_count > 0,
        loading: false,
        status: None,
    });
    if tables_expanded {
        if !tables.is_empty() {
            out.reserve(tables.len());
            for table in tables {
                push_table_node(out, table, &profile.expanded_nodes, false);
            }
        } else {
            for name in &schema.tables {
                out.push(TreeNode {
                    id: object_node_id(&schema.name, ObjectKind::Table, name),
                    label: SharedString::from(name.clone()),
                    detail: None,
                    kind: TreeNodeKind::Table,
                    depth: 3,
                    expandable: false,
                    expanded: false,
                    loading: false,
                    status: None,
                });
            }
        }
    }

    // Views folder
    let views_folder_id = folder_node_id(db_name, &schema.name, FolderKind::Views);
    let views_expanded = profile.expanded_nodes.contains(&views_folder_id);
    out.push(TreeNode {
        id: views_folder_id,
        label: SharedString::from(FolderKind::Views.label()),
        detail: Some(SharedString::from(view_count.to_string())),
        kind: TreeNodeKind::Folder,
        depth: 2,
        expandable: view_count > 0,
        expanded: views_expanded && view_count > 0,
        loading: false,
        status: None,
    });
    if views_expanded {
        if !views.is_empty() {
            for view in views {
                push_table_node(out, view, &profile.expanded_nodes, false);
            }
        } else {
            for name in &schema.views {
                out.push(TreeNode {
                    id: object_node_id(&schema.name, ObjectKind::View, name),
                    label: SharedString::from(name.clone()),
                    detail: None,
                    kind: TreeNodeKind::View,
                    depth: 3,
                    expandable: false,
                    expanded: false,
                    loading: false,
                    status: None,
                });
            }
        }
    }

    // Functions folder
    let fns_folder_id = folder_node_id(db_name, &schema.name, FolderKind::Functions);
    let fns_expanded = profile.expanded_nodes.contains(&fns_folder_id);
    out.push(TreeNode {
        id: fns_folder_id,
        label: SharedString::from(FolderKind::Functions.label()),
        detail: Some(SharedString::from(fn_count.to_string())),
        kind: TreeNodeKind::Folder,
        depth: 2,
        expandable: fn_count > 0,
        expanded: fns_expanded && fn_count > 0,
        loading: false,
        status: None,
    });
    if fns_expanded {
        if !functions.is_empty() {
            for func in functions {
                out.push(TreeNode {
                    id: object_node_id(&func.schema, ObjectKind::Function, &func.name),
                    label: SharedString::from(func.name.clone()),
                    detail: (!func.return_type.is_empty())
                        .then(|| SharedString::from(func.return_type.clone())),
                    kind: TreeNodeKind::Function,
                    depth: 3,
                    expandable: false,
                    expanded: false,
                    loading: false,
                    status: None,
                });
            }
        } else {
            for name in &schema.functions {
                out.push(TreeNode {
                    id: object_node_id(&schema.name, ObjectKind::Function, name),
                    label: SharedString::from(name.clone()),
                    detail: None,
                    kind: TreeNodeKind::Function,
                    depth: 3,
                    expandable: false,
                    expanded: false,
                    loading: false,
                    status: None,
                });
            }
        }
    }
}

fn append_schema_filtered(
    out: &mut Vec<TreeNode>,
    profile: &ProfileRuntimeState,
    db_name: &str,
    schema: &db_core::schema::SchemaInfo,
    needle_lower: &str,
) -> bool {
    let cache = &profile.schema_cache;
    let schema_name_match = contains_ascii_ci(&schema.name, needle_lower);

    let tables = cache.list_tables(&schema.name);
    let matched_tables: Vec<&TableInfo> = tables
        .into_iter()
        .filter(|t| schema_name_match || contains_ascii_ci(&t.name, needle_lower))
        .collect();
    let matched_summary_tables: Vec<&String> = if matched_tables.is_empty() {
        schema
            .tables
            .iter()
            .filter(|name| schema_name_match || contains_ascii_ci(name, needle_lower))
            .collect()
    } else {
        Vec::new()
    };

    let views = cache.list_views(&schema.name);
    let matched_views: Vec<&TableInfo> = views
        .into_iter()
        .filter(|v| schema_name_match || contains_ascii_ci(&v.name, needle_lower))
        .collect();
    let matched_summary_views: Vec<&String> = if matched_views.is_empty() {
        schema
            .views
            .iter()
            .filter(|name| schema_name_match || contains_ascii_ci(name, needle_lower))
            .collect()
    } else {
        Vec::new()
    };

    let functions = cache.list_functions(&schema.name);
    let matched_fns: Vec<&db_core::schema::FunctionInfo> = functions
        .into_iter()
        .filter(|f| schema_name_match || contains_ascii_ci(&f.name, needle_lower))
        .collect();
    let matched_summary_fns: Vec<&String> = if matched_fns.is_empty() {
        schema
            .functions
            .iter()
            .filter(|name| schema_name_match || contains_ascii_ci(name, needle_lower))
            .collect()
    } else {
        Vec::new()
    };

    let table_hits = matched_tables.len() + matched_summary_tables.len();
    let view_hits = matched_views.len() + matched_summary_views.len();
    let fn_hits = matched_fns.len() + matched_summary_fns.len();
    let total_hits = table_hits + view_hits + fn_hits;

    if total_hits == 0 && !schema_name_match {
        return false;
    }

    out.push(TreeNode {
        id: schema_node_id(db_name, &schema.name),
        label: SharedString::from(schema.name.clone()),
        detail: Some(SharedString::from(format!("{total_hits} matches"))),
        kind: TreeNodeKind::Schema,
        depth: 1,
        expandable: true,
        expanded: total_hits > 0,
        loading: profile.loading_schemas.contains(&schema.name),
        status: None,
    });

    if table_hits > 0 {
        out.push(TreeNode {
            id: folder_node_id(db_name, &schema.name, FolderKind::Tables),
            label: SharedString::from(FolderKind::Tables.label()),
            detail: Some(SharedString::from(table_hits.to_string())),
            kind: TreeNodeKind::Folder,
            depth: 2,
            expandable: true,
            expanded: true,
            loading: false,
            status: None,
        });
        for table in matched_tables {
            push_table_node(out, table, &profile.expanded_nodes, true);
        }
        for name in matched_summary_tables {
            out.push(TreeNode {
                id: object_node_id(&schema.name, ObjectKind::Table, name),
                label: SharedString::from(name.clone()),
                detail: None,
                kind: TreeNodeKind::Table,
                depth: 3,
                expandable: false,
                expanded: false,
                loading: false,
                status: None,
            });
        }
    }

    if view_hits > 0 {
        out.push(TreeNode {
            id: folder_node_id(db_name, &schema.name, FolderKind::Views),
            label: SharedString::from(FolderKind::Views.label()),
            detail: Some(SharedString::from(view_hits.to_string())),
            kind: TreeNodeKind::Folder,
            depth: 2,
            expandable: true,
            expanded: true,
            loading: false,
            status: None,
        });
        for view in matched_views {
            push_table_node(out, view, &profile.expanded_nodes, true);
        }
        for name in matched_summary_views {
            out.push(TreeNode {
                id: object_node_id(&schema.name, ObjectKind::View, name),
                label: SharedString::from(name.clone()),
                detail: None,
                kind: TreeNodeKind::View,
                depth: 3,
                expandable: false,
                expanded: false,
                loading: false,
                status: None,
            });
        }
    }

    if fn_hits > 0 {
        out.push(TreeNode {
            id: folder_node_id(db_name, &schema.name, FolderKind::Functions),
            label: SharedString::from(FolderKind::Functions.label()),
            detail: Some(SharedString::from(fn_hits.to_string())),
            kind: TreeNodeKind::Folder,
            depth: 2,
            expandable: true,
            expanded: true,
            loading: false,
            status: None,
        });
        for func in matched_fns {
            out.push(TreeNode {
                id: object_node_id(&func.schema, ObjectKind::Function, &func.name),
                label: SharedString::from(func.name.clone()),
                detail: (!func.return_type.is_empty())
                    .then(|| SharedString::from(func.return_type.clone())),
                kind: TreeNodeKind::Function,
                depth: 3,
                expandable: false,
                expanded: false,
                loading: false,
                status: None,
            });
        }
        for name in matched_summary_fns {
            out.push(TreeNode {
                id: object_node_id(&schema.name, ObjectKind::Function, name),
                label: SharedString::from(name.clone()),
                detail: None,
                kind: TreeNodeKind::Function,
                depth: 3,
                expandable: false,
                expanded: false,
                loading: false,
                status: None,
            });
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{ConnectionProfile, PasswordPolicy};
    use db_core::driver::SslMode;
    use db_core::schema::{DatabaseInfo, FunctionInfo, SchemaInfo, TablePrivileges};

    fn make_profile_with_10k_tables() -> ProfileRuntimeState {
        let profile = ConnectionProfile::new_postgres(
            "bench",
            "Bench PG",
            "localhost",
            5432,
            "benchdb",
            "postgres",
            SslMode::Disable,
            PasswordPolicy::Save,
        );
        let mut rt = ProfileRuntimeState::new(profile);
        rt.schema_cache.upsert_database(DatabaseInfo {
            name: "benchdb".into(),
            schemas: vec!["public".into()],
        });
        rt.schema_cache.upsert_schema(SchemaInfo {
            name: "public".into(),
            ..SchemaInfo::default()
        });
        rt.schema_cache.upsert_tables_batch((0..10_000).map(|i| TableInfo {
            schema: "public".into(),
            name: format!("tbl_{i:05}"),
            kind: ObjectKind::Table,
            columns: if i == 42 {
                vec![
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
                        name: "payload".into(),
                        data_type: "jsonb".into(),
                        nullable: true,
                        default_expr: None,
                        is_primary_key: false,
                        ordinal: 2,
                        privileges: None,
                    },
                ]
            } else {
                Vec::new()
            },
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        }));
        rt.schema_cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "active_orders_view".into(),
            kind: ObjectKind::View,
            columns: Vec::new(),
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::read_only(),
            estimated_rows: None,
        });
        rt.schema_cache.upsert_function(FunctionInfo {
            schema: "public".into(),
            name: "compute_totals".into(),
            return_type: "numeric".into(),
            params: Vec::new(),
        });
        rt.loaded_schemas.insert("public".into());
        rt
    }

    #[test]
    fn flattens_and_filters_10k_tables_fast() {
        let mut rt = make_profile_with_10k_tables();

        // Collapsed root: only the database node is emitted.
        let collapsed = build_schema_tree(&rt, "");
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].kind, TreeNodeKind::Database);

        // Expand db -> schema -> tables folder + table tbl_00042 columns.
        rt.expanded_nodes.insert(database_node_id("benchdb"));
        rt.expanded_nodes
            .insert(schema_node_id("benchdb", "public"));
        rt.expanded_nodes.insert(folder_node_id(
            "benchdb",
            "public",
            FolderKind::Tables,
        ));
        rt.expanded_nodes
            .insert(object_node_id("public", ObjectKind::Table, "tbl_00042"));

        let expanded = build_schema_tree(&rt, "");
        // 1 db + 1 schema + 3 folders + 10_000 tables + 2 columns of tbl_00042 = 10_007
        assert_eq!(expanded.len(), 10_007);

        // Case-insensitive filter across 10k tables.
        let filtered = build_schema_tree(&rt, "TBL_0999");
        // 1 db + 1 schema + 1 tables folder + 10 tables (tbl_09990..=tbl_09999) = 13
        assert_eq!(filtered.len(), 13);
        assert_eq!(filtered[3].label.as_ref(), "tbl_09990");
        assert_eq!(filtered[12].label.as_ref(), "tbl_09999");

        // Filter matching a function and a view.
        let fn_filtered = build_schema_tree(&rt, "COMPUTE_TOTALS");
        assert_eq!(fn_filtered.len(), 4);
        assert_eq!(fn_filtered[3].kind, TreeNodeKind::Function);
        assert_eq!(
            fn_filtered[3].detail.as_ref().map(SharedString::as_ref),
            Some("numeric")
        );

        let view_filtered = build_schema_tree(&rt, "orders_view");
        assert_eq!(view_filtered.len(), 4);
        assert_eq!(view_filtered[3].kind, TreeNodeKind::View);
    }

    #[test]
    fn node_id_roundtrip_parses_all_targets() {
        assert_eq!(
            parse_node_id(&database_node_id("app.db")),
            Some(NodeTarget::Database {
                database: "app.db".into()
            })
        );
        assert_eq!(
            parse_node_id(&schema_node_id("app.db", "public")),
            Some(NodeTarget::Schema {
                database: "app.db".into(),
                schema: "public".into()
            })
        );
        assert_eq!(
            parse_node_id(&folder_node_id("app.db", "public", FolderKind::Views)),
            Some(NodeTarget::Folder {
                database: "app.db".into(),
                schema: "public".into(),
                kind: FolderKind::Views
            })
        );
        assert_eq!(
            parse_node_id(&object_node_id(
                "public",
                ObjectKind::MaterializedView,
                "mv:stats"
            )),
            Some(NodeTarget::Object {
                schema: "public".into(),
                name: "mv:stats".into(),
                kind: ObjectKind::MaterializedView
            })
        );
        assert_eq!(
            parse_node_id(&column_node_id("public", "users", "email")),
            Some(NodeTarget::Column {
                schema: "public".into(),
                table: "users".into(),
                column: "email".into()
            })
        );
        assert_eq!(parse_node_id("invalid"), None);
    }
}
