use std::time::{Duration, Instant};

use super::*;

fn col(name: &str, ty: &str) -> ErColumn {
    ErColumn::new(name.to_string(), ty.to_string())
}

fn node(id: &str, cols: usize) -> ErNode {
    let mut n = ErNode::new(id.to_string(), id.to_string());
    n.columns = (0..cols)
        .map(|i| {
            let mut c = col(&format!("col_{i}"), "bigint");
            c.is_primary_key = i == 0;
            c
        })
        .collect();
    n
}

fn edge(source: usize, target: usize) -> ErEdge {
    ErEdge {
        name: format!("fk_{source}_{target}").into(),
        source,
        source_columns: vec![1],
        target,
        target_columns: vec![0],
        cardinality: ErCardinality::ManyToOne,
        optional: false,
    }
}

/// Deterministic synthetic schema: hubs, chains, cycles, self loops and isolated tables.
fn synthetic(n: usize) -> ErGraph {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut g = ErGraph::new();
    for i in 0..n {
        let cols = 3 + (rnd() % 14) as usize;
        g.nodes.push(node(&format!("tbl_{i:05}"), cols));
    }
    for i in 1..n {
        let r = rnd() % 100;
        if r < 15 {
            continue; // isolated-ish
        }
        let fan = 1 + (rnd() % 3) as usize;
        for _ in 0..fan {
            let target = if r < 40 {
                (rnd() % 8) as usize % i // hub tables
            } else {
                (rnd() as usize) % i
            };
            g.edges.push(edge(i, target));
        }
        if r > 97 {
            g.edges.push(edge(i, i)); // self reference
        }
    }
    g
}

fn assert_no_overlaps(rects: &[ErRect]) {
    // Sweep on x to keep this O(n log n + k) for large graphs.
    let mut order: Vec<usize> = (0..rects.len()).collect();
    order.sort_by(|&a, &b| rects[a].x.total_cmp(&rects[b].x));
    for (k, &i) in order.iter().enumerate() {
        for &j in &order[k + 1..] {
            if rects[j].x >= rects[i].right() {
                break;
            }
            assert!(
                !rects[i].overlaps(&rects[j]),
                "nodes {i} and {j} overlap: {:?} vs {:?}",
                rects[i],
                rects[j]
            );
        }
    }
}

fn viewport() -> ErRect {
    ErRect::new(100.0, 50.0, 800.0, 600.0)
}

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

// ------------------------------------------------------------------ model

#[test]
fn node_size_grows_with_columns_and_caps_rows() {
    let small = node("a", 2);
    let big = node("b", 10);
    let huge = node("c", 200);
    assert!(small.size().1 < big.size().1);
    assert_eq!(huge.column_row_count(), NODE_MAX_COLUMN_ROWS);
    assert_eq!(huge.hidden_column_count(), 200 - NODE_MAX_COLUMN_ROWS);
    assert_eq!(huge.total_row_count(), NODE_MAX_COLUMN_ROWS + 1);
    let expected_h =
        NODE_HEADER_HEIGHT + (NODE_MAX_COLUMN_ROWS + 1) as f32 * NODE_ROW_HEIGHT + NODE_PAD_BOTTOM;
    assert_eq!(huge.size().1, expected_h);
    assert_eq!(huge.row_for_column(150), NODE_MAX_COLUMN_ROWS);

    let mut wide = node("x", 1);
    wide.title = "a".repeat(200).into();
    assert_eq!(wide.size().0, NODE_MAX_WIDTH);
    assert_eq!(node("y", 0).size(), (NODE_MIN_WIDTH, NODE_HEADER_HEIGHT));
}

#[test]
fn sanitize_drops_dangling_edges_and_columns() {
    let mut g = ErGraph::new();
    g.nodes.push(node("a", 2));
    g.nodes.push(node("b", 1));
    let mut e = edge(0, 1);
    e.source_columns = vec![1, 9];
    e.target_columns = vec![0, 4];
    g.edges.push(e);
    g.edges.push(edge(0, 7));
    g.sanitize();
    assert_eq!(g.edges.len(), 1);
    assert_eq!(g.edges[0].source_columns, vec![1]);
    assert_eq!(g.edges[0].target_columns, vec![0]);
}

// ----------------------------------------------------------------- layout

#[test]
fn layout_is_deterministic() {
    let g = synthetic(300);
    let a = auto_layout(&g);
    let b = auto_layout(&g.clone());
    assert_eq!(a, b);
    assert_eq!(a.len(), g.nodes.len());
}

