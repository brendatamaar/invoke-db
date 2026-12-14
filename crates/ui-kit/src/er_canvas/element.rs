//! `ErCanvasElement`: custom GPUI element painting an [`ErCanvasState`].
//!
//! Only nodes/edges intersecting the viewport are painted (culling), with a
//! zoom-driven level of detail. Edges are batched into a few stroked paths per
//! frame. Mouse-first: wheel = zoom at cursor (Shift+wheel = pan), drag empty
//! canvas or middle-drag = pan, drag a table = move it, click = select,
//! double-click = [`ErCanvasAction::Activate`].

use std::rc::Rc;

use gpui::{
    App, BorderStyle, Bounds, ContentMask, Corners, CursorStyle, DefiniteLength, DispatchPhase,
    Edges, Element, ElementId, Entity, Font, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, IntoElement, LayoutId, Length, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, Pixels, Point, ScrollDelta, ScrollWheelEvent, SharedString, Style,
    TextRun, Window, fill, point, px, quad, size,
};

use super::geometry::{ErPoint, ErRect};
use super::graph::{
    ErCardinality, ErGraph, ErNodeKind, NODE_HEADER_HEIGHT, NODE_MAX_COLUMN_ROWS, NODE_ROW_HEIGHT,
};
use super::state::{ER_ZOOM_STEP, ErCanvasState, ErDrag, ErEdgeRoute, ErLod};
use crate::tokens::{ThemeTokens, theme};
use crate::virtual_tree::TreeNodeKind;

/// Actions emitted by [`ErCanvasElement`] through its callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErCanvasAction {
    /// Selection changed (`None` = cleared by clicking empty canvas).
    Select(Option<SharedString>),
    /// Double-click on a table (e.g. open its DDL / data).
    Activate(SharedString),
    /// A table was dragged to a new position.
    NodeMoved(SharedString),
    /// Zoom changed through the mouse wheel (new zoom in percent).
    ZoomChanged(u32),
}

type ActionCallback = Rc<dyn Fn(ErCanvasAction, &mut Window, &mut App)>;

/// Max subpaths per tessellated stroke path (GPUI paths use `u16` indices).
const EDGES_PER_PATH: usize = 48;
/// World spacing of the background grid.
const GRID_SPACING: f32 = 32.0;
/// Pixels-per-line for Shift+wheel panning.
const WHEEL_PAN_LINE_PX: f32 = 48.0;
/// Pixel-delta wheel → zoom sensitivity (`factor = exp(dy * k)`).
const WHEEL_PIXEL_ZOOM_K: f32 = 0.0025;

fn to_er(p: Point<Pixels>) -> ErPoint {
    ErPoint::new(p.x.into(), p.y.into())
}

fn to_px(p: ErPoint) -> Point<Pixels> {
    point(px(p.x), px(p.y))
}

fn to_bounds(r: &ErRect) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(r.x), px(r.y)),
        size: size(px(r.w.max(0.0)), px(r.h.max(0.0))),
    }
}

fn er_from_bounds(b: &Bounds<Pixels>) -> ErRect {
    ErRect::new(
        b.origin.x.into(),
        b.origin.y.into(),
        b.size.width.into(),
        b.size.height.into(),
    )
}

/// Number of relationship lane colours (`lane-1`..`lane-8`).
const ER_LANES: usize = 8;
/// Relationship stroke widths: the 1.5px icon stroke, and 2px (the focus
/// ring width) for highlighted edges.
const EDGE_WIDTH: f32 = crate::icon::ICON_STROKE;
const EDGE_WIDTH_HOT: f32 = ::tokens::SPACE_1 / 2.0;
/// Opacity of the veil over nodes unrelated to the selection.
const DIM_VEIL_ALPHA: f32 = 0.6;

pub struct ErCanvasPrepaintState {
    hitbox: Hitbox,
}

/// Custom GPUI element hosting an `Entity<ErCanvasState>`.
pub struct ErCanvasElement {
    id: ElementId,
    state: Entity<ErCanvasState>,
    on_action: ActionCallback,
    tokens: ThemeTokens,
}

