use db_core::schema::{
    ColumnInfo, ForeignKeyInfo, ObjectKind, SchemaCache, TableInfo, TablePrivileges,
};
use ui_kit::er_canvas::{ErCanvasAction, ErCanvasState, ErCardinality, ErNodeKind, ErRect};

use super::*;

fn column(name: &str, ty: &str, pk: bool, nullable: bool, ordinal: u32) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: ty.into(),
        nullable,
        default_expr: None,
        is_primary_key: pk,
        ordinal,
        privileges: None,
    }
}

fn table(schema: &str, name: &str, columns: Vec<ColumnInfo>) -> TableInfo {
    TableInfo {
        schema: schema.into(),
        name: name.into(),
        kind: ObjectKind::Table,
        columns,
        foreign_keys: Vec::new(),
        privileges: TablePrivileges::all(),
        estimated_rows: None,
    }
}

fn fk(
    name: &str,
    src: (&str, &str),
    src_cols: &[&str],
    dst: (&str, &str),
    dst_cols: &[&str],
) -> ForeignKeyInfo {
    ForeignKeyInfo {
        name: name.into(),
        source_schema: src.0.into(),
        source_table: src.1.into(),
        source_columns: src_cols.iter().map(|s| s.to_string()).collect(),
        target_schema: dst.0.into(),
        target_table: dst.1.into(),
        target_columns: dst_cols.iter().map(|s| s.to_string()).collect(),
    }
}

/// public: users, orders(→users, →billing.accounts, →ghost_tbl), employees(→self),
/// order_items(composite → orders), user_profiles (1:1 → users), audit_log (isolated),
/// active_users (view). billing: accounts.
fn sample_cache() -> SchemaCache {
    let mut cache = SchemaCache::new();
    cache.upsert_table(table(
        "public",
        "users",
        vec![
            column("id", "bigint", true, false, 1),
            column("email", "text", false, false, 2),
        ],
    ));
    let mut orders = table(
        "public",
        "orders",
        vec![
            column("id", "bigint", true, false, 1),
            column("rev", "int", true, false, 2),
            column("user_id", "bigint", false, true, 3),
            column("account_id", "bigint", false, false, 4),
            column("ghost_id", "bigint", false, true, 5),
        ],
    );
    orders.estimated_rows = Some(12_345);
    orders.foreign_keys = vec![
        fk(
            "orders_user_fk",
            ("public", "orders"),
            &["user_id"],
            ("public", "users"),
            &["id"],
        ),
        fk(
            "orders_account_fk",
            ("public", "orders"),
            &["account_id"],
            ("billing", "accounts"),
            &["id"],
        ),
        fk(
            "orders_ghost_fk",
            ("public", "orders"),
            &["ghost_id"],
            ("public", "ghost_tbl"),
            &["gid"],
        ),
    ];
    cache.upsert_table(orders);
    let mut items = table(
        "public",
        "order_items",
        vec![
            column("order_id", "bigint", true, false, 1),
            column("order_rev", "int", true, false, 2),
            column("line_no", "int", true, false, 3),
        ],
    );
    items.foreign_keys = vec![fk(
        "items_order_fk",
        ("public", "order_items"),
        &["order_id", "order_rev"],
        ("public", "orders"),
        &["id", "rev"],
    )];
    cache.upsert_table(items);
    let mut employees = table(
        "public",
        "employees",
        vec![
            column("id", "int", true, false, 1),
            column("manager_id", "int", false, true, 2),
        ],
    );
    employees.foreign_keys = vec![fk(
        "employees_manager_fk",
        ("public", "employees"),
        &["manager_id"],
        ("public", "employees"),
        &["id"],
    )];
    cache.upsert_table(employees);
    let mut profiles = table(
        "public",
        "user_profiles",
        vec![
            column("user_id", "bigint", true, false, 1),
            column("bio", "text", false, true, 2),
        ],
    );
    profiles.foreign_keys = vec![fk(
        "profiles_user_fk",
        ("public", "user_profiles"),
        &["user_id"],
        ("public", "users"),
        &["id"],
    )];
    cache.upsert_table(profiles);
    cache.upsert_table(table(
        "public",
        "audit_log",
        vec![column("id", "bigint", true, false, 1)],
    ));
    let mut view = table(
        "public",
        "active_users",
        vec![column("id", "bigint", false, true, 1)],
    );
    view.kind = ObjectKind::View;
    cache.upsert_table(view);
    cache.upsert_table(table(
        "billing",
        "accounts",
        vec![
            column("id", "bigint", true, false, 1),
            column("balance", "numeric", false, false, 2),
        ],
    ));
    cache
}