#[test]
fn layout_has_no_overlaps_small_and_large() {
    let mut g = ErGraph::new();
    for i in 0..6 {
        g.nodes.push(node(&format!("t{i}"), 2 + i));
    }
    g.edges.extend([
        edge(1, 0),
        edge(2, 0),
        edge(3, 2),
        edge(3, 3),
        edge(4, 5),
        edge(5, 4),
    ]);
    let rects = auto_layout(&g);
    assert_no_overlaps(&rects);
    for (r, n) in rects.iter().zip(&g.nodes) {
        assert_eq!((r.w, r.h), n.size());
        assert!(r.x >= 0.0 && r.y >= 0.0);
    }

    let big = synthetic(2_000);
    assert_no_overlaps(&auto_layout(&big));
}

#[test]
fn layout_layers_children_right_of_hub_and_groups_isolated() {
    let mut g = ErGraph::new();
    for i in 0..8 {
        g.nodes.push(node(&format!("t{i}"), 3));
    }
    // 0 is a hub referenced by 1..=4; 5..=7 isolated.
    g.edges
        .extend([edge(1, 0), edge(2, 0), edge(3, 0), edge(4, 0)]);
    let rects = auto_layout(&g);
    for child in 1..=4 {
        assert!(
            rects[child].x > rects[0].right(),
            "child {child} right of hub"
        );
    }
    let iso = ErRect::bounding(rects[5..=7].iter()).unwrap();
    for r in &rects[0..=4] {
        assert!(!iso.overlaps(r), "isolated group is its own block");
    }
}

#[test]
fn layout_of_empty_graph_is_empty() {
    assert!(auto_layout(&ErGraph::new()).is_empty());
}

#[test]
fn hub_with_many_children_wraps_into_sub_columns() {
    let mut g = ErGraph::new();
    g.nodes.push(node("hub", 3));
    for i in 1..=400 {
        g.nodes.push(node(&format!("c{i}"), 4));
        g.edges.push(edge(i, 0));
    }
    let rects = auto_layout(&g);
    let bounds = ErRect::bounding(rects.iter()).unwrap();
    // Without wrapping this would be ~400 * 140 = 56k units tall.
    assert!(bounds.h < bounds.w * 4.0, "aspect stays sane: {bounds:?}");
    assert_no_overlaps(&rects);
}

// ------------------------------------------------------------- transforms

fn state_with(g: ErGraph) -> ErCanvasState {
    let mut s = ErCanvasState::with_graph(g);
    s.set_viewport(viewport());
    s
}

#[test]
fn screen_world_round_trip() {
    let mut s = state_with(synthetic(20));
    s.set_zoom_at(ErPoint::new(300.0, 200.0), 1.7);
    s.set_pan(ErPoint::new(-123.0, 45.5));
    for p in [
        ErPoint::new(100.0, 50.0),
        ErPoint::new(512.3, 77.7),
        ErPoint::new(-40.0, 900.0),
    ] {
        let back = s.world_to_screen(s.screen_to_world(p));
        assert!(approx(back.x, p.x, 1e-3) && approx(back.y, p.y, 1e-3));
    }
    // Viewport origin maps to world (-pan / zoom).
    let w = s.screen_to_world(viewport().origin());
    assert!(approx(w.x, 123.0 / 1.7, 1e-3) && approx(w.y, -45.5 / 1.7, 1e-3));
}

#[test]
fn zoom_at_cursor_keeps_point_fixed_and_clamps() {
    let mut s = state_with(synthetic(20));
    let cursor = ErPoint::new(640.0, 333.0);
    for factor in [1.2, 1.2, 0.5, 3.0, 0.9] {
        let before = s.screen_to_world(cursor);
        s.zoom_at(cursor, factor);
        let after = s.screen_to_world(cursor);
        assert!(approx(before.x, after.x, 1e-2) && approx(before.y, after.y, 1e-2));
    }
    for _ in 0..100 {
        s.zoom_at(cursor, 2.0);
    }
    assert_eq!(s.zoom(), ER_MAX_ZOOM);
    assert!(!s.zoom_at(cursor, 2.0), "no-op at the clamp");
    for _ in 0..100 {
        s.zoom_at(cursor, 0.5);
    }
    assert_eq!(s.zoom(), ER_MIN_ZOOM);
    assert!(!s.zoom_at(cursor, f32::NAN));
    assert!(!s.zoom_at(cursor, 0.0));
    assert!(s.reset_zoom());
    assert_eq!(s.zoom_percent(), 100);
}