impl ErCanvasElement {
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<ErCanvasState>,
        on_action: impl Fn(ErCanvasAction, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            state,
            on_action: Rc::new(on_action),
            tokens: theme(),
        }
    }

    pub fn with_tokens(mut self, tokens: ThemeTokens) -> Self {
        self.tokens = tokens;
        self
    }
}

impl IntoElement for ErCanvasElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// Per-node paint data captured from the state (no borrow held while painting).
struct NodeDraw {
    index: usize,
    rect: ErRect,
    selected: bool,
    hovered: bool,
    dimmed: bool,
}

struct EdgeDraw {
    route: ErEdgeRoute,
    highlighted: bool,
    /// Lane colour index: the referenced (target) table, so every foreign
    /// key into the same table shares one of `lane-1`..`lane-8`.
    lane: usize,
    cardinality: ErCardinality,
    optional: bool,
}

struct FrameSnapshot {
    graph: Rc<ErGraph>,
    zoom: f32,
    lod: ErLod,
    pan: ErPoint,
    viewport: ErRect,
    nodes: Vec<NodeDraw>,
    edges: Vec<EdgeDraw>,
    has_selection: bool,
    dragging: bool,
    hovering_node: bool,
}

fn snapshot(state: &ErCanvasState) -> FrameSnapshot {
    let graph = state.graph_rc();
    let has_selection = state.selected().is_some();
    let to_screen_route = |r: ErEdgeRoute| ErEdgeRoute {
        start: state.world_to_screen(r.start),
        c1: state.world_to_screen(r.c1),
        c2: state.world_to_screen(r.c2),
        end: state.world_to_screen(r.end),
        ..r
    };
    let nodes = state
        .visible_nodes()
        .into_iter()
        .map(|i| NodeDraw {
            index: i,
            rect: state.world_rect_to_screen(&state.node_rects()[i]),
            selected: state.selected() == Some(i),
            hovered: state.hovered == Some(i),
            dimmed: !state.is_related(i),
        })
        .collect();
    let edges = state
        .visible_edges()
        .into_iter()
        .filter_map(|ei| {
            let e = &graph.edges[ei];
            Some(EdgeDraw {
                route: to_screen_route(state.edge_route(ei)?),
                highlighted: state.is_edge_highlighted(e),
                lane: e.target,
                cardinality: e.cardinality,
                optional: e.optional,
            })
        })
        .collect();
    FrameSnapshot {
        zoom: state.zoom(),
        lod: state.lod(),
        pan: state.pan(),
        viewport: state.viewport(),
        nodes,
        edges,
        has_selection,
        dragging: state.drag.is_some_and(|d| d.moved()),
        hovering_node: state.hovered.is_some(),
        graph,
    }
}

/// Batches stroked subpaths into as few GPUI paths as possible.
struct StrokeBatch {
    width: f32,
    color: Hsla,
    builder: Option<PathBuilder>,
    count: usize,
}

impl StrokeBatch {
    fn new(width: f32, color: Hsla) -> Self {
        Self {
            width,
            color,
            builder: None,
            count: 0,
        }
    }

    fn builder(&mut self, window: &mut Window) -> &mut PathBuilder {
        if self.count >= EDGES_PER_PATH {
            self.flush(window);
        }
        self.count += 1;
        self.builder
            .get_or_insert_with(|| PathBuilder::stroke(px(self.width)))
    }

    fn line(&mut self, a: ErPoint, b: ErPoint, window: &mut Window) {
        let pb = self.builder(window);
        pb.move_to(to_px(a));
        pb.line_to(to_px(b));
    }

    fn flush(&mut self, window: &mut Window) {
        if let Some(pb) = self.builder.take()
            && let Ok(path) = pb.build()
        {
            window.paint_path(path, self.color);
        }
        self.count = 0;
    }
}

fn shape(
    window: &mut Window,
    text: SharedString,
    font: &Font,
    font_px: f32,
    color: Hsla,
) -> gpui::ShapedLine {
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text, px(font_px), &[run], None)
}

fn paint_text_clipped(
    window: &mut Window,
    cx: &mut App,
    line: &gpui::ShapedLine,
    origin: ErPoint,
    line_h: f32,
    clip: &ErRect,
) {
    if clip.w <= 1.0 || clip.h <= 1.0 {
        return;
    }
    window.with_content_mask(
        Some(ContentMask {
            bounds: to_bounds(clip),
        }),
        |window| {
            let _ = line.paint(to_px(origin), px(line_h), window, cx);
        },
    );
}

