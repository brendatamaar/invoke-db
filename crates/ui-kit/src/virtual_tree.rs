use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ContentMask, Corners, DefiniteLength, DispatchPhase, Element, ElementId, Entity,
    GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, Length,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta,
    ScrollWheelEvent, ShapedLine, SharedString, Style, TextRun, Window, fill, point, px, size,
};

use crate::icon::{ICON_SIZE_SM, IconName, paint_icon};
use crate::tokens::{ThemeTokens, theme};

/// Row height: `row-list` (28px).
pub const DEFAULT_ROW_HEIGHT: f32 = ::tokens::ROW_LIST;
/// One indentation level (the commit-graph `lane` width, 14px).
pub const DEFAULT_INDENT_WIDTH: f32 = ::tokens::LANE;
/// Scrollbar track width (`space-3`, as in Invoke Git).
pub const DEFAULT_SCROLLBAR_WIDTH: f32 = ::tokens::SPACE_3;
/// Row padding before the chevron (`space-2`).
pub const ROW_PAD_LEFT: f32 = ::tokens::SPACE_2;
/// Row padding after the label/detail (`space-3`).
pub const ROW_PAD_RIGHT: f32 = ::tokens::SPACE_3;
/// Slot of the disclosure chevron.
pub const CHEVRON_WIDTH: f32 = ::tokens::LANE;
/// Slot of the kind icon (or the status dot of a connection).
pub const KIND_SLOT_WIDTH: f32 = ICON_SIZE_SM;
/// Width of the hover "more actions" button on connection rows.
pub const MORE_WIDTH: f32 = ::tokens::ROW_DIFF + ::tokens::SPACE_1 / 2.0;
/// Horizontal inset of the rounded hover/selection background (`space-1`).
const ROW_INSET: f32 = ::tokens::SPACE_1;
/// Gap between the chevron, the kind icon and the label (`space-1`).
const SLOT_GAP: f32 = ::tokens::SPACE_1;
/// Chevron glyph size (`space-3`).
const CHEVRON_GLYPH: f32 = ::tokens::SPACE_3;
/// Status dot diameter for connection rows.
const STATUS_DOT: f32 = ::tokens::SPACE_2;
/// Vertical inset of the filter-match highlight inside a row (`space-1`).
const MATCH_INSET_Y: f32 = ::tokens::SPACE_1;
const MIN_LABEL_WIDTH: f32 = 48.0;
/// The thumb never gets shorter than this (`space-6`), so it stays easy to grab.
const MIN_THUMB_HEIGHT: f32 = ::tokens::SPACE_6;
const MAX_SHAPE_CACHE_ENTRIES: usize = 512;
const MAX_LABEL_PREVIEW_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeNodeKind {
    Connection,
    Database,
    Schema,
    Folder,
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
    Column,
}