fn node_index(out: &ErBuildOutput, id: &str) -> usize {
    out.graph
        .index_of(id)
        .unwrap_or_else(|| panic!("node {id} missing"))
}

fn edge_named<'a>(out: &'a ErBuildOutput, name: &str) -> &'a ui_kit::er_canvas::ErEdge {
    out.graph
        .edges
        .iter()
        .find(|e| e.name.as_ref() == name)
        .unwrap_or_else(|| panic!("edge {name} missing"))
}

#[test]
fn maps_tables_columns_and_flags() {
    let cache = sample_cache();
    let out = build_er_graph(&cache, "public", &ErBuildOptions::default());
    // 6 tables (view excluded) + 2 ghosts (billing.accounts, ghost_tbl).
    assert_eq!(out.stats.schema_tables, 6);
    assert_eq!(out.stats.shown_tables, 6);
    assert_eq!(out.stats.ghost_tables, 2);
    assert_eq!(out.stats.relations, 6);
    assert_eq!(out.graph.nodes.len(), out.refs.len());
    // Sorted by name, deterministic.
    let titles: Vec<&str> = out.graph.nodes[..6]
        .iter()
        .map(|n| n.title.as_ref())
        .collect();
    assert_eq!(
        titles,
        [
            "audit_log",
            "employees",
            "order_items",
            "orders",
            "user_profiles",
            "users"
        ]
    );
    assert_eq!(
        out,
        build_er_graph(&cache, "public", &ErBuildOptions::default())
    );

    let orders = &out.graph.nodes[node_index(&out, "public.orders")];
    assert_eq!(
        orders.subtitle.as_ref().map(|s| s.as_ref()),
        Some("~12.3k rows")
    );
    let uid = orders
        .columns
        .iter()
        .find(|c| c.name.as_ref() == "user_id")
        .unwrap();
    assert!(uid.is_foreign_key && uid.nullable && !uid.is_primary_key);
    let id = &orders.columns[0];
    assert!(id.is_primary_key && !id.is_foreign_key && !id.nullable);
    assert_eq!(id.data_type.as_ref(), "bigint");

    let e = edge_named(&out, "orders_user_fk");
    assert_eq!(e.source, node_index(&out, "public.orders"));
    assert_eq!(e.target, node_index(&out, "public.users"));
    assert_eq!(e.source_columns, vec![2]);
    assert_eq!(e.target_columns, vec![0]);
    assert_eq!(e.cardinality, ErCardinality::ManyToOne);
    assert!(e.optional);
}

#[test]
fn self_reference_becomes_loop_edge() {
    let out = build_er_graph(&sample_cache(), "public", &ErBuildOptions::default());
    let e = edge_named(&out, "employees_manager_fk");
    assert!(e.is_self_loop());
    assert_eq!(e.source, node_index(&out, "public.employees"));
    assert_eq!(
        (e.source_columns.clone(), e.target_columns.clone()),
        (vec![1], vec![0])
    );
}

#[test]
fn composite_fk_is_one_edge_with_all_columns() {
    let out = build_er_graph(&sample_cache(), "public", &ErBuildOptions::default());
    let e = edge_named(&out, "items_order_fk");
    assert_eq!(e.source_columns, vec![0, 1]);
    assert_eq!(e.target_columns, vec![0, 1]);
    assert!(!e.optional);
    // (order_id, order_rev) ≠ full PK (order_id, order_rev, line_no) → many-to-one.
    assert_eq!(e.cardinality, ErCardinality::ManyToOne);
    // FK columns equal to the whole PK → one-to-one.
    assert_eq!(
        edge_named(&out, "profiles_user_fk").cardinality,
        ErCardinality::OneToOne
    );
}