#[test]
fn fit_to_view_contains_and_centers_content() {
    let mut s = ErCanvasState::with_graph(synthetic(40));
    // Fit is pending until a viewport is known.
    assert!(!s.fit_to_view());
    s.set_viewport(viewport());
    let content = s.content_bounds().unwrap();
    let on_screen = s.world_rect_to_screen(&content);
    let vp = viewport();
    assert!(on_screen.x >= vp.x + ER_FIT_PADDING - 0.5);
    assert!(on_screen.y >= vp.y + ER_FIT_PADDING - 0.5);
    assert!(on_screen.right() <= vp.right() - ER_FIT_PADDING + 0.5);
    assert!(on_screen.bottom() <= vp.bottom() - ER_FIT_PADDING + 0.5);
    let c = on_screen.center();
    assert!(approx(c.x, vp.center().x, 0.5) && approx(c.y, vp.center().y, 0.5));

    // Small graphs are not blown up beyond 100%.
    let mut tiny = ErGraph::new();
    tiny.nodes.push(node("only", 2));
    let s = state_with(tiny);
    assert_eq!(s.zoom(), ER_FIT_MAX_ZOOM);
    let r = s.world_rect_to_screen(&s.node_rects()[0]);
    assert!(approx(r.center().x, vp.center().x, 0.5));

    // Huge graphs clamp to the minimum zoom but stay centered.
    let s = state_with(synthetic(2_000));
    let content = s.world_rect_to_screen(&s.content_bounds().unwrap());
    assert!(s.zoom() >= ER_MIN_ZOOM);
    assert!(approx(content.center().x, vp.center().x, 0.5));
    assert!(approx(content.center().y, vp.center().y, 0.5));
}

#[test]
fn lod_thresholds() {
    assert_eq!(ErLod::for_zoom(0.1), ErLod::Boxes);
    assert_eq!(ErLod::for_zoom(ErLod::TITLES_MIN_ZOOM), ErLod::Titles);
    assert_eq!(ErLod::for_zoom(0.5), ErLod::Titles);
    assert_eq!(ErLod::for_zoom(ErLod::FULL_MIN_ZOOM), ErLod::Full);
    assert_eq!(ErLod::for_zoom(4.0), ErLod::Full);
}

// ------------------------------------------------------------- hit-testing

fn two_node_state() -> ErCanvasState {
    let mut g = ErGraph::new();
    g.nodes.push(node("a", 4));
    g.nodes.push(node("b", 2));
    g.edges.push(edge(1, 0));
    let mut s = ErCanvasState::new();
    s.set_viewport(viewport());
    s.set_graph_with_rects(
        g,
        vec![
            ErRect::new(0.0, 0.0, 200.0, 150.0),
            ErRect::new(300.0, 0.0, 200.0, 100.0),
        ],
    );
    s.set_zoom_at(viewport().origin(), 1.0);
    s.set_pan(ErPoint::new(10.0, 10.0));
    s
}

#[test]
fn hit_test_nodes_rows_header_and_background() {
    let s = two_node_state();
    let at = |wx: f32, wy: f32| s.world_to_screen(ErPoint::new(wx, wy));
    assert_eq!(
        s.hit_test(at(50.0, 10.0)),
        Some(ErHit { node: 0, row: None })
    );
    let row2_y = NODE_HEADER_HEIGHT + NODE_ROW_HEIGHT * 2.5;
    assert_eq!(
        s.hit_test(at(50.0, row2_y)),
        Some(ErHit {
            node: 0,
            row: Some(2)
        })
    );
    assert_eq!(s.hit_test(at(350.0, 20.0)).map(|h| h.node), Some(1));
    assert_eq!(s.hit_test(at(250.0, 20.0)), None, "gap between nodes");
    // Outside the viewport never hits, even over a node in world space.
    let mut s2 = two_node_state();
    s2.set_pan(ErPoint::new(-150.0, 0.0));
    let outside = ErPoint::new(viewport().x - 5.0, viewport().y + 20.0);
    assert_eq!(s2.hit_test(outside), None);
}

