//! Pure ER canvas state: viewport transform, zoom, selection, drag, hit-testing,
//! culling and edge routing. No GPUI window access, fully unit-testable.

use std::rc::Rc;

use gpui::SharedString;

use super::geometry::{ErPoint, ErRect};
use super::graph::{ErEdge, ErGraph, ErNode};
use super::layout::auto_layout;

/// Minimum zoom factor.
pub const ER_MIN_ZOOM: f32 = 0.1;
/// Maximum zoom factor.
pub const ER_MAX_ZOOM: f32 = 4.0;
/// Multiplicative step for toolbar zoom in/out and one wheel "line".
pub const ER_ZOOM_STEP: f32 = 1.2;
/// Screen padding kept around content by [`ErCanvasState::fit_to_view`].
pub const ER_FIT_PADDING: f32 = 32.0;
/// Fit-to-view never zooms in past this factor (small graphs stay at 100%).
pub const ER_FIT_MAX_ZOOM: f32 = 1.0;
/// Mouse travel (screen px) before a press becomes a drag instead of a click.
pub const ER_DRAG_THRESHOLD: f32 = 3.0;
/// Extra world margin added around the viewport when culling.
pub const ER_CULL_MARGIN: f32 = 24.0;

/// Level of detail chosen from the zoom factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ErLod {
    /// Boxes and straight edges only (no text).
    Boxes,
    /// Boxes, header band and table titles; no column rows.
    Titles,
    /// Everything: titles, column rows, curved edges with cardinality markers.
    Full,
}

impl ErLod {
    pub const TITLES_MIN_ZOOM: f32 = 0.25;
    pub const FULL_MIN_ZOOM: f32 = 0.6;

    pub fn for_zoom(zoom: f32) -> Self {
        if zoom < Self::TITLES_MIN_ZOOM {
            ErLod::Boxes
        } else if zoom < Self::FULL_MIN_ZOOM {
            ErLod::Titles
        } else {
            ErLod::Full
        }
    }
}

/// Result of a canvas hit-test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErHit {
    pub node: usize,
    /// Display row under the cursor (`None` = header).
    pub row: Option<usize>,
}

/// Active mouse drag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ErDrag {
    Pan {
        start_screen: ErPoint,
        start_pan: ErPoint,
        moved: bool,
    },
    Node {
        node: usize,
        start_screen: ErPoint,
        start_origin: ErPoint,
        moved: bool,
    },
}

impl ErDrag {
    pub fn moved(&self) -> bool {
        match self {
            ErDrag::Pan { moved, .. } | ErDrag::Node { moved, .. } => *moved,
        }
    }
}

/// Which side of a node an edge attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErSide {
    Left,
    Right,
}

impl ErSide {
    pub fn dir(self) -> f32 {
        match self {
            ErSide::Left => -1.0,
            ErSide::Right => 1.0,
        }
    }
}

/// World-space cubic route of an edge (`start` = FK source, `end` = referenced target).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErEdgeRoute {
    pub start: ErPoint,
    pub c1: ErPoint,
    pub c2: ErPoint,
    pub end: ErPoint,
    pub start_side: ErSide,
    pub end_side: ErSide,
}

/// Horizontal stub (world units) before an edge bends.
pub const ER_EDGE_STUB: f32 = 24.0;

/// Route an edge between two node rects anchored at the given world y values.
///
/// Source exits right / target enters left when the target is to the right;
/// mirrored when it is to the left; when the boxes overlap horizontally (same
/// column, self loops) both ends attach on the right with a C-shaped curve.
pub fn route_edge(src: &ErRect, src_y: f32, dst: &ErRect, dst_y: f32) -> ErEdgeRoute {
    let (start_side, end_side) = if src.right() + ER_EDGE_STUB * 2.0 <= dst.x {
        (ErSide::Right, ErSide::Left)
    } else if dst.right() + ER_EDGE_STUB * 2.0 <= src.x {
        (ErSide::Left, ErSide::Right)
    } else {
        (ErSide::Right, ErSide::Right)
    };
    let sx = match start_side {
        ErSide::Left => src.x,
        ErSide::Right => src.right(),
    };
    let ex = match end_side {
        ErSide::Left => dst.x,
        ErSide::Right => dst.right(),
    };
    let start = ErPoint::new(sx, src_y);
    let end = ErPoint::new(ex, dst_y);
    let (c1, c2) = if start_side == end_side {
        // C-shape: bulge out past the rightmost edge of both boxes.
        let out = src.right().max(dst.right()) + ER_EDGE_STUB * 2.0 + (src_y - dst_y).abs() * 0.15;
        (ErPoint::new(out, src_y), ErPoint::new(out, dst_y))
    } else {
        let k = ((ex - sx).abs() * 0.5).max(ER_EDGE_STUB * 2.0);
        (
            ErPoint::new(sx + start_side.dir() * k, src_y),
            ErPoint::new(ex + end_side.dir() * k, dst_y),
        )
    };
    ErEdgeRoute {
        start,
        c1,
        c2,
        end,
        start_side,
        end_side,
    }
}