/// State shown by the dot of a connection row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeStatus {
    Off,
    Busy,
    On,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub id: SharedString,
    pub label: SharedString,
    pub detail: Option<SharedString>,
    pub kind: TreeNodeKind,
    pub depth: u16,
    pub expandable: bool,
    pub expanded: bool,
    pub loading: bool,
    /// `Some` draws a status dot instead of the kind icon.
    pub status: Option<NodeStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeAction {
    Select(SharedString),
    ToggleExpand(SharedString),
    Activate(SharedString),
    /// Right-click, or the hover "more actions" button.
    ContextMenu {
        id: SharedString,
        position: Point<Pixels>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RowCacheKey {
    row: usize,
    width_px: u32,
    selected: bool,
}

struct CachedLine {
    line: ShapedLine,
    last_used_frame: u64,
}

pub struct VirtualTreeState {
    nodes: Vec<TreeNode>,
    pub scroll_y: f32,
    pub selected_id: Option<SharedString>,
    pub hovered_index: Option<usize>,
    pub viewport_bounds: Bounds<Pixels>,
    pub row_height: f32,
    pub indent_width: f32,
    pub scrollbar_width: f32,
    pub drag_thumb: Option<(f32, f32)>,

    frame_counter: u64,
    last_viewport_width_px: u32,
    label_cache: HashMap<RowCacheKey, CachedLine>,
    detail_cache: HashMap<RowCacheKey, CachedLine>,
    /// The theme the shaped caches were painted with.
    cache_theme: Option<::tokens::Theme>,
    /// Lower-case filter text; matching label parts are highlighted.
    highlight: String,
}

impl Default for VirtualTreeState {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualTreeState {
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            scroll_y: 0.0,
            selected_id: None,
            hovered_index: None,
            viewport_bounds: Bounds::default(),
            row_height: DEFAULT_ROW_HEIGHT,
            indent_width: DEFAULT_INDENT_WIDTH,
            scrollbar_width: DEFAULT_SCROLLBAR_WIDTH,
            drag_thumb: None,
            frame_counter: 0,
            last_viewport_width_px: 0,
            label_cache: HashMap::with_capacity(MAX_SHAPE_CACHE_ENTRIES),
            detail_cache: HashMap::with_capacity(MAX_SHAPE_CACHE_ENTRIES / 2),
            cache_theme: None,
            highlight: String::new(),
        }
    }

    pub fn set_nodes(&mut self, nodes: Vec<TreeNode>) {
        self.nodes = nodes;
        self.hovered_index = None;
        self.label_cache.clear();
        self.detail_cache.clear();
        self.clamp_scroll();
        if self.thumb_rect().is_none() {
            self.drag_thumb = None;
        }
    }

    pub fn set_highlight(&mut self, needle: &str) {
        self.highlight = needle.trim().to_ascii_lowercase();
    }

    pub fn nodes(&self) -> &[TreeNode] {
        &self.nodes
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn selected_id(&self) -> Option<&SharedString> {
        self.selected_id.as_ref()
    }

    pub fn set_selected(&mut self, id: Option<SharedString>) {
        self.selected_id = id;
    }

    #[inline]
    fn row_height_safe(&self) -> f32 {
        self.row_height.max(1.0)
    }

    #[inline]
    fn viewport_height(&self) -> f32 {
        let h: f32 = self.viewport_bounds.size.height.into();
        h.max(0.0)
    }

    #[inline]
    fn viewport_width(&self) -> f32 {
        let w: f32 = self.viewport_bounds.size.width.into();
        w.max(0.0)
    }

    /// Total virtualized content height across all flattened nodes.
    #[inline]
    pub fn total_height(&self) -> f32 {
        self.nodes.len() as f32 * self.row_height_safe()
    }

    /// Maximum valid vertical scroll offset for the current viewport.
    #[inline]
    pub fn max_scroll_y(&self) -> f32 {
        (self.total_height() - self.viewport_height()).max(0.0)
    }

    /// O(1) visible row range clamped to `0..self.nodes.len()`.
    pub fn visible_range(&self) -> Range<usize> {
        let vh = self.viewport_height();
        if self.nodes.is_empty() || vh <= 0.0 {
            return 0..0;
        }
        let rh = self.row_height_safe();
        let start = (self.scroll_y / rh).floor().max(0.0) as usize;
        let end = ((self.scroll_y + vh) / rh).ceil().max(0.0) as usize;
        let start = start.min(self.nodes.len());
        let end = end.min(self.nodes.len()).max(start);
        start..end
    }

    /// Clamp `scroll_y` into `[0.0, max_scroll_y()]`.
    pub fn clamp_scroll(&mut self) {
        if !self.scroll_y.is_finite() {
            self.scroll_y = 0.0;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y());
    }

    /// Scroll vertically by `delta_y` pixels (positive scrolls down) and clamp.
    pub fn scroll_by(&mut self, delta_y: f32) {
        self.scroll_y += delta_y;
        self.clamp_scroll();
    }

    /// Scroll minimally so that `index` is visible inside the viewport.
    pub fn scroll_to_index(&mut self, index: usize) {
        if self.nodes.is_empty() {
            return;
        }
        let idx = index.min(self.nodes.len() - 1);
        let rh = self.row_height_safe();
        let vh = self.viewport_height();
        let row_top = idx as f32 * rh;
        let row_bottom = row_top + rh;

        if vh <= 0.0 || row_top < self.scroll_y {
            self.scroll_y = row_top;
        } else if row_bottom > self.scroll_y + vh {
            self.scroll_y = row_bottom - vh;
        }
        self.clamp_scroll();
    }

    /// Bounds of the vertical scrollbar track when content overflows the viewport.
    pub fn scrollbar_track_rect(&self) -> Option<Bounds<Pixels>> {
        let vh = self.viewport_height();
        let vw = self.viewport_width();
        if vh <= 0.0 || vw <= self.scrollbar_width || self.total_height() <= vh {
            return None;
        }
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        Some(Bounds {
            origin: point(px(ox + vw - self.scrollbar_width), px(oy)),
            size: size(px(self.scrollbar_width), px(vh)),
        })
    }

    /// Bounds of the draggable vertical scrollbar thumb when content overflows.
    pub fn thumb_rect(&self) -> Option<Bounds<Pixels>> {
        let track = self.scrollbar_track_rect()?;
        let track_x: f32 = track.origin.x.into();
        let track_y: f32 = track.origin.y.into();
        let track_h: f32 = track.size.height.into();
        let total_h = self.total_height().max(1.0);
        let min_thumb = MIN_THUMB_HEIGHT.min(track_h);
        let thumb_h = ((track_h / total_h) * track_h).clamp(min_thumb, track_h);
        let max_sy = self.max_scroll_y();
        let ratio = if max_sy > 0.0 {
            (self.scroll_y / max_sy).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = track_y + ratio * (track_h - thumb_h);
        let thumb_w = (self.scrollbar_width - 4.0).max(2.0);
        let inset_x = (self.scrollbar_width - thumb_w) * 0.5;

        Some(Bounds {
            origin: point(px(track_x + inset_x), px(thumb_y)),
            size: size(px(thumb_w), px(thumb_h)),
        })
    }

    /// Whether `pos` is over the "more actions" button of connection row `row`.
    pub fn hit_more(&self, row: usize, pos: Point<Pixels>) -> bool {
        let Some(node) = self.nodes.get(row) else {
            return false;
        };
        let mut right =
            f32::from(self.viewport_bounds.origin.x) + self.viewport_width() - ROW_PAD_RIGHT;
        if self.scrollbar_track_rect().is_some() {
            right -= self.scrollbar_width;
        }
        let x: f32 = pos.x.into();
        node.kind == TreeNodeKind::Connection && x >= right - MORE_WIDTH && x <= right + 4.0
    }

    /// Hit-test a point in window coordinates, returning `(row_index, hit_chevron)`.
    pub fn hit_test_row(&self, pos: Point<Pixels>) -> Option<(usize, bool)> {
        let vh = self.viewport_height();
        let vw = self.viewport_width();
        if self.nodes.is_empty() || vh <= 0.0 || vw <= 0.0 {
            return None;
        }

        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();

        let content_right = if self.scrollbar_track_rect().is_some() {
            ox + vw - self.scrollbar_width
        } else {
            ox + vw
        };

        if px_x < ox || px_x >= content_right || px_y < oy || px_y >= oy + vh {
            return None;
        }

        let rel_y = px_y - oy + self.scroll_y;
        if rel_y < 0.0 {
            return None;
        }
        let row = (rel_y / self.row_height_safe()).floor() as usize;
        if row >= self.nodes.len() {
            return None;
        }

        let node = &self.nodes[row];
        let chevron_left = ox + ROW_PAD_LEFT + (node.depth as f32 * self.indent_width);
        let chevron_right = chevron_left + CHEVRON_WIDTH;
        let hit_chevron = node.expandable && px_x >= chevron_left && px_x < chevron_right;
        Some((row, hit_chevron))
    }

    /// Clear cached shaped text lines (called automatically on `set_nodes` and width change).
    pub fn clear_text_cache(&mut self) {
        self.label_cache.clear();
        self.detail_cache.clear();
    }

    /// Drops the shaped labels and details so the next paint reshapes them
    /// with the current theme's colours. Paint also does this by itself
    /// when its tokens' theme differs from the cache's.
    pub fn invalidate_theme_cache(&mut self) {
        self.clear_text_cache();
        self.cache_theme = None;
    }

    /// Drops the caches when `theme` is not the one they were shaped with.
    fn sync_cache_theme(&mut self, theme: ::tokens::Theme) {
        if self.cache_theme != Some(theme) {
            self.invalidate_theme_cache();
            self.cache_theme = Some(theme);
        }
    }

    fn evict_cache_if_needed(&mut self) {
        if self.label_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.label_cache
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.label_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
                self.label_cache.clear();
            }
        }
        if self.detail_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.detail_cache
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.detail_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
                self.detail_cache.clear();
            }
        }
    }
}