#[test]
fn hit_test_prefers_selected_node_on_top() {
    let mut s = two_node_state();
    // Move node 1 over node 0, then select node 0: it paints last and wins.
    s.begin_drag(s.world_to_screen(ErPoint::new(310.0, 10.0)));
    s.drag_to(s.world_to_screen(ErPoint::new(60.0, 10.0)));
    s.end_drag();
    let p = s.world_to_screen(ErPoint::new(100.0, 20.0));
    assert_eq!(s.hit_test(p).map(|h| h.node), Some(1), "later node on top");
    s.select(Some(0));
    assert_eq!(s.hit_test(p).map(|h| h.node), Some(0));
    assert_eq!(s.paint_order().last(), Some(0));
}

// ----------------------------------------------------------------- culling

#[test]
fn culling_matches_brute_force_and_keeps_crossing_edges() {
    let mut s = state_with(synthetic(800));
    s.set_zoom_at(viewport().center(), 1.0);
    let content = s.content_bounds().unwrap();
    s.center_on_world(content.center());
    let view = s.visible_world_rect().inflate(ER_CULL_MARGIN);
    let mut expected: Vec<usize> = (0..s.node_rects().len())
        .filter(|&i| s.node_rects()[i].intersects(&view))
        .collect();
    let mut got = s.visible_nodes();
    got.sort_unstable();
    expected.sort_unstable();
    assert_eq!(got, expected);
    assert!(got.len() < 800, "culling actually culls at 100%");

    // Edge whose endpoints are both off-screen but passes through the viewport.
    let mut g = ErGraph::new();
    g.nodes.push(node("left", 2));
    g.nodes.push(node("right", 2));
    g.edges.push(edge(0, 1));
    let mut s = ErCanvasState::new();
    s.set_viewport(viewport());
    s.set_graph_with_rects(
        g,
        vec![
            ErRect::new(-5000.0, 0.0, 200.0, 80.0),
            ErRect::new(5000.0, 0.0, 200.0, 80.0),
        ],
    );
    s.set_zoom_at(viewport().center(), 1.0);
    s.center_on_world(ErPoint::new(0.0, 40.0));
    assert!(s.visible_nodes().is_empty());
    assert_eq!(s.visible_edges(), vec![0]);
    // Fully off-screen edge is culled.
    s.center_on_world(ErPoint::new(0.0, 4000.0));
    assert!(s.visible_edges().is_empty());
}

// --------------------------------------------------------- drag & select

#[test]
fn pan_drag_respects_threshold_and_moves_pan() {
    let mut s = two_node_state();
    let start = s.world_to_screen(ErPoint::new(250.0, 300.0)); // empty canvas
    assert_eq!(s.begin_drag(start), None);
    let pan0 = s.pan();
    assert!(
        !s.drag_to(start.plus(ErPoint::new(1.0, 1.0))),
        "below threshold"
    );
    assert_eq!(s.pan(), pan0);
    assert!(s.drag_to(start.plus(ErPoint::new(40.0, -25.0))));
    assert_eq!(s.pan(), pan0.plus(ErPoint::new(40.0, -25.0)));
    let d = s.end_drag().unwrap();
    assert!(d.moved());
    assert!(s.drag.is_none());
}

#[test]
fn node_drag_moves_in_world_units() {
    let mut s = two_node_state();
    s.set_zoom_at(viewport().origin(), 2.0);
    let r0 = s.node_rects()[0];
    let grab = s.world_to_screen(r0.center());
    let hit = s.begin_drag(grab).unwrap();
    assert_eq!(hit.node, 0);
    s.drag_to(grab.plus(ErPoint::new(100.0, 50.0)));
    let r1 = s.node_rects()[0];
    assert!(approx(r1.x - r0.x, 50.0, 1e-3) && approx(r1.y - r0.y, 25.0, 1e-3));
    assert!(matches!(
        s.end_drag(),
        Some(ErDrag::Node { moved: true, .. })
    ));
}

#[test]
fn selection_marks_related_nodes_and_edges_and_survives_set_graph() {
    let mut g = ErGraph::new();
    for i in 0..4 {
        g.nodes.push(node(&format!("t{i}"), 3));
    }
    g.edges.extend([edge(1, 0), edge(2, 1), edge(3, 3)]);
    let mut s = state_with(g.clone());
    assert!(
        (0..4).all(|i| s.is_related(i)),
        "nothing dimmed without selection"
    );
    assert!(s.select(Some(1)));
    assert!(!s.select(Some(1)));
    assert!(s.is_related(0) && s.is_related(1) && s.is_related(2));
    assert!(!s.is_related(3));
    assert!(s.is_edge_highlighted(&s.graph().edges[0]));
    assert!(!s.is_edge_highlighted(&s.graph().edges[2]));
    assert_eq!(s.incident_edges(1), &[0, 1]);
    assert_eq!(s.incident_edges(3), &[2]);

    // Rebuilding the graph keeps selection by id (index may change).
    g.nodes.swap(0, 1);
    s.set_graph(g);
    assert_eq!(s.selected_id().as_ref().map(|id| id.as_ref()), Some("t1"));
    assert_eq!(s.selected(), Some(0));
    assert!(s.select_by_id("missing") && s.selected().is_none());
    assert!(!s.select(Some(99)));
}