/// Anchor y (world) for a column list on a node: first resolvable column row,
/// else the header center.
pub fn anchor_y(node: &ErNode, rect: &ErRect, columns: &[usize]) -> f32 {
    match columns.first() {
        Some(&c) if !node.columns.is_empty() => ErNode::row_center_y(rect, node.row_for_column(c)),
        _ => rect.y + super::graph::NODE_HEADER_HEIGHT * 0.5,
    }
}

/// Canvas state owned by an `Entity<ErCanvasState>`.
///
/// Transform: `screen = viewport.origin + pan + world * zoom`.
#[derive(Debug, Clone)]
pub struct ErCanvasState {
    graph: Rc<ErGraph>,
    rects: Vec<ErRect>,
    incident: Vec<Vec<usize>>,
    related: Vec<bool>,
    zoom: f32,
    pan: ErPoint,
    viewport: ErRect,
    selected: Option<usize>,
    pub hovered: Option<usize>,
    pub drag: Option<ErDrag>,
    pending_fit: bool,
}

impl Default for ErCanvasState {
    fn default() -> Self {
        Self::new()
    }
}

impl ErCanvasState {
    pub fn new() -> Self {
        Self {
            graph: Rc::new(ErGraph::default()),
            rects: Vec::new(),
            incident: Vec::new(),
            related: Vec::new(),
            zoom: 1.0,
            pan: ErPoint::default(),
            viewport: ErRect::default(),
            selected: None,
            hovered: None,
            drag: None,
            pending_fit: false,
        }
    }

    pub fn with_graph(graph: ErGraph) -> Self {
        let mut s = Self::new();
        s.set_graph(graph);
        s
    }

    /// Replace the graph, run auto-layout, keep the selection by node id, and
    /// schedule a fit-to-view for the next frame with a known viewport.
    pub fn set_graph(&mut self, mut graph: ErGraph) {
        graph.sanitize();
        let rects = auto_layout(&graph);
        self.set_graph_with_rects(graph, rects);
    }

    /// Replace the graph with explicit world rects (e.g. restored positions).
    /// Falls back to auto-layout when `rects` does not match the node count.
    pub fn set_graph_with_rects(&mut self, mut graph: ErGraph, rects: Vec<ErRect>) {
        graph.sanitize();
        let prev_selected_id = self.selected_id();
        let rects = if rects.len() == graph.nodes.len() {
            rects
        } else {
            auto_layout(&graph)
        };
        self.incident = graph.incident_edges();
        self.graph = Rc::new(graph);
        self.rects = rects;
        self.hovered = None;
        self.drag = None;
        self.selected = prev_selected_id.and_then(|id| self.graph.index_of(id.as_ref()));
        self.recompute_related();
        self.pending_fit = true;
        if !self.viewport.is_empty() {
            self.fit_to_view();
        }
    }

    pub fn graph(&self) -> &ErGraph {
        &self.graph
    }

    /// Cheap shared handle to the graph (used by the element to paint without
    /// holding a borrow of the state entity).
    pub fn graph_rc(&self) -> Rc<ErGraph> {
        Rc::clone(&self.graph)
    }

    pub fn node_rects(&self) -> &[ErRect] {
        &self.rects
    }

    pub fn node_rect(&self, node: usize) -> Option<ErRect> {
        self.rects.get(node).copied()
    }

    /// Edge indexes touching `node`.
    pub fn incident_edges(&self, node: usize) -> &[usize] {
        self.incident.get(node).map_or(&[], Vec::as_slice)
    }

