//! `SchemaCache` → [`ErGraph`] mapping for one schema.
//!
//! * One node per table (optionally views) of the schema, filtered by name.
//! * Optional focus: only the focus table plus its direct FK neighbours.
//! * One edge per foreign key (composite FKs stay a single edge).
//! * FK targets in another schema become `External` ghost nodes (columns from the
//!   cache when that schema is loaded, else synthesized from the FK columns).
//! * FK targets missing from this schema become `Missing` ghost nodes.

use std::collections::{BTreeSet, HashMap};

use db_core::schema::{ColumnInfo, ObjectKind, SchemaCache, TableInfo};
use gpui::SharedString;
use ui_kit::er_canvas::{ErCardinality, ErColumn, ErEdge, ErGraph, ErNode, ErNodeKind};

/// Inputs for [`build_er_graph`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErBuildOptions {
    /// Include views / materialized views as (unconnected) nodes.
    pub include_views: bool,
    /// Case-insensitive substring filter on table names (empty = all).
    pub table_filter: String,
    /// Restrict to this table and its direct FK neighbours (both directions);
    /// the name filter is ignored while focused. Unknown tables disable focus.
    pub focus_table: Option<String>,
}

/// The catalog table behind a node.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ErTableRef {
    pub schema: String,
    pub table: String,
    pub kind: ErNodeKind,
}

/// Counters shown in the toolbar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ErGraphStats {
    /// Tables (and views when included) in the schema before filtering.
    pub schema_tables: usize,
    /// Tables of the schema shown as regular nodes.
    pub shown_tables: usize,
    /// External / missing ghost nodes.
    pub ghost_tables: usize,
    /// FK edges.
    pub relations: usize,
}

/// Result of [`build_er_graph`]: `refs[i]` describes `graph.nodes[i]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErBuildOutput {
    pub graph: ErGraph,
    pub refs: Vec<ErTableRef>,
    pub stats: ErGraphStats,
}

/// Stable node id for a table (`schema.table`).
pub fn er_node_id(schema: &str, table: &str) -> String {
    format!("{schema}.{table}")
}

type Key = (String, String);

fn key(schema: &str, table: &str) -> Key {
    (schema.to_ascii_lowercase(), table.to_ascii_lowercase())
}

fn format_rows(rows: i64) -> String {
    let r = rows.max(0) as f64;
    if r >= 1e9 {
        format!("~{:.1}B rows", r / 1e9)
    } else if r >= 1e6 {
        format!("~{:.1}M rows", r / 1e6)
    } else if r >= 1e3 {
        format!("~{:.1}k rows", r / 1e3)
    } else {
        format!("~{rows} rows")
    }
}

fn map_columns(table: &TableInfo) -> Vec<ErColumn> {
    let fk_cols: BTreeSet<String> = table
        .foreign_keys
        .iter()
        .flat_map(|fk| fk.source_columns.iter().map(|c| c.to_ascii_lowercase()))
        .collect();
    let mut cols: Vec<&ColumnInfo> = table.columns.iter().collect();
    cols.sort_by_key(|c| c.ordinal);
    cols.into_iter()
        .map(|c| ErColumn {
            name: c.name.clone().into(),
            data_type: c.data_type.clone().into(),
            is_primary_key: c.is_primary_key,
            is_foreign_key: fk_cols.contains(&c.name.to_ascii_lowercase()),
            nullable: c.nullable,
        })
        .collect()
}

fn table_node(table: &TableInfo, kind: ErNodeKind, subtitle: Option<String>) -> ErNode {
    ErNode {
        id: er_node_id(&table.schema, &table.name).into(),
        title: table.name.clone().into(),
        subtitle: subtitle.map(SharedString::from),
        kind,
        columns: map_columns(table),
    }
}

fn resolve_columns(node: &ErNode, names: &[String]) -> Vec<usize> {
    names
        .iter()
        .filter_map(|n| {
            node.columns
                .iter()
                .position(|c| c.name.as_ref().eq_ignore_ascii_case(n))
        })
        .collect()
}