impl Element for ErCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = ErCanvasPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = Length::Definite(DefiniteLength::Fraction(1.0));
        style.size.height = Length::Definite(DefiniteLength::Fraction(1.0));
        style.flex_grow = 1.0;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let viewport = er_from_bounds(&bounds);
        self.state.update(cx, |state, _cx| {
            if state.viewport() != viewport {
                state.set_viewport(viewport);
            }
        });
        ErCanvasPrepaintState { hitbox }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let tokens = self.tokens.clone();
        let snap = snapshot(self.state.read(cx));

        if snap.dragging {
            window.set_cursor_style(CursorStyle::ClosedHand, &prepaint.hitbox);
        } else if snap.hovering_node {
            window.set_cursor_style(CursorStyle::PointingHand, &prepaint.hitbox);
        }

        window.paint_quad(fill(bounds, tokens.bg_app));
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            paint_grid(window, &bounds, &snap, &tokens);
            paint_edges(window, &snap, &tokens);
            for nd in &snap.nodes {
                paint_node(window, cx, nd, &snap, &tokens);
            }
        });

        register_mouse_handlers(
            window,
            &prepaint.hitbox,
            self.state.clone(),
            self.on_action.clone(),
        );
    }
}

fn paint_grid(window: &mut Window, bounds: &Bounds<Pixels>, snap: &FrameSnapshot, t: &ThemeTokens) {
    let mut step = GRID_SPACING * snap.zoom;
    while step < 14.0 {
        step *= 4.0;
    }
    // Canvas guides are decorative: `line` on `bg-app`.
    let color = t.line;
    let ox: f32 = bounds.origin.x.into();
    let oy: f32 = bounds.origin.y.into();
    let w: f32 = bounds.size.width.into();
    let h: f32 = bounds.size.height.into();
    let start_x = ox + snap.pan.x.rem_euclid(step);
    let start_y = oy + snap.pan.y.rem_euclid(step);
    let mut x = start_x;
    while x < ox + w {
        window.paint_quad(fill(to_bounds(&ErRect::new(x, oy, 1.0, h)), color));
        x += step;
    }
    let mut y = start_y;
    while y < oy + h {
        window.paint_quad(fill(to_bounds(&ErRect::new(ox, y, w, 1.0)), color));
        y += step;
    }
}

fn paint_edges(window: &mut Window, snap: &FrameSnapshot, t: &ThemeTokens) {
    if snap.edges.is_empty() {
        return;
    }
    // Relationships take the lane colour of the table they reference; while
    // something is selected, unrelated edges recede to `line` and the
    // related ones are drawn in `accent`.
    let mut normal: Vec<StrokeBatch> = (0..ER_LANES)
        .map(|lane| {
            let color = if snap.has_selection {
                t.line
            } else {
                t.lane(lane)
            };
            StrokeBatch::new(EDGE_WIDTH, color)
        })
        .collect();
    let mut hot = StrokeBatch::new(EDGE_WIDTH_HOT, t.accent);
    let curved = snap.lod != ErLod::Boxes;
    let marker = (8.0 * snap.zoom).clamp(4.0, 12.0);

    for pass_hot in [false, true] {
        for ed in snap.edges.iter().filter(|e| e.highlighted == pass_hot) {
            let batch = if pass_hot {
                &mut hot
            } else {
                &mut normal[ed.lane % ER_LANES]
            };
            let r = &ed.route;
            {
                let pb = batch.builder(window);
                pb.move_to(to_px(r.start));
                if curved {
                    pb.cubic_bezier_to(to_px(r.end), to_px(r.c1), to_px(r.c2));
                } else {
                    pb.line_to(to_px(r.end));
                }
            }
            if snap.lod == ErLod::Boxes {
                continue;
            }
            // Target end ("one" side): two bars when required, one when optional.
            let ed_dir = r.end_side.dir();
            let bars: &[f32] = if ed.optional { &[1.0] } else { &[0.7, 1.2] };
            for &k in bars {
                let x = r.end.x + ed_dir * marker * k;
                batch.line(
                    ErPoint::new(x, r.end.y - marker * 0.6),
                    ErPoint::new(x, r.end.y + marker * 0.6),
                    window,
                );
            }
            // Source end: crow's foot for many, single bar for one-to-one.
            let sd = r.start_side.dir();
            match ed.cardinality {
                ErCardinality::ManyToOne => {
                    let apex = ErPoint::new(r.start.x + sd * marker * 1.2, r.start.y);
                    for dy in [-0.6, 0.0, 0.6] {
                        batch.line(
                            apex,
                            ErPoint::new(r.start.x, r.start.y + marker * dy),
                            window,
                        );
                    }
                }
                ErCardinality::OneToOne => {
                    let x = r.start.x + sd * marker * 0.9;
                    batch.line(
                        ErPoint::new(x, r.start.y - marker * 0.6),
                        ErPoint::new(x, r.start.y + marker * 0.6),
                        window,
                    );
                }
            }
        }
        if pass_hot {
            hot.flush(window);
        } else {
            for batch in &mut normal {
                batch.flush(window);
            }
        }
    }
}