#[test]
fn cross_schema_target_becomes_external_ghost_with_cached_columns() {
    let out = build_er_graph(&sample_cache(), "public", &ErBuildOptions::default());
    let gi = node_index(&out, "billing.accounts");
    let ghost = &out.graph.nodes[gi];
    assert_eq!(ghost.kind, ErNodeKind::External);
    assert_eq!(ghost.subtitle.as_ref().map(|s| s.as_ref()), Some("billing"));
    assert_eq!(ghost.columns.len(), 2, "columns from the loaded schema");
    assert_eq!(out.refs[gi].schema, "billing");
    let e = edge_named(&out, "orders_account_fk");
    assert_eq!((e.target, e.target_columns.clone()), (gi, vec![0]));

    // Not loaded cross-schema target: synthesized from FK columns.
    let mut cache = sample_cache();
    cache.remove_table("billing", "accounts");
    let out = build_er_graph(&cache, "public", &ErBuildOptions::default());
    let ghost = &out.graph.nodes[node_index(&out, "billing.accounts")];
    assert_eq!(ghost.kind, ErNodeKind::External);
    assert_eq!(ghost.columns.len(), 1);
    assert!(ghost.columns[0].is_primary_key);
}

#[test]
fn missing_same_schema_target_becomes_missing_ghost() {
    let out = build_er_graph(&sample_cache(), "public", &ErBuildOptions::default());
    let gi = node_index(&out, "public.ghost_tbl");
    let ghost = &out.graph.nodes[gi];
    assert_eq!(ghost.kind, ErNodeKind::Missing);
    assert_eq!(
        ghost.subtitle.as_ref().map(|s| s.as_ref()),
        Some("not loaded")
    );
    assert_eq!(ghost.columns[0].name.as_ref(), "gid");
    let e = edge_named(&out, "orders_ghost_fk");
    assert_eq!((e.target, e.target_columns.clone()), (gi, vec![0]));
    // Ghosts are reused, not duplicated, when referenced twice.
    let ghosts = out.graph.nodes.iter().filter(|n| n.kind.is_ghost()).count();
    assert_eq!(ghosts, 2);
}

#[test]
fn filter_views_and_focus_options() {
    let cache = sample_cache();
    let out = build_er_graph(
        &cache,
        "public",
        &ErBuildOptions {
            table_filter: "ORDER".into(),
            ..Default::default()
        },
    );
    assert_eq!(out.stats.shown_tables, 2, "orders + order_items");
    // orders→users dropped (filtered out, still in cache); ghosts kept.
    assert!(
        out.graph
            .edges
            .iter()
            .all(|e| e.name.as_ref() != "orders_user_fk")
    );
    assert!(out.graph.index_of("public.users").is_none());
    assert!(out.graph.index_of("billing.accounts").is_some());

    let out = build_er_graph(
        &cache,
        "public",
        &ErBuildOptions {
            include_views: true,
            ..Default::default()
        },
    );
    assert_eq!(out.stats.schema_tables, 7);
    let v = &out.graph.nodes[node_index(&out, "public.active_users")];
    assert_eq!(v.kind, ErNodeKind::View);

    // Focus on users: users + orders (incoming) + user_profiles (incoming).
    let out = build_er_graph(
        &cache,
        "public",
        &ErBuildOptions {
            table_filter: "zzz".into(), // ignored while focused
            focus_table: Some("USERS".into()),
            ..Default::default()
        },
    );
    let mut shown: Vec<&str> = out.graph.nodes[..out.stats.shown_tables]
        .iter()
        .map(|n| n.title.as_ref())
        .collect();
    shown.sort_unstable();
    assert_eq!(shown, ["orders", "user_profiles", "users"]);

    // Unknown focus table disables focus.
    let out = build_er_graph(
        &cache,
        "public",
        &ErBuildOptions {
            focus_table: Some("nope".into()),
            ..Default::default()
        },
    );
    assert_eq!(out.stats.shown_tables, 6);
}

#[test]
fn empty_and_unknown_schema_build_empty_graphs() {
    let out = build_er_graph(&sample_cache(), "nope", &ErBuildOptions::default());
    assert!(out.graph.is_empty());
    assert_eq!(out.stats, ErGraphStats::default());
}

// ------------------------------------------------------------- view state

fn canvas_with_viewport() -> ErCanvasState {
    let mut c = ErCanvasState::new();
    c.set_viewport(ErRect::new(0.0, 0.0, 1200.0, 800.0));
    c
}