/// Build the ER graph of `schema` from the cache. Deterministic: nodes follow
/// table-name order, ghosts are appended in first-reference order.
pub fn build_er_graph(cache: &SchemaCache, schema: &str, opts: &ErBuildOptions) -> ErBuildOutput {
    let schema_lower = schema.to_ascii_lowercase();
    let mut candidates: Vec<&TableInfo> = cache.list_tables(schema);
    if opts.include_views {
        candidates.extend(cache.list_views(schema));
        candidates.sort_by_key(|t| t.name.to_ascii_lowercase());
    }
    let schema_tables = candidates.len();

    // Focus set: the focus table plus direct neighbours inside this schema.
    let focus_set: Option<BTreeSet<Key>> = opts.focus_table.as_ref().and_then(|f| {
        let focus = cache.get_table(schema, f)?;
        let mut set = BTreeSet::new();
        set.insert(key(&focus.schema, &focus.name));
        for fk in &focus.foreign_keys {
            set.insert(key(&fk.target_schema, &fk.target_table));
        }
        for fk in cache.incoming_fks(&focus.schema, &focus.name) {
            set.insert(key(&fk.source_schema, &fk.source_table));
        }
        Some(set)
    });
    let filter = opts.table_filter.trim().to_ascii_lowercase();

    let included: Vec<&TableInfo> = candidates
        .into_iter()
        .filter(|t| {
            // Focus mode shows the whole neighbourhood and ignores the name filter.
            match &focus_set {
                Some(set) => set.contains(&key(&t.schema, &t.name)),
                None => filter.is_empty() || t.name.to_ascii_lowercase().contains(&filter),
            }
        })
        .collect();

    let mut graph = ErGraph::new();
    let mut refs = Vec::new();
    let mut index: HashMap<Key, usize> = HashMap::new();
    for t in &included {
        let kind = match t.kind {
            ObjectKind::View | ObjectKind::MaterializedView => ErNodeKind::View,
            _ => ErNodeKind::Table,
        };
        index.insert(key(&t.schema, &t.name), graph.nodes.len());
        graph
            .nodes
            .push(table_node(t, kind, t.estimated_rows.map(format_rows)));
        refs.push(ErTableRef {
            schema: t.schema.clone(),
            table: t.name.clone(),
            kind,
        });
    }
    let shown_tables = graph.nodes.len();

    for t in &included {
        let src = index[&key(&t.schema, &t.name)];
        for fk in &t.foreign_keys {
            let tk = key(&fk.target_schema, &fk.target_table);
            let dst = match index.get(&tk) {
                Some(&i) => i,
                None => {
                    let cross_schema = tk.0 != schema_lower;
                    let target = cache.get_table(&fk.target_schema, &fk.target_table);
                    if !cross_schema && target.is_some() {
                        // Same-schema table hidden by the filter / focus: drop the edge.
                        continue;
                    }
                    let kind = if cross_schema {
                        ErNodeKind::External
                    } else {
                        ErNodeKind::Missing
                    };
                    let node = match target {
                        Some(tt) => table_node(tt, kind, Some(tt.schema.clone())),
                        None => ErNode {
                            id: er_node_id(&fk.target_schema, &fk.target_table).into(),
                            title: fk.target_table.clone().into(),
                            subtitle: Some(if cross_schema {
                                fk.target_schema.clone().into()
                            } else {
                                "not loaded".into()
                            }),
                            kind,
                            columns: fk
                                .target_columns
                                .iter()
                                .map(|c| {
                                    let mut col = ErColumn::new(c.clone(), "");
                                    col.is_primary_key = true;
                                    col.nullable = false;
                                    col
                                })
                                .collect(),
                        },
                    };
                    let i = graph.nodes.len();
                    index.insert(tk, i);
                    graph.nodes.push(node);
                    refs.push(ErTableRef {
                        schema: fk.target_schema.clone(),
                        table: fk.target_table.clone(),
                        kind,
                    });
                    i
                }
            };
            let source_columns = resolve_columns(&graph.nodes[src], &fk.source_columns);
            let target_columns = resolve_columns(&graph.nodes[dst], &fk.target_columns);

            let pk: BTreeSet<String> = t
                .columns
                .iter()
                .filter(|c| c.is_primary_key)
                .map(|c| c.name.to_ascii_lowercase())
                .collect();
            let fk_cols: BTreeSet<String> = fk
                .source_columns
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect();
            let cardinality = if !pk.is_empty() && pk == fk_cols {
                ErCardinality::OneToOne
            } else {
                ErCardinality::ManyToOne
            };
            let optional = source_columns
                .iter()
                .any(|&c| graph.nodes[src].columns[c].nullable);
            graph.edges.push(ErEdge {
                name: fk.name.clone().into(),
                source: src,
                source_columns,
                target: dst,
                target_columns,
                cardinality,
                optional,
            });
        }
    }

    let stats = ErGraphStats {
        schema_tables,
        shown_tables,
        ghost_tables: graph.nodes.len() - shown_tables,
        relations: graph.edges.len(),
    };
    ErBuildOutput { graph, refs, stats }
}