type ActionCallback = Rc<dyn Fn(TreeAction, &mut Window, &mut App)>;

pub struct VirtualTreePrepaintState {
    hitbox: Hitbox,
}

pub struct VirtualTreeElement {
    id: ElementId,
    state: Entity<VirtualTreeState>,
    on_action: ActionCallback,
    tokens: ThemeTokens,
}

impl VirtualTreeElement {
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<VirtualTreeState>,
        on_action: impl Fn(TreeAction, &mut Window, &mut App) + 'static,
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

impl IntoElement for VirtualTreeElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn kind_icon(kind: TreeNodeKind) -> IconName {
    match kind {
        TreeNodeKind::Connection => IconName::Plug,
        TreeNodeKind::Database => IconName::Database,
        TreeNodeKind::Schema => IconName::Layers,
        TreeNodeKind::Folder => IconName::Folder,
        TreeNodeKind::Table => IconName::Table,
        TreeNodeKind::View | TreeNodeKind::MaterializedView => IconName::Eye,
        TreeNodeKind::Function | TreeNodeKind::Procedure => IconName::Function,
        TreeNodeKind::Column => IconName::Format,
    }
}

/// Byte range of the first case-insensitive match of `needle_lower` in `label`.
fn match_range(label: &str, needle_lower: &str) -> Option<Range<usize>> {
    if needle_lower.is_empty() {
        return None;
    }
    // ASCII lower-casing keeps byte offsets valid in the original label.
    let start = label.to_ascii_lowercase().find(needle_lower)?;
    Some(start..start + needle_lower.len())
}

fn truncate_preview(text: &str, max_chars: usize) -> SharedString {
    if text.chars().count() <= max_chars {
        return SharedString::from(text.to_owned());
    }
    let mut out = String::with_capacity(max_chars + 3);
    for ch in text.chars().take(max_chars.saturating_sub(1)) {
        out.push(ch);
    }
    out.push('…');
    SharedString::from(out)
}

fn shape_truncated_line(
    text: &str,
    font_size: Pixels,
    font: gpui::Font,
    color: gpui::Hsla,
    max_width: f32,
    window: &mut Window,
) -> ShapedLine {
    let preview = truncate_preview(text, MAX_LABEL_PREVIEW_CHARS);
    let run = TextRun {
        len: preview.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window
        .text_system()
        .shape_line(preview.clone(), font_size, &[run], None);

    let shaped_w: f32 = shaped.width.into();
    if shaped_w <= max_width || max_width <= 12.0 {
        return shaped;
    }

    let ellipsis_budget = (max_width - 10.0).max(0.0);
    let mut cut = shaped
        .closest_index_for_x(px(ellipsis_budget))
        .min(preview.len().saturating_sub(1));
    while cut > 0 && !preview.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut truncated = String::with_capacity(cut + 3);
    truncated.push_str(&preview[..cut]);
    truncated.push('…');
    let truncated: SharedString = truncated.into();
    let run = TextRun {
        len: truncated.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(truncated, font_size, &[run], None)
}

impl Element for VirtualTreeElement {
    type RequestLayoutState = ();
    type PrepaintState = VirtualTreePrepaintState;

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
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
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

        self.state.update(cx, |state, _cx| {
            state.viewport_bounds = bounds;
            state.clamp_scroll();
        });

        VirtualTreePrepaintState { hitbox }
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
        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();

        let font_sans = tokens.sans_font();

        self.state.update(cx, |state, cx| {
            state.sync_cache_theme(tokens.theme_mode);
            state.frame_counter = state.frame_counter.wrapping_add(1);
            let frame_id = state.frame_counter;
            let width_px = bw.round().max(0.0) as u32;
            if state.last_viewport_width_px != width_px {
                state.last_viewport_width_px = width_px;
                state.clear_text_cache();
            }

            let rh = state.row_height_safe();
            let scroll_y = state.scroll_y;
            let indent_w = state.indent_width;
            let track_rect = state.scrollbar_track_rect();
            let thumb_rect = state.thumb_rect();
            let content_right = if track_rect.is_some() {
                ox + bw - state.scrollbar_width
            } else {
                ox + bw
            };
            let content_w = (content_right - ox).max(0.0);
            let visible = state.visible_range();

            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                // The tree sits on its own panel surface.
                window.paint_quad(fill(bounds, tokens.bg_panel));

                for row in visible {
                    let node = &state.nodes[row];
                    let row_y = oy + (row as f32 * rh) - scroll_y;
                    let is_selected = state.selected_id.as_ref() == Some(&node.id);
                    let is_hovered = state.hovered_index == Some(row);

                    if is_selected || is_hovered {
                        let mut quad = fill(
                            Bounds {
                                origin: point(px(ox + ROW_INSET), px(row_y)),
                                size: size(px((content_w - 2.0 * ROW_INSET).max(0.0)), px(rh)),
                            },
                            if is_selected {
                                tokens.bg_raised
                            } else {
                                tokens.bg_hover
                            },
                        );
                        quad.corner_radii = Corners::all(px(tokens.radius_md));
                        window.paint_quad(quad);
                    }

                    // 0. Indentation guides: one 1px `line` per ancestor level,
                    //    centred under that level's chevron.
                    for level in 0..node.depth {
                        let guide_x = ox
                            + ROW_PAD_LEFT
                            + (level as f32 * indent_w)
                            + (CHEVRON_WIDTH * 0.5).floor();
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(guide_x), px(row_y)),
                                size: size(px(1.0), px(rh)),
                            },
                            tokens.line,
                        ));
                    }

                    let chevron_x = ox + ROW_PAD_LEFT + (node.depth as f32 * indent_w);
                    let icon_x = chevron_x + CHEVRON_WIDTH + SLOT_GAP;
                    let label_x = icon_x + KIND_SLOT_WIDTH + SLOT_GAP * 1.5;
                    let kind = node.kind;
                    let square = |x: f32, side: f32| Bounds {
                        origin: point(px(x), px(row_y + (rh - side) * 0.5)),
                        size: size(px(side), px(side)),
                    };

                    // 1. Disclosure chevron
                    if node.expandable {
                        let name = if node.expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        };
                        paint_icon(
                            name,
                            square(
                                chevron_x + (CHEVRON_WIDTH - CHEVRON_GLYPH) * 0.5,
                                CHEVRON_GLYPH,
                            ),
                            tokens.ink_faint,
                            window,
                        );
                    } else if kind == TreeNodeKind::Connection {
                        // A disconnected connection has no children yet; a dimmed
                        // chevron keeps it on the same level as its schemas'
                        // chevrons and hints that it opens once connected.
                        paint_icon(
                            IconName::ChevronRight,
                            square(
                                chevron_x + (CHEVRON_WIDTH - CHEVRON_GLYPH) * 0.5,
                                CHEVRON_GLYPH,
                            ),
                            tokens.ink_faint.opacity(0.45),
                            window,
                        );
                    }

                    // 2. Status dot for connections, monochrome icon for objects
                    if let Some(status) = node.status {
                        let color = match status {
                            NodeStatus::Off => tokens.ink_faint,
                            NodeStatus::Busy => tokens.warning,
                            NodeStatus::On => tokens.add_ink,
                            NodeStatus::Error => tokens.danger,
                        };
                        let mut dot = fill(
                            square(icon_x + (KIND_SLOT_WIDTH - STATUS_DOT) * 0.5, STATUS_DOT),
                            color,
                        );
                        dot.corner_radii = Corners::all(px(STATUS_DOT * 0.5));
                        window.paint_quad(dot);
                    } else {
                        let color = if is_selected {
                            tokens.ink
                        } else {
                            tokens.ink_muted
                        };
                        paint_icon(
                            kind_icon(kind),
                            square(icon_x, KIND_SLOT_WIDTH),
                            color,
                            window,
                        );
                    }

                    // 3. Trailing "more" button and detail, shown on demand only
                    let mut right_edge = content_right - ROW_PAD_RIGHT;
                    if is_hovered && kind == TreeNodeKind::Connection {
                        right_edge -= MORE_WIDTH - SLOT_GAP;
                        paint_icon(
                            IconName::More,
                            square(right_edge + SLOT_GAP / 2.0, ICON_SIZE_SM),
                            tokens.ink_muted,
                            window,
                        );
                        right_edge -= SLOT_GAP;
                    }
                    let avail_total_w = (right_edge - label_x).max(0.0);
                    let mut label_avail_w = avail_total_w;

                    let show_detail = is_hovered || is_selected || node.loading;
                    if show_detail
                        && let Some(detail_text) = node.detail.clone()
                        && avail_total_w > MIN_LABEL_WIDTH + 24.0
                    {
                        let detail_max_w = ((avail_total_w - MIN_LABEL_WIDTH - 8.0)
                            .min(avail_total_w * 0.48))
                        .max(0.0);
                        if detail_max_w >= 16.0 {
                            let dkey = RowCacheKey {
                                row,
                                width_px: detail_max_w.round() as u32,
                                selected: false,
                            };
                            let entry = state.detail_cache.entry(dkey).or_insert_with(|| {
                                let shaped = shape_truncated_line(
                                    detail_text.as_ref(),
                                    px(tokens.text_sm),
                                    font_sans.clone(),
                                    tokens.ink_muted,
                                    detail_max_w,
                                    window,
                                );
                                CachedLine {
                                    line: shaped,
                                    last_used_frame: frame_id,
                                }
                            });
                            entry.last_used_frame = frame_id;
                            let dw = f32::from(entry.line.width).min(detail_max_w);
                            let detail_x = (right_edge - dw).max(label_x + MIN_LABEL_WIDTH);
                            let detail_clip = Bounds {
                                origin: point(px(detail_x), px(row_y)),
                                size: size(px((right_edge - detail_x).max(0.0)), px(rh)),
                            };
                            window.with_content_mask(
                                Some(ContentMask {
                                    bounds: detail_clip,
                                }),
                                |window| {
                                    let _ = entry.line.paint(
                                        point(px(detail_x), px(row_y)),
                                        px(rh),
                                        window,
                                        cx,
                                    );
                                },
                            );
                            label_avail_w = (detail_x - label_x - 8.0).max(0.0);
                        }
                    }

                    // 4. Primary label, with the filter match highlighted
                    if label_avail_w > 2.0 {
                        let lkey = RowCacheKey {
                            row,
                            width_px: label_avail_w.round() as u32,
                            selected: is_selected,
                        };
                        if !state.label_cache.contains_key(&lkey) {
                            let label_text = state.nodes[row].label.clone();
                            let label_color = tokens.ink;
                            let shaped = shape_truncated_line(
                                label_text.as_ref(),
                                px(tokens.text_md),
                                font_sans.clone(),
                                label_color,
                                label_avail_w,
                                window,
                            );
                            state.label_cache.insert(
                                lkey,
                                CachedLine {
                                    line: shaped,
                                    last_used_frame: frame_id,
                                },
                            );
                        }
                        let matched = match_range(&state.nodes[row].label, &state.highlight);
                        if let Some(entry) = state.label_cache.get_mut(&lkey) {
                            entry.last_used_frame = frame_id;
                            let label_clip = Bounds {
                                origin: point(px(label_x), px(row_y)),
                                size: size(px(label_avail_w), px(rh)),
                            };
                            window.with_content_mask(
                                Some(ContentMask { bounds: label_clip }),
                                |window| {
                                    if let Some(range) = matched {
                                        let from = entry.line.x_for_index(range.start);
                                        let to = entry.line.x_for_index(range.end);
                                        let mut mark = fill(
                                            Bounds {
                                                origin: point(
                                                    px(label_x) + from,
                                                    px(row_y + MATCH_INSET_Y),
                                                ),
                                                size: size(to - from, px(rh - 2.0 * MATCH_INSET_Y)),
                                            },
                                            tokens.accent_soft,
                                        );
                                        mark.corner_radii = Corners::all(px(tokens.radius_sm));
                                        window.paint_quad(mark);
                                    }
                                    let _ = entry.line.paint(
                                        point(px(label_x), px(row_y)),
                                        px(rh),
                                        window,
                                        cx,
                                    );
                                },
                            );
                        }
                    }
                }