    /// Re-run auto-layout on the current graph (discarding manual moves) and refit.
    pub fn relayout(&mut self) {
        self.rects = auto_layout(&self.graph);
        self.fit_to_view();
    }

    // ---------------------------------------------------------------- viewport

    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn zoom_percent(&self) -> u32 {
        (self.zoom * 100.0).round().max(0.0) as u32
    }

    pub fn lod(&self) -> ErLod {
        ErLod::for_zoom(self.zoom)
    }

    pub fn pan(&self) -> ErPoint {
        self.pan
    }

    pub fn set_pan(&mut self, pan: ErPoint) {
        if pan.is_finite() {
            self.pan = pan;
        }
    }

    pub fn viewport(&self) -> ErRect {
        self.viewport
    }

    /// Update the viewport (window coords). Runs a scheduled fit once it is non-empty.
    pub fn set_viewport(&mut self, viewport: ErRect) {
        self.viewport = viewport;
        if self.pending_fit && !viewport.is_empty() {
            self.fit_to_view();
        }
    }

    pub fn clamp_zoom(zoom: f32) -> f32 {
        if zoom.is_finite() {
            zoom.clamp(ER_MIN_ZOOM, ER_MAX_ZOOM)
        } else {
            1.0
        }
    }

    pub fn screen_to_world(&self, screen: ErPoint) -> ErPoint {
        screen
            .minus(self.viewport.origin())
            .minus(self.pan)
            .scale(1.0 / self.zoom)
    }

    pub fn world_to_screen(&self, world: ErPoint) -> ErPoint {
        self.viewport
            .origin()
            .plus(self.pan)
            .plus(world.scale(self.zoom))
    }

    pub fn world_rect_to_screen(&self, r: &ErRect) -> ErRect {
        let o = self.world_to_screen(r.origin());
        ErRect::new(o.x, o.y, r.w * self.zoom, r.h * self.zoom)
    }

    /// World-space rect currently visible through the viewport.
    pub fn visible_world_rect(&self) -> ErRect {
        let tl = self.screen_to_world(self.viewport.origin());
        ErRect::new(
            tl.x,
            tl.y,
            self.viewport.w / self.zoom,
            self.viewport.h / self.zoom,
        )
    }

    /// Zoom by `factor` keeping the world point under `screen` fixed. Returns true if zoom changed.
    pub fn zoom_at(&mut self, screen: ErPoint, factor: f32) -> bool {
        if !factor.is_finite() || factor <= 0.0 {
            return false;
        }
        let next = Self::clamp_zoom(self.zoom * factor);
        self.set_zoom_at(screen, next)
    }

    /// Set an absolute zoom keeping the world point under `screen` fixed.
    pub fn set_zoom_at(&mut self, screen: ErPoint, zoom: f32) -> bool {
        let next = Self::clamp_zoom(zoom);
        if (next - self.zoom).abs() <= f32::EPSILON {
            return false;
        }
        let world = self.screen_to_world(screen);
        self.zoom = next;
        // screen = origin + pan + world*zoom  =>  pan = screen - origin - world*zoom
        self.pan = screen
            .minus(self.viewport.origin())
            .minus(world.scale(next));
        self.pending_fit = false;
        true
    }

    pub fn viewport_center(&self) -> ErPoint {
        self.viewport.center()
    }

    pub fn zoom_in(&mut self) -> bool {
        self.zoom_at(self.viewport_center(), ER_ZOOM_STEP)
    }

    pub fn zoom_out(&mut self) -> bool {
        self.zoom_at(self.viewport_center(), 1.0 / ER_ZOOM_STEP)
    }