fn kind_color(kind: ErNodeKind, t: &ThemeTokens) -> Hsla {
    match kind {
        ErNodeKind::Table => t.badge_color(TreeNodeKind::Table),
        ErNodeKind::View => t.badge_color(TreeNodeKind::View),
        ErNodeKind::External => t.badge_color(TreeNodeKind::Schema),
        ErNodeKind::Missing => t.warning,
    }
}

fn paint_node(
    window: &mut Window,
    cx: &mut App,
    nd: &NodeDraw,
    snap: &FrameSnapshot,
    t: &ThemeTokens,
) {
    let node = &snap.graph.nodes[nd.index];
    let z = snap.zoom;
    let r = nd.rect;
    let ghost = node.kind.is_ghost();
    let radius = (t.radius_md * z).clamp(1.5, t.radius_md);

    // Body.
    let border_color = if nd.selected {
        t.accent
    } else if nd.hovered {
        t.line_control
    } else if snap.has_selection && !nd.dimmed {
        t.accent
    } else {
        t.line
    };
    let border_w = if nd.selected { 2.0 } else { 1.0 };
    window.paint_quad(quad(
        to_bounds(&r),
        Corners::all(px(radius)),
        if ghost { t.bg_app } else { t.bg_panel },
        Edges::all(px(border_w)),
        border_color,
        if ghost {
            BorderStyle::Dashed
        } else {
            BorderStyle::Solid
        },
    ));

    // Header band + kind stripe.
    let title_px = match snap.lod {
        ErLod::Full => t.text_md * z,
        _ => (t.text_md * z).max(t.text_xs),
    };
    let header_h = match snap.lod {
        ErLod::Full => NODE_HEADER_HEIGHT * z,
        _ => (NODE_HEADER_HEIGHT * z).max(title_px + 6.0),
    }
    .min(r.h);
    let inset = border_w;
    let header = ErRect::new(
        r.x + inset,
        r.y + inset,
        r.w - inset * 2.0,
        header_h - inset,
    );
    let top_radii = Corners {
        top_left: px(radius),
        top_right: px(radius),
        bottom_left: px(0.0),
        bottom_right: px(0.0),
    };
    let mut header_quad = fill(to_bounds(&header), t.bg_raised);
    header_quad.corner_radii = top_radii;
    window.paint_quad(header_quad);
    let stripe_h = (3.0 * z).clamp(1.0, 3.0);
    let mut stripe = fill(
        to_bounds(&ErRect::new(header.x, header.y, header.w, stripe_h)),
        kind_color(node.kind, t),
    );
    stripe.corner_radii = top_radii;
    window.paint_quad(stripe);

    if snap.lod != ErLod::Boxes {
        paint_node_text(window, cx, nd, snap, t, &header, title_px);
    }

    // Dim unrelated nodes while something is selected.
    if nd.dimmed {
        let mut veil = fill(to_bounds(&r), t.alpha(t.palette.bg_app, DIM_VEIL_ALPHA));
        veil.corner_radii = Corners::all(px(radius));
        window.paint_quad(veil);
    }
}