                // 5. Custom vertical scrollbar (only when scrollable)
                if let (Some(track), Some(thumb)) = (track_rect, thumb_rect) {
                    window.paint_quad(fill(track, tokens.scrollbar_track()));
                    let thumb_color = if state.drag_thumb.is_some() {
                        tokens.scrollbar_thumb_active()
                    } else {
                        tokens.scrollbar_thumb()
                    };
                    let mut thumb_quad = fill(thumb, thumb_color);
                    thumb_quad.corner_radii = Corners::all(px(tokens.radius_sm));
                    window.paint_quad(thumb_quad);
                }
            });

            state.evict_cache_if_needed();
        });

        // Mouse event wiring
        let hitbox = prepaint.hitbox.clone();

        // Scroll wheel
        {
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                state.update(cx, |state, cx| {
                    let rh = state.row_height_safe();
                    let delta_y: f32 = match ev.delta {
                        ScrollDelta::Lines(lines) => lines.y * rh * 3.0,
                        ScrollDelta::Pixels(p) => p.y.into(),
                    };
                    let prev = state.scroll_y;
                    state.scroll_by(-delta_y);
                    let next_hover = state.hit_test_row(ev.position).map(|(row, _)| row);
                    let hover_changed = state.hovered_index != next_hover;
                    state.hovered_index = next_hover;
                    if (state.scroll_y - prev).abs() > f32::EPSILON || hover_changed {
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }

        // Mouse move: drag thumb or update hovered row
        {
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let pos = ev.position;
                let hovered = hitbox.is_hovered(window);
                state.update(cx, |state, cx| {
                    if let Some((start_y, start_scroll_y)) = state.drag_thumb {
                        if let Some(thumb) = state.thumb_rect() {
                            let px_y: f32 = pos.y.into();
                            let track_h = state.viewport_height();
                            let thumb_h: f32 = thumb.size.height.into();
                            let travel = (track_h - thumb_h).max(1.0);
                            let max_sy = state.max_scroll_y();
                            let delta_scroll = ((px_y - start_y) / travel) * max_sy;
                            state.scroll_y = start_scroll_y + delta_scroll;
                            state.clamp_scroll();
                            cx.notify();
                            window.refresh();
                        }
                        return;
                    }

                    let next_hover = if hovered {
                        state.hit_test_row(pos).map(|(row, _)| row)
                    } else {
                        None
                    };
                    if state.hovered_index != next_hover {
                        state.hovered_index = next_hover;
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }

        // Mouse down (left): scrollbar thumb/track first, then row/chevron hit test
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                let secondary = ev.button == MouseButton::Right;
                if phase != DispatchPhase::Bubble
                    || !(ev.button == MouseButton::Left || secondary)
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let pos = ev.position;
                let px_y: f32 = pos.y.into();
                let click_count = ev.click_count;

                let action = state.update(cx, |state, cx| {
                    if secondary {
                        let (row, _) = state.hit_test_row(pos)?;
                        let id = state.nodes[row].id.clone();
                        state.selected_id = Some(id.clone());
                        cx.notify();
                        window.refresh();
                        return Some(TreeAction::ContextMenu { id, position: pos });
                    }

                    if let Some(thumb) = state.thumb_rect()
                        && thumb.contains(&pos)
                    {
                        state.drag_thumb = Some((px_y, state.scroll_y));
                        cx.notify();
                        window.refresh();
                        return None;
                    }

                    if let Some(track) = state.scrollbar_track_rect()
                        && track.contains(&pos)
                    {
                        let track_y: f32 = track.origin.y.into();
                        let track_h: f32 = track.size.height.into();
                        let ratio = ((px_y - track_y) / track_h.max(1.0)).clamp(0.0, 1.0);
                        state.scroll_y = ratio * state.max_scroll_y();
                        state.clamp_scroll();
                        state.drag_thumb = Some((px_y, state.scroll_y));
                        cx.notify();
                        window.refresh();
                        return None;
                    }

                    if let Some((row, hit_chevron)) = state.hit_test_row(pos) {
                        let node_id = state.nodes[row].id.clone();
                        state.selected_id = Some(node_id.clone());
                        cx.notify();
                        window.refresh();

                        if state.hit_more(row, pos) {
                            Some(TreeAction::ContextMenu {
                                id: node_id,
                                position: pos,
                            })
                        } else if hit_chevron {
                            Some(TreeAction::ToggleExpand(node_id))
                        } else if click_count >= 2 {
                            Some(TreeAction::Activate(node_id))
                        } else {
                            Some(TreeAction::Select(node_id))
                        }
                    } else {
                        None
                    }
                });

                if let Some(action) = action {
                    (on_action)(action, window, cx);
                }
            });
        }

        // Mouse up: end scrollbar drag
        {
            let state = self.state.clone();
            window.on_mouse_event(move |_ev: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                state.update(cx, |state, cx| {
                    if state.drag_thumb.is_some() {
                        state.drag_thumb = None;
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_nodes(count: usize) -> Vec<TreeNode> {
        (0..count)
            .map(|i| TreeNode {
                id: SharedString::from(format!("node-{i}")),
                label: SharedString::from(format!("table_{i:05}")),
                detail: Some(SharedString::from(format!("~{} rows", i * 10))),
                kind: if i % 5 == 0 {
                    TreeNodeKind::Schema
                } else {
                    TreeNodeKind::Table
                },
                depth: (i % 4) as u16,
                expandable: i % 2 == 0,
                expanded: false,
                loading: false,
                status: None,
            })
            .collect()
    }

    fn viewport(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    #[test]
    fn visible_range_slices_10k_nodes_in_o1_at_top_middle_and_bottom() {
        let mut state = VirtualTreeState::new();
        let rh = DEFAULT_ROW_HEIGHT;
        state.viewport_bounds = viewport(0.0, 0.0, 280.0, 10.0 * rh); // exactly 10 rows tall
        state.set_nodes(make_nodes(10_000));

        assert_eq!(state.len(), 10_000);
        assert!(!state.is_empty());
        assert_eq!(state.total_height(), 10_000.0 * rh);
        assert_eq!(state.max_scroll_y(), 9_990.0 * rh);

        // Top
        assert_eq!(state.visible_range(), 0..10);

        // Partial offset exposes partially visible bottom row
        state.scroll_by(12.0);
        assert_eq!(state.visible_range(), 0..11);

        // Middle
        state.scroll_y = 5_000.0 * state.row_height;
        state.clamp_scroll();
        assert_eq!(state.visible_range(), 5_000..5_010);

        // Bottom
        state.scroll_y = state.max_scroll_y();
        assert_eq!(state.visible_range(), 9_990..10_000);
    }

    #[test]
    fn a_theme_change_drops_the_shaped_labels() {
        use ::tokens::Theme;
        let mut tree = VirtualTreeState::new();
        tree.sync_cache_theme(Theme::Light);
        assert_eq!(tree.cache_theme, Some(Theme::Light));
        tree.sync_cache_theme(Theme::Dark);
        assert_eq!(tree.cache_theme, Some(Theme::Dark));
        tree.invalidate_theme_cache();
        assert_eq!(tree.cache_theme, None);
        assert!(tree.label_cache.is_empty() && tree.detail_cache.is_empty());
    }

    #[test]
    fn clamp_scroll_scroll_by_and_scroll_to_index_behave_cleanly() {
        let mut state = VirtualTreeState::new();
        state.viewport_bounds = viewport(0.0, 0.0, 300.0, 240.0);
        state.set_nodes(make_nodes(10_500));

        // Clamp negative and NaN/overshoot
        state.scroll_y = -500.0;
        state.clamp_scroll();
        assert_eq!(state.scroll_y, 0.0);

        state.scroll_y = f32::NAN;
        state.clamp_scroll();
        assert_eq!(state.scroll_y, 0.0);

        state.scroll_by(999_999.0);
        assert_eq!(state.scroll_y, state.max_scroll_y());

        state.scroll_by(-999_999.0);
        assert_eq!(state.scroll_y, 0.0);

        // scroll_to_index brings target into visible_range
        state.scroll_to_index(7_500);
        assert!(state.visible_range().contains(&7_500));
        // Row 7500 sits at bottom of viewport
        let expected_bottom_scroll = (7_501.0 * state.row_height) - 240.0;
        assert_eq!(state.scroll_y, expected_bottom_scroll);

        // Already visible row does not jump
        let saved = state.scroll_y;
        state.scroll_to_index(7_495);
        assert_eq!(state.scroll_y, saved);

        // Scrolling back up places row at top of viewport
        state.scroll_to_index(42);
        assert!(state.visible_range().contains(&42));
        assert_eq!(state.scroll_y, 42.0 * state.row_height);
    }

    #[test]
    fn thumb_rect_proportions_and_visibility() {
        let mut state = VirtualTreeState::new();
        state.viewport_bounds = viewport(10.0, 20.0, 280.0, 260.0);

        // Fits in viewport -> no scrollbar
        state.set_nodes(make_nodes(5));
        assert!(state.thumb_rect().is_none());
        assert!(state.scrollbar_track_rect().is_none());

        // 20 rows in a 260px viewport -> thumb is track * track / content
        state.set_nodes(make_nodes(20));
        let top_thumb = state.thumb_rect().expect("scrollbar should be visible");
        let content = 20.0 * state.row_height;
        assert_eq!(f32::from(top_thumb.origin.y), 20.0);
        assert!((f32::from(top_thumb.size.height) - 260.0 * 260.0 / content).abs() < 1e-3);
        // The thumb is inset 2px inside the 12px (`space-3`) track.
        assert_eq!(
            f32::from(top_thumb.origin.x),
            10.0 + 280.0 - DEFAULT_SCROLLBAR_WIDTH + 2.0
        );
        assert_eq!(
            f32::from(top_thumb.size.width),
            DEFAULT_SCROLLBAR_WIDTH - 4.0
        );

        // Scrolled to bottom -> thumb ends at bottom of track
        state.scroll_y = state.max_scroll_y();
        let bottom_thumb = state.thumb_rect().expect("scrollbar should be visible");
        assert_eq!(
            f32::from(bottom_thumb.origin.y) + f32::from(bottom_thumb.size.height),
            20.0 + 260.0
        );

        // 10,000 rows -> thumb clamps to MIN_THUMB_HEIGHT
        state.set_nodes(make_nodes(10_000));
        let huge_thumb = state.thumb_rect().expect("scrollbar should be visible");
        assert_eq!(f32::from(huge_thumb.size.height), MIN_THUMB_HEIGHT);
    }

    #[test]
    fn hit_test_row_distinguishes_chevron_label_scrollbar_and_bounds() {
        let mut state = VirtualTreeState::new();
        state.viewport_bounds = viewport(10.0, 20.0, 280.0, 240.0);
        state.set_nodes(make_nodes(10_000));

        // Row 0: depth 0, expandable = true.
        // Chevron x is [10 + 8, 10 + 8 + 14) = [18, 32).
        assert_eq!(
            state.hit_test_row(point(px(22.0), px(25.0))),
            Some((0, true))
        );
        assert_eq!(
            state.hit_test_row(point(px(80.0), px(25.0))),
            Some((0, false))
        );

        // Row 1: depth 1, expandable = false -> chevron region still returns false
        let row1_chevron_x = 10.0 + ROW_PAD_LEFT + state.indent_width + 4.0;
        assert_eq!(
            state.hit_test_row(point(px(row1_chevron_x), px(20.0 + state.row_height + 5.0))),
            Some((1, false))
        );

        // Row 2: depth 2, expandable = true -> chevron shifted by 2 * indent_width
        let row2_chevron_x = 10.0 + ROW_PAD_LEFT + 2.0 * state.indent_width + 4.0;
        assert_eq!(
            state.hit_test_row(point(
                px(row2_chevron_x),
                px(20.0 + 2.0 * state.row_height + 5.0)
            )),
            Some((2, true))
        );
        // Left of row 2 chevron is not chevron
        assert_eq!(
            state.hit_test_row(point(px(20.0), px(20.0 + 2.0 * state.row_height + 5.0))),
            Some((2, false))
        );

        // Scrolled down 1000 rows
        state.scroll_y = 1000.0 * state.row_height;
        assert_eq!(
            state.hit_test_row(point(px(80.0), px(25.0))),
            Some((1000, false))
        );

        // Scrollbar area (x >= 10 + 280 - 12 = 278) returns None
        assert_eq!(state.hit_test_row(point(px(285.0), px(25.0))), None);

        // Out of viewport bounds returns None
        assert_eq!(state.hit_test_row(point(px(5.0), px(25.0))), None);
        assert_eq!(state.hit_test_row(point(px(80.0), px(15.0))), None);
        assert_eq!(state.hit_test_row(point(px(80.0), px(265.0))), None);
    }

    #[test]
    fn match_range_is_case_insensitive_and_keeps_byte_offsets() {
        assert_eq!(match_range("Balance", "bal"), Some(0..3));
        assert_eq!(match_range("données_ID", "id"), Some(9..11));
        assert_eq!(match_range("balance", ""), None);
        assert_eq!(match_range("balance", "zz"), None);
    }

    #[test]
    fn only_connection_rows_have_a_more_button() {
        let mut state = VirtualTreeState::new();
        state.viewport_bounds = viewport(0.0, 0.0, 250.0, 260.0);
        let mut nodes = make_nodes(2);
        nodes[0].kind = TreeNodeKind::Connection;
        state.set_nodes(nodes);
        let at_right = point(px(230.0), px(10.0));
        assert!(state.hit_more(0, at_right));
        assert!(!state.hit_more(1, at_right));
        assert!(!state.hit_more(0, point(px(60.0), px(10.0))));
    }

    #[test]
    fn set_nodes_clears_stale_hover_drag_and_clamps_scroll() {
        let mut state = VirtualTreeState::new();
        state.viewport_bounds = viewport(0.0, 0.0, 280.0, 240.0);
        state.set_nodes(make_nodes(10_000));

        state.scroll_y = 100_000.0;
        state.hovered_index = Some(4_200);
        state.drag_thumb = Some((50.0, 100_000.0));

        // Replace with small list that fits in viewport
        state.set_nodes(make_nodes(4));
        assert_eq!(state.hovered_index, None);
        assert_eq!(state.scroll_y, 0.0);
        assert_eq!(state.drag_thumb, None);
        assert_eq!(state.visible_range(), 0..4);

        // Point below last row returns None
        assert_eq!(
            state.hit_test_row(point(px(40.0), px(4.0 * state.row_height + 2.0))),
            None
        );
    }
}