    /// Reset to 100% around the viewport center.
    pub fn reset_zoom(&mut self) -> bool {
        self.set_zoom_at(self.viewport_center(), 1.0)
    }

    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        self.set_pan(ErPoint::new(self.pan.x + dx, self.pan.y + dy));
        self.pending_fit = false;
    }

    /// Bounding box of all nodes in world space.
    pub fn content_bounds(&self) -> Option<ErRect> {
        ErRect::bounding(self.rects.iter())
    }

    /// Fit all content into the viewport (zoom ≤ 100%) and center it.
    /// Returns false (and keeps the fit pending) while the viewport is empty.
    pub fn fit_to_view(&mut self) -> bool {
        if self.viewport.is_empty() {
            self.pending_fit = true;
            return false;
        }
        self.pending_fit = false;
        let Some(content) = self.content_bounds() else {
            self.zoom = 1.0;
            self.pan = ErPoint::default();
            return true;
        };
        let avail_w = (self.viewport.w - ER_FIT_PADDING * 2.0).max(1.0);
        let avail_h = (self.viewport.h - ER_FIT_PADDING * 2.0).max(1.0);
        let zx = avail_w / content.w.max(1.0);
        let zy = avail_h / content.h.max(1.0);
        self.zoom = Self::clamp_zoom(zx.min(zy).min(ER_FIT_MAX_ZOOM));
        self.center_on_world(content.center());
        true
    }

    /// Pan so `world` lands at the viewport center (zoom unchanged).
    pub fn center_on_world(&mut self, world: ErPoint) {
        let half = ErPoint::new(self.viewport.w * 0.5, self.viewport.h * 0.5);
        self.pan = half.minus(world.scale(self.zoom));
    }

    /// Center the viewport on a node (zoom unchanged).
    pub fn center_on_node(&mut self, node: usize) {
        if let Some(r) = self.rects.get(node).copied() {
            self.center_on_world(r.center());
            self.pending_fit = false;
        }
    }

    // --------------------------------------------------------------- selection

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected_id(&self) -> Option<SharedString> {
        self.selected
            .and_then(|i| self.graph.nodes.get(i))
            .map(|n| n.id.clone())
    }

    /// Select a node (or clear). Returns true when the selection changed.
    pub fn select(&mut self, node: Option<usize>) -> bool {
        let node = node.filter(|&i| i < self.graph.nodes.len());
        if node == self.selected {
            return false;
        }
        self.selected = node;
        self.recompute_related();
        true
    }

    pub fn select_by_id(&mut self, id: &str) -> bool {
        let idx = self.graph.index_of(id);
        self.select(idx)
    }

    /// Whether a node is the selection or directly related to it (any FK direction).
    /// Without a selection every node counts as related (nothing dimmed).
    pub fn is_related(&self, node: usize) -> bool {
        self.selected.is_none() || self.related.get(node).copied().unwrap_or(false)
    }

    /// Whether an edge touches the selected node.
    pub fn is_edge_highlighted(&self, edge: &ErEdge) -> bool {
        self.selected
            .is_some_and(|s| edge.source == s || edge.target == s)
    }

    fn recompute_related(&mut self) {
        self.related.clear();
        let Some(sel) = self.selected else {
            return;
        };
        self.related.resize(self.graph.nodes.len(), false);
        self.related[sel] = true;
        if let Some(list) = self.incident.get(sel) {
            for &ei in list {
                let e = &self.graph.edges[ei];
                self.related[e.source] = true;
                self.related[e.target] = true;
            }
        }
    }

    // ----------------------------------------------------- hit-test & culling

    /// Nodes in paint order (selected last so it is on top).
    pub fn paint_order(&self) -> impl Iterator<Item = usize> + '_ {
        let sel = self.selected;
        (0..self.rects.len())
            .filter(move |&i| Some(i) != sel)
            .chain(sel)
    }

    /// Topmost node (and row) under a window-space point.
    pub fn hit_test(&self, screen: ErPoint) -> Option<ErHit> {
        if !self.viewport.contains(screen) {
            return None;
        }
        let world = self.screen_to_world(screen);
        if let Some(sel) = self.selected
            && self.rects[sel].contains(world)
        {
            return Some(self.hit_for(sel, world));
        }
        (0..self.rects.len())
            .rev()
            .find(|&i| Some(i) != self.selected && self.rects[i].contains(world))
            .map(|i| self.hit_for(i, world))
    }

    fn hit_for(&self, node: usize, world: ErPoint) -> ErHit {
        ErHit {
            node,
            row: self.graph.nodes[node].row_at(&self.rects[node], world),
        }
    }

    /// Nodes intersecting the (margin-inflated) visible world rect, in paint order.
    pub fn visible_nodes(&self) -> Vec<usize> {
        let view = self.visible_world_rect().inflate(ER_CULL_MARGIN);
        self.paint_order()
            .filter(|&i| self.rects[i].intersects(&view))
            .collect()
    }

    /// Edges whose route bounding box intersects the visible world rect.
    pub fn visible_edges(&self) -> Vec<usize> {
        let view = self.visible_world_rect().inflate(ER_CULL_MARGIN);
        self.graph
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| self.edge_bounds(e).is_some_and(|b| b.intersects(&view)))
            .map(|(i, _)| i)
            .collect()
    }

    /// Conservative world bounds of an edge (both boxes + curve bulge).
    pub fn edge_bounds(&self, edge: &ErEdge) -> Option<ErRect> {
        let a = self.rects.get(edge.source)?;
        let b = self.rects.get(edge.target)?;
        // C-shaped routes bulge to the right; inflate horizontally to cover them.
        let bulge = ER_EDGE_STUB * 2.0 + (a.center().y - b.center().y).abs() * 0.15 + 8.0;
        let u = a.union(b);
        Some(ErRect::new(
            u.x - 8.0,
            u.y - 8.0,
            u.w + bulge + 8.0,
            u.h + 16.0,
        ))
    }

    /// World route of edge `index`.
    pub fn edge_route(&self, index: usize) -> Option<ErEdgeRoute> {
        let e = self.graph.edges.get(index)?;
        let src_rect = self.rects.get(e.source)?;
        let dst_rect = self.rects.get(e.target)?;
        let src_node = &self.graph.nodes[e.source];
        let dst_node = &self.graph.nodes[e.target];
        Some(route_edge(
            src_rect,
            anchor_y(src_node, src_rect, &e.source_columns),
            dst_rect,
            anchor_y(dst_node, dst_rect, &e.target_columns),
        ))
    }

    // ------------------------------------------------------------------- drag

    /// Begin a drag at a window point: on a node → node drag (and selection),
    /// on empty canvas → pan. Returns the hit (if any).
    pub fn begin_drag(&mut self, screen: ErPoint) -> Option<ErHit> {
        let hit = self.hit_test(screen);
        self.drag = Some(match hit {
            Some(h) => ErDrag::Node {
                node: h.node,
                start_screen: screen,
                start_origin: self.rects[h.node].origin(),
                moved: false,
            },
            None => ErDrag::Pan {
                start_screen: screen,
                start_pan: self.pan,
                moved: false,
            },
        });
        hit
    }

    /// Begin a pan regardless of what is under the cursor (middle button).
    pub fn begin_pan(&mut self, screen: ErPoint) {
        self.drag = Some(ErDrag::Pan {
            start_screen: screen,
            start_pan: self.pan,
            moved: false,
        });
    }

    /// Continue the active drag. Returns true when anything visible changed.
    pub fn drag_to(&mut self, screen: ErPoint) -> bool {
        let Some(drag) = self.drag.as_mut() else {
            return false;
        };
        match drag {
            ErDrag::Pan {
                start_screen,
                start_pan,
                moved,
            } => {
                let delta = screen.minus(*start_screen);
                if !*moved && delta.length() < ER_DRAG_THRESHOLD {
                    return false;
                }
                *moved = true;
                let next = start_pan.plus(delta);
                self.pending_fit = false;
                self.set_pan(next);
                true
            }
            ErDrag::Node {
                node,
                start_screen,
                start_origin,
                moved,
            } => {
                let delta = screen.minus(*start_screen);
                if !*moved && delta.length() < ER_DRAG_THRESHOLD {
                    return false;
                }
                *moved = true;
                let origin = start_origin.plus(delta.scale(1.0 / self.zoom));
                if let Some(r) = self.rects.get_mut(*node)
                    && origin.is_finite()
                {
                    r.x = origin.x;
                    r.y = origin.y;
                }
                true
            }
        }
    }

    /// Finish the active drag and return it.
    pub fn end_drag(&mut self) -> Option<ErDrag> {
        self.drag.take()
    }

    /// Update the hovered node from a window point. Returns true if it changed.
    pub fn update_hover(&mut self, screen: Option<ErPoint>) -> bool {
        let next = screen.and_then(|p| self.hit_test(p)).map(|h| h.node);
        if next != self.hovered {
            self.hovered = next;
            true
        } else {
            false
        }
    }
}