fn paint_node_text(
    window: &mut Window,
    cx: &mut App,
    nd: &NodeDraw,
    snap: &FrameSnapshot,
    t: &ThemeTokens,
    header: &ErRect,
    title_px: f32,
) {
    let node = &snap.graph.nodes[nd.index];
    let z = snap.zoom;
    let r = nd.rect;
    let pad = (10.0 * z).max(4.0);

    let sans_bold = t.font(&::tokens::TEXT_TITLE);
    let sans = t.sans_font();
    let mono = t.mono_font();

    let title_color = if node.kind.is_ghost() {
        t.ink_muted
    } else {
        t.ink
    };
    let title_line = shape(
        window,
        node.title.clone(),
        &sans_bold,
        title_px,
        title_color,
    );
    let mut title_clip_w = header.w - pad * 2.0;

    if snap.lod == ErLod::Full
        && let Some(sub) = node.subtitle.clone()
    {
        let sub_px = t.text_sm * z;
        let sub_line = shape(window, sub, &mono, sub_px, t.ink_muted);
        let sub_w: f32 = sub_line.width.into();
        let title_w: f32 = title_line.width.into();
        if title_w + sub_w + pad * 3.0 <= header.w {
            let sx = header.right() - pad - sub_w;
            paint_text_clipped(
                window,
                cx,
                &sub_line,
                ErPoint::new(sx, header.y),
                header.h,
                header,
            );
            title_clip_w = sx - header.x - pad * 2.0;
        }
    }
    let title_clip = ErRect::new(header.x + pad, header.y, title_clip_w.max(0.0), header.h);
    paint_text_clipped(
        window,
        cx,
        &title_line,
        ErPoint::new(header.x + pad, header.y),
        header.h,
        &title_clip,
    );

    if snap.lod != ErLod::Full || node.columns.is_empty() {
        return;
    }

    // Separator under the header.
    window.paint_quad(fill(
        to_bounds(&ErRect::new(r.x + 1.0, header.bottom(), r.w - 2.0, 1.0)),
        t.line,
    ));

    let row_h = NODE_ROW_HEIGHT * z;
    let text_px = t.text_sm * z;
    let small_px = t.text_sm * z;
    // PK / FK are uppercase labels: the 11px `label` size.
    let key_px = t.text_xs * z;
    let viewport_top = snap.viewport.y;
    let viewport_bottom = snap.viewport.bottom();
    let key_w = 26.0 * z;
    let first_row_y = r.y + NODE_HEADER_HEIGHT * z;
    let body_clip = ErRect::new(r.x, first_row_y, r.w, r.bottom() - first_row_y);

    for row in 0..node.total_row_count() {
        let y = first_row_y + row as f32 * row_h;
        if y + row_h < viewport_top || y > viewport_bottom {
            continue;
        }
        if row >= NODE_MAX_COLUMN_ROWS {
            let more = shape(
                window,
                format!("+{} more columns", node.hidden_column_count()).into(),
                &sans,
                small_px,
                t.ink_faint,
            );
            paint_text_clipped(
                window,
                cx,
                &more,
                ErPoint::new(r.x + pad, y),
                row_h,
                &body_clip,
            );
            continue;
        }
        let col = &node.columns[row];
        if col.is_primary_key || col.is_foreign_key {
            let (label, color) = if col.is_primary_key {
                ("PK", t.warning)
            } else {
                ("FK", t.accent)
            };
            let key = shape(window, label.into(), &mono, key_px, color);
            paint_text_clipped(
                window,
                cx,
                &key,
                ErPoint::new(r.x + pad, y),
                row_h,
                &body_clip,
            );
        }
        let type_line = shape(window, col.data_type.clone(), &mono, small_px, t.ink_faint);
        let type_w: f32 = type_line.width.into();
        let name_x = r.x + pad + key_w;
        let type_x = (r.right() - pad - type_w).max(name_x + 24.0 * z);
        paint_text_clipped(
            window,
            cx,
            &type_line,
            ErPoint::new(type_x, y),
            row_h,
            &body_clip,
        );
        let name_color = if col.nullable { t.ink_muted } else { t.ink };
        let name_line = shape(window, col.name.clone(), &sans, text_px, name_color);
        let name_clip = ErRect::new(name_x, y, (type_x - name_x - 6.0 * z).max(0.0), row_h)
            .intersection(&body_clip);
        paint_text_clipped(
            window,
            cx,
            &name_line,
            ErPoint::new(name_x, y),
            row_h,
            &name_clip,
        );
    }
}