#[test]
fn view_notices_follow_load_state_filter_and_focus() {
    let cache = sample_cache();
    let mut canvas = canvas_with_viewport();
    let mut view = ErViewState::new("public");
    assert_eq!(view.notice(), Some(ErNotice::TablesNotLoaded));
    assert!(ErNotice::TablesNotLoaded.blocks_canvas());

    view.rebuild(&cache, true, &mut canvas);
    assert_eq!(view.notice(), None);
    assert_eq!(canvas.graph().nodes.len(), 8);
    assert_eq!(view.zoom_percent, canvas.zoom_percent());

    view.filter_insert("zz\u{7}z");
    assert_eq!(view.table_filter, "zzz");
    apply_er_filter_change(&mut view, &mut canvas, &cache);
    assert_eq!(view.notice(), Some(ErNotice::NoFilterMatches));
    assert!(view.filter_backspace());
    let fx = apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::ClearFilter);
    assert_eq!(fx, ErViewEffect::None);
    assert_eq!(canvas.graph().nodes.len(), 8);

    let mut empty = ErViewState::new("empty");
    empty.rebuild(&cache, true, &mut canvas);
    assert_eq!(empty.notice(), Some(ErNotice::EmptySchema));
}

#[test]
fn only_related_uses_selection_and_waits_for_one() {
    let cache = sample_cache();
    let mut canvas = canvas_with_viewport();
    let mut view = ErViewState::new("public");
    view.rebuild(&cache, true, &mut canvas);

    // Toggle without a selection: waits for one.
    apply_er_view_action(
        &mut view,
        &mut canvas,
        &cache,
        &ErViewAction::ToggleOnlyRelated,
    );
    assert!(view.only_related);
    assert_eq!(view.notice(), Some(ErNotice::SelectTableToFocus));
    assert!(!ErNotice::SelectTableToFocus.blocks_canvas());
    assert_eq!(canvas.graph().nodes.len(), 8);

    // Selecting a table on the canvas focuses it.
    canvas.select_by_id("public.users");
    let sel = ErViewAction::Canvas(ErCanvasAction::Select(Some("public.users".into())));
    apply_er_view_action(&mut view, &mut canvas, &cache, &sel);
    assert_eq!(view.focus_table.as_deref(), Some("users"));
    // users + orders + user_profiles, plus the two ghosts orders references.
    assert_eq!(view.stats.shown_tables, 3);
    assert_eq!(canvas.graph().nodes.len(), 5);
    assert_eq!(
        canvas.selected_id().as_ref().map(|s| s.as_ref()),
        Some("public.users")
    );
    assert_eq!(view.notice(), None);

    // Toggle off restores the full schema and keeps the selection.
    apply_er_view_action(
        &mut view,
        &mut canvas,
        &cache,
        &ErViewAction::ToggleOnlyRelated,
    );
    assert!(!view.only_related && view.focus_table.is_none());
    assert_eq!(canvas.graph().nodes.len(), 8);
    assert_eq!(
        view.selected.as_ref().map(|s| s.as_ref()),
        Some("public.users")
    );

    // Toggle on with a selection focuses immediately.
    apply_er_view_action(
        &mut view,
        &mut canvas,
        &cache,
        &ErViewAction::ToggleOnlyRelated,
    );
    assert_eq!(view.stats.shown_tables, 3);
}

#[test]
fn actions_map_to_effects_and_zoom_sync() {
    let cache = sample_cache();
    let mut canvas = canvas_with_viewport();
    let mut view = ErViewState::new("public");
    assert_eq!(
        apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::LoadTables),
        ErViewEffect::LoadTables {
            schema: "public".into()
        }
    );
    view.rebuild(&cache, true, &mut canvas);
    assert_eq!(
        apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::FocusFilter),
        ErViewEffect::FocusFilter
    );
    let open = ErViewAction::Canvas(ErCanvasAction::Activate("billing.accounts".into()));
    assert_eq!(
        apply_er_view_action(&mut view, &mut canvas, &cache, &open),
        ErViewEffect::OpenTable {
            schema: "billing".into(),
            table: "accounts".into()
        }
    );
    let missing = ErViewAction::Canvas(ErCanvasAction::Activate("public.ghost_tbl".into()));
    assert_eq!(
        apply_er_view_action(&mut view, &mut canvas, &cache, &missing),
        ErViewEffect::None
    );

    apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::ZoomReset);
    assert_eq!(view.zoom_percent, 100);
    apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::ZoomIn);
    assert_eq!(view.zoom_percent, 120);
    apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::ZoomOut);
    assert_eq!(view.zoom_percent, 100);
    apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::FitToView);
    assert_eq!(view.zoom_percent, canvas.zoom_percent());

    apply_er_view_action(&mut view, &mut canvas, &cache, &ErViewAction::ToggleViews);
    assert!(view.include_views);
    assert_eq!(canvas.graph().nodes.len(), 9);

    view.set_schema("billing");
    assert!(view.include_views && view.table_filter.is_empty() && view.selected.is_none());
}