#[test]
fn edge_routes_pick_sides_and_self_loops_bulge_right() {
    let a = ErRect::new(0.0, 0.0, 100.0, 100.0);
    let b = ErRect::new(400.0, 0.0, 100.0, 100.0);
    let r = route_edge(&a, 40.0, &b, 60.0);
    assert_eq!((r.start_side, r.end_side), (ErSide::Right, ErSide::Left));
    assert_eq!((r.start.x, r.end.x), (100.0, 400.0));
    let r = route_edge(&b, 40.0, &a, 60.0);
    assert_eq!((r.start_side, r.end_side), (ErSide::Left, ErSide::Right));
    let r = route_edge(&a, 40.0, &a, 70.0);
    assert_eq!((r.start_side, r.end_side), (ErSide::Right, ErSide::Right));
    assert!(r.c1.x > a.right() && r.c2.x > a.right());

    // Anchors follow FK / PK column rows; unknown columns fall back to the header.
    let n = node("t", 5);
    assert_eq!(anchor_y(&n, &a, &[2]), ErNode::row_center_y(&a, 2));
    assert_eq!(anchor_y(&n, &a, &[]), NODE_HEADER_HEIGHT * 0.5);
}

// -------------------------------------------------------------------- perf

/// Perf budget (documented for the Phase 7 DoD "render ER diagram tetap halus"):
/// * release: layout of 2,000 tables (≈3,500 FKs) < 50 ms; one frame of culling
///   (visible nodes + edges + routes) at fit-to-view < 2 ms and at 100% < 0.5 ms.
/// * debug builds are ~10–30x slower, so budgets are scaled ×25 there.
#[test]
fn perf_layout_and_culling_2000_tables() {
    let scale = if cfg!(debug_assertions) { 25 } else { 1 };
    let g = synthetic(2_000);
    let edges = g.edges.len();

    let t0 = Instant::now();
    let mut s = ErCanvasState::with_graph(g);
    let layout = t0.elapsed();
    s.set_viewport(ErRect::new(0.0, 0.0, 1920.0, 1080.0));

    let frame = |s: &ErCanvasState| {
        let t = Instant::now();
        let nodes = s.visible_nodes();
        let vis_edges = s.visible_edges();
        let routes = vis_edges.iter().filter_map(|&e| s.edge_route(e)).count();
        (t.elapsed(), nodes.len(), routes)
    };
    let frames = 30;
    let fit_lod = s.lod();
    let fit_zoom = s.zoom_percent();
    let mut fit_total = Duration::ZERO;
    let (mut fit_nodes, mut fit_edges) = (0, 0);
    for _ in 0..frames {
        let (d, n, e) = frame(&s);
        fit_total += d;
        (fit_nodes, fit_edges) = (n, e);
    }
    s.reset_zoom();
    let mut full_total = Duration::ZERO;
    let mut full_nodes = 0;
    for i in 0..frames {
        s.pan_by(7.0 * i as f32, 3.0);
        let (d, n, _) = frame(&s);
        full_total += d;
        full_nodes = n;
    }
    let fit_avg = fit_total / frames;
    let full_avg = full_total / frames;
    eprintln!(
        "ER perf: 2000 tables / {edges} FKs — layout {layout:?}; fit frame {fit_avg:?} \
         ({fit_nodes} nodes, {fit_edges} edges, zoom {fit_zoom}% {fit_lod:?}); \
         100% frame {full_avg:?} ({full_nodes} nodes)"
    );
    assert!(
        layout < Duration::from_millis(50 * scale),
        "layout {layout:?}"
    );
    assert!(
        fit_avg < Duration::from_millis(2 * scale),
        "fit frame {fit_avg:?}"
    );
    assert!(
        full_avg < Duration::from_micros(500 * scale),
        "100% frame {full_avg:?}"
    );
    assert!(full_nodes < fit_nodes);
}