fn node_id(state: &ErCanvasState, node: usize) -> Option<SharedString> {
    state.graph().nodes.get(node).map(|n| n.id.clone())
}

fn register_mouse_handlers(
    window: &mut Window,
    hitbox: &Hitbox,
    state: Entity<ErCanvasState>,
    on_action: ActionCallback,
) {
    // Wheel: zoom at cursor (Shift = pan).
    {
        let state = state.clone();
        let on_action = on_action.clone();
        let hitbox = hitbox.clone();
        window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            let pos = to_er(ev.position);
            let action = state.update(cx, |state, cx| {
                let mut zoomed = false;
                let changed = if ev.modifiers.shift {
                    let (dx, dy) = match ev.delta {
                        ScrollDelta::Lines(l) => (l.x * WHEEL_PAN_LINE_PX, l.y * WHEEL_PAN_LINE_PX),
                        ScrollDelta::Pixels(p) => (p.x.into(), p.y.into()),
                    };
                    // Shift+vertical wheel scrolls horizontally on most mice.
                    let (dx, dy) = if dx == 0.0 { (dy, 0.0) } else { (dx, dy) };
                    state.pan_by(dx, dy);
                    true
                } else {
                    let factor = match ev.delta {
                        ScrollDelta::Lines(l) => ER_ZOOM_STEP.powf(l.y),
                        ScrollDelta::Pixels(p) => {
                            let dy: f32 = p.y.into();
                            (dy * WHEEL_PIXEL_ZOOM_K).exp()
                        }
                    };
                    zoomed = state.zoom_at(pos, factor);
                    zoomed
                };
                if changed {
                    state.update_hover(Some(pos));
                    cx.notify();
                    window.refresh();
                }
                zoomed.then(|| ErCanvasAction::ZoomChanged(state.zoom_percent()))
            });
            if let Some(action) = action {
                (on_action)(action, window, cx);
            }
        });
    }

    // Mouse down: left = select / start node drag or pan; middle = pan.
    {
        let state = state.clone();
        let on_action = on_action.clone();
        let hitbox = hitbox.clone();
        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            let pos = to_er(ev.position);
            let actions = state.update(cx, |state, cx| {
                let mut actions = Vec::new();
                match ev.button {
                    MouseButton::Middle => state.begin_pan(pos),
                    MouseButton::Left => {
                        if let Some(hit) = state.begin_drag(pos) {
                            if state.select(Some(hit.node)) {
                                actions.push(ErCanvasAction::Select(node_id(state, hit.node)));
                            }
                            if ev.click_count >= 2 {
                                state.end_drag();
                                if let Some(id) = node_id(state, hit.node) {
                                    actions.push(ErCanvasAction::Activate(id));
                                }
                            }
                        }
                    }
                    _ => return actions,
                }
                cx.notify();
                window.refresh();
                actions
            });
            for action in actions {
                (on_action)(action, window, cx);
            }
        });
    }

    // Mouse move: continue drag, else update hover.
    {
        let state = state.clone();
        let hitbox = hitbox.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let pos = to_er(ev.position);
            let hovered = hitbox.is_hovered(window);
            state.update(cx, |state, cx| {
                let changed = if state.drag.is_some() {
                    if ev.pressed_button.is_none() {
                        // Button released outside the window: drop the drag.
                        state.end_drag();
                        true
                    } else {
                        state.drag_to(pos)
                    }
                } else {
                    state.update_hover(hovered.then_some(pos))
                };
                if changed {
                    cx.notify();
                    window.refresh();
                }
            });
        });
    }

    // Mouse up: finish drag; a click on empty canvas clears the selection.
    {
        window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let action = state.update(cx, |state, cx| {
                let drag = state.end_drag()?;
                cx.notify();
                window.refresh();
                match drag {
                    ErDrag::Pan { moved: false, .. } if ev.button == MouseButton::Left => {
                        state.select(None).then_some(ErCanvasAction::Select(None))
                    }
                    ErDrag::Node {
                        node, moved: true, ..
                    } => node_id(state, node).map(ErCanvasAction::NodeMoved),
                    _ => None,
                }
            });
            if let Some(action) = action {
                (on_action)(action, window, cx);
            }
        });
    }
}
