use std::collections::HashMap;
use std::panic::Location;
use std::time::Instant;

use gpui::{
    App, Bounds, ContentMask, DispatchPhase, Element, ElementId, Entity, Font, FontWeight,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId,
    Length, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    ScrollDelta, ScrollWheelEvent, ShapedLine, SharedString, Style, TextRun, Window, fill,
    hsla, point, px, rgb, size,
};

use crate::SpikeView;
use crate::storage::{CellKind, ResultTable};

pub const ROW_HEIGHT: f32 = 26.0;
pub const HEADER_HEIGHT: f32 = 30.0;
pub const ROW_NUM_WIDTH: f32 = 68.0;
pub const SCROLLBAR_THICKNESS: f32 = 12.0;
pub const MIN_COL_WIDTH: f32 = 72.0;
pub const DEFAULT_COL_WIDTH: f32 = 170.0;
pub const CELL_PAD_X: f32 = 10.0;
pub const MAX_PREVIEW_CHARS: usize = 160;
pub const PREFETCH_THRESHOLD_ROWS: usize = 200;
const MAX_SHAPE_CACHE_ENTRIES: usize = 1800;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DragMode {
    None,
    ResizeColumn {
        col: usize,
        start_x: f32,
        start_width: f32,
    },
    VScrollThumb {
        start_y: f32,
        start_scroll_y: f32,
    },
    HScrollThumb {
        start_x: f32,
        start_scroll_x: f32,
    },
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct CellCacheKey {
    row: usize,
    col: usize,
    width_px: u32,
}

struct CachedCell {
    line: ShapedLine,
    kind: CellKind,
    last_used_frame: u64,
}

pub struct GridState {
    pub scroll_y: f32,
    pub scroll_x: f32,
    pub col_widths: Vec<f32>,
    pub col_offsets: Vec<f32>,
    pub hovered_row: Option<usize>,
    pub selected_cell: Option<(usize, usize)>,
    pub drag_mode: DragMode,
    pub viewport_bounds: Bounds<Pixels>,
    frame_counter: u64,
    cell_cache: HashMap<CellCacheKey, CachedCell>,
    row_num_cache: HashMap<usize, (ShapedLine, u64)>,
    header_cache: HashMap<(usize, u32), ShapedLine>,
    scratch: String,
}

impl Default for GridState {
    fn default() -> Self {
        Self::new()
    }
}

impl GridState {
    pub fn new() -> Self {
        Self {
            scroll_y: 0.0,
            scroll_x: 0.0,
            col_widths: Vec::new(),
            col_offsets: vec![0.0],
            hovered_row: None,
            selected_cell: None,
            drag_mode: DragMode::None,
            viewport_bounds: Bounds::default(),
            frame_counter: 0,
            cell_cache: HashMap::with_capacity(MAX_SHAPE_CACHE_ENTRIES),
            row_num_cache: HashMap::with_capacity(256),
            header_cache: HashMap::with_capacity(64),
            scratch: String::with_capacity(256),
        }
    }

    pub fn reset_for_schema(&mut self, table: &ResultTable) {
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.hovered_row = None;
        self.selected_cell = None;
        self.drag_mode = DragMode::None;
        self.cell_cache.clear();
        self.row_num_cache.clear();
        self.header_cache.clear();

        self.col_widths = table
            .columns
            .iter()
            .map(|c| match c.type_name.as_str() {
                "bool" => 84.0,
                "int2" | "int4" => 96.0,
                "int8" | "float4" | "float8" | "numeric" => 124.0,
                "timestamptz" | "timestamp" => 210.0,
                "uuid" => 280.0,
                "jsonb" | "json" => 260.0,
                "bytea" => 136.0,
                _ => DEFAULT_COL_WIDTH,
            })
            .collect();
        self.rebuild_col_offsets();
    }

    pub fn clear(&mut self) {
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.col_widths.clear();
        self.col_offsets.clear();
        self.col_offsets.push(0.0);
        self.hovered_row = None;
        self.selected_cell = None;
        self.drag_mode = DragMode::None;
        self.cell_cache.clear();
        self.row_num_cache.clear();
        self.header_cache.clear();
    }

    pub fn rebuild_col_offsets(&mut self) {
        self.col_offsets.clear();
        self.col_offsets.reserve(self.col_widths.len() + 1);
        let mut acc = 0.0f32;
        self.col_offsets.push(0.0);
        for &w in &self.col_widths {
            acc += w;
            self.col_offsets.push(acc);
        }
    }

    #[inline]
    pub fn total_cols_width(&self) -> f32 {
        *self.col_offsets.last().unwrap_or(&0.0)
    }

    #[inline]
    pub fn total_rows_height(&self, row_count: usize) -> f32 {
        row_count as f32 * ROW_HEIGHT
    }

    #[inline]
    pub fn body_width(&self) -> f32 {
        let w: f32 = self.viewport_bounds.size.width.into();
        (w - ROW_NUM_WIDTH - SCROLLBAR_THICKNESS).max(1.0)
    }

    #[inline]
    pub fn body_height(&self) -> f32 {
        let h: f32 = self.viewport_bounds.size.height.into();
        (h - HEADER_HEIGHT - SCROLLBAR_THICKNESS).max(1.0)
    }

    pub fn max_scroll_y(&self, row_count: usize) -> f32 {
        (self.total_rows_height(row_count) - self.body_height()).max(0.0)
    }

    pub fn max_scroll_x(&self) -> f32 {
        (self.total_cols_width() - self.body_width()).max(0.0)
    }

    pub fn clamp_scroll(&mut self, row_count: usize) {
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y(row_count));
        self.scroll_x = self.scroll_x.clamp(0.0, self.max_scroll_x());
    }

    pub fn visible_row_range(&self, row_count: usize) -> (usize, usize) {
        if row_count == 0 {
            return (0, 0);
        }
        let start = (self.scroll_y / ROW_HEIGHT).floor().max(0.0) as usize;
        let end = ((self.scroll_y + self.body_height()) / ROW_HEIGHT)
            .ceil()
            .max(0.0) as usize;
        (start.min(row_count), end.min(row_count))
    }

    pub fn visible_col_range(&self) -> (usize, usize) {
        let col_count = self.col_widths.len();
        if col_count == 0 {
            return (0, 0);
        }
        let left = self.scroll_x;
        let right = self.scroll_x + self.body_width();

        let start = match self
            .col_offsets
            .binary_search_by(|off| off.total_cmp(&left))
        {
            Ok(i) => i.min(col_count - 1),
            Err(i) => i.saturating_sub(1).min(col_count - 1),
        };
        let end = match self
            .col_offsets
            .binary_search_by(|off| off.total_cmp(&right))
        {
            Ok(i) => i.min(col_count),
            Err(i) => i.min(col_count),
        };
        (start, end.max(start + 1).min(col_count))
    }

    pub fn resize_column(&mut self, col: usize, new_width: f32) {
        if col >= self.col_widths.len() {
            return;
        }
        let clamped = new_width.clamp(MIN_COL_WIDTH, 900.0);
        if (self.col_widths[col] - clamped).abs() < 0.5 {
            return;
        }
        self.col_widths[col] = clamped;
        self.rebuild_col_offsets();
        // Hanya invalidate cache kolom yang di-resize
        self.cell_cache.retain(|k, _| k.col != col);
        self.header_cache.retain(|(c, _), _| *c != col);
    }

    fn evict_cache_if_needed(&mut self) {
        if self.cell_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.cell_cache
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.cell_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
                self.cell_cache.clear();
            }
        }
        if self.row_num_cache.len() > 256 {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.row_num_cache.retain(|_, (_, last)| *last >= cutoff);
        }
    }

    fn v_thumb_rect(&self, row_count: usize) -> Bounds<Pixels> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let w: f32 = self.viewport_bounds.size.width.into();
        let track_x = ox + w - SCROLLBAR_THICKNESS;
        let track_y = oy + HEADER_HEIGHT;
        let track_h = self.body_height();

        let total_h = self.total_rows_height(row_count).max(1.0);
        let thumb_h = ((track_h / total_h) * track_h).clamp(28.0, track_h);
        let max_sy = self.max_scroll_y(row_count);
        let ratio = if max_sy > 0.0 {
            self.scroll_y / max_sy
        } else {
            0.0
        };
        let thumb_y = track_y + ratio * (track_h - thumb_h);

        Bounds {
            origin: point(px(track_x + 2.0), px(thumb_y)),
            size: size(px(SCROLLBAR_THICKNESS - 4.0), px(thumb_h)),
        }
    }

    fn h_thumb_rect(&self) -> Bounds<Pixels> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let h: f32 = self.viewport_bounds.size.height.into();
        let track_x = ox + ROW_NUM_WIDTH;
        let track_y = oy + h - SCROLLBAR_THICKNESS;
        let track_w = self.body_width();

        let total_w = self.total_cols_width().max(1.0);
        let thumb_w = ((track_w / total_w) * track_w).clamp(32.0, track_w);
        let max_sx = self.max_scroll_x();
        let ratio = if max_sx > 0.0 {
            self.scroll_x / max_sx
        } else {
            0.0
        };
        let thumb_x = track_x + ratio * (track_w - thumb_w);

        Bounds {
            origin: point(px(thumb_x), px(track_y + 2.0)),
            size: size(px(thumb_w), px(SCROLLBAR_THICKNESS - 4.0)),
        }
    }

    fn hit_column_divider(&self, pos: Point<Pixels>) -> Option<usize> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();

        if px_y < oy || px_y > oy + HEADER_HEIGHT {
            return None;
        }
        let (start_col, end_col) = self.visible_col_range();
        for col in start_col..end_col {
            let right_edge = ox + ROW_NUM_WIDTH + self.col_offsets[col + 1] - self.scroll_x;
            if (px_x - right_edge).abs() <= 5.0 {
                return Some(col);
            }
        }
        None
    }

    fn hit_cell(&self, pos: Point<Pixels>, row_count: usize) -> Option<(usize, usize)> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let x: f32 = pos.x.into();
        let y: f32 = pos.y.into();

        if x < ox + ROW_NUM_WIDTH
            || x > ox + ROW_NUM_WIDTH + self.body_width()
            || y < oy + HEADER_HEIGHT
            || y > oy + HEADER_HEIGHT + self.body_height()
        {
            return None;
        }
        let row = ((y - (oy + HEADER_HEIGHT) + self.scroll_y) / ROW_HEIGHT).floor() as usize;
        if row >= row_count {
            return None;
        }
        let content_x = x - (ox + ROW_NUM_WIDTH) + self.scroll_x;
        let col = match self
            .col_offsets
            .binary_search_by(|off| off.total_cmp(&content_x))
        {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        if col < self.col_widths.len() {
            Some((row, col))
        } else {
            None
        }
    }
}

/// Custom GPUI Element: mem-bypass Taffy untuk seluruh body grid agar stabil di 90 fps.
pub struct VirtualGridElement {
    view: Entity<SpikeView>,
}

impl VirtualGridElement {
    pub fn new(view: Entity<SpikeView>) -> Self {
        Self { view }
    }
}

pub struct GridPrepaintState {
    hitbox: Hitbox,
}

impl IntoElement for VirtualGridElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for VirtualGridElement {
    type RequestLayoutState = ();
    type PrepaintState = GridPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name("invoke-db-virtual-grid".into()))
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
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
        style.size.width = Length::Definite(gpui::DefiniteLength::Fraction(1.0));
        style.size.height = Length::Definite(gpui::DefiniteLength::Fraction(1.0));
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

        self.view.update(cx, |this, _cx| {
            this.grid.viewport_bounds = bounds;
            let row_count = this.table.row_count();
            this.grid.clamp_scroll(row_count);
            let (_, end_row) = this.grid.visible_row_range(row_count);
            this.maybe_prefetch(end_row);
        });

        GridPrepaintState { hitbox }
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
        let paint_start = Instant::now();

        let font_ui = Font {
            family: "Segoe UI".into(),
            features: Default::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: Default::default(),
        };
        let font_header = Font {
            family: "Segoe UI".into(),
            features: Default::default(),
            fallbacks: None,
            weight: FontWeight::SEMIBOLD,
            style: Default::default(),
        };
        let font_mono = Font {
            family: "Consolas".into(),
            features: Default::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: Default::default(),
        };

        let bg_base = rgb(0x111318);
        let bg_zebra = rgb(0x151820);
        let bg_hover = rgb(0x1e2432);
        let bg_selected = rgb(0x253552);
        let bg_header = rgb(0x181b22);
        let bg_gutter = rgb(0x14171e);
        let border_col = rgb(0x232836);
        let border_strong = rgb(0x31384a);
        let track_bg = rgb(0x14171e);
        let thumb_bg = rgb(0x3b4459);

        let text_primary: Hsla = rgb(0xe4e8f1).into();
        let text_number: Hsla = rgb(0x8ecae6).into();
        let text_bool: Hsla = rgb(0xb8a1ff).into();
        let text_blob: Hsla = rgb(0xf4a261).into();
        let text_null: Hsla = hsla(0.6, 0.12, 0.48, 0.85);
        let text_muted: Hsla = rgb(0x7d879b).into();
        let text_header: Hsla = rgb(0xcbd3e3).into();

        // Latar dasar area grid
        window.paint_quad(fill(bounds, bg_base));

        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();

        self.view.update(cx, |this, cx| {
            this.grid.frame_counter += 1;
            let frame_id = this.grid.frame_counter;
            let row_count = this.table.row_count();
            let col_count = this.table.col_count();
            let body_w = this.grid.body_width();
            let body_h = this.grid.body_height();

            if col_count == 0 {
                // Empty state
                let msg: SharedString = "Klik 'Mock 1M' untuk uji langsung 90fps, atau 'PG 1M' (butuh DATABASE_URL)".into();
                let run = TextRun {
                    len: msg.len(),
                    font: font_ui.clone(),
                    color: text_muted,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window
                    .text_system()
                    .shape_line(msg, px(13.0), &[run], None);
                let _ = line.paint(
                    point(px(ox + 24.0), px(oy + 24.0)),
                    px(20.0),
                    window,
                    cx,
                );
            } else {
                let (start_row, end_row) = this.grid.visible_row_range(row_count);
                let (start_col, end_col) = this.grid.visible_col_range();
                let scroll_x = this.grid.scroll_x;
                let scroll_y = this.grid.scroll_y;
                let hovered_row = this.grid.hovered_row;
                let selected_cell = this.grid.selected_cell;

                // 1. Body rows + cells (clipped ke area data)
                let body_clip = Bounds {
                    origin: point(px(ox + ROW_NUM_WIDTH), px(oy + HEADER_HEIGHT)),
                    size: size(px(body_w), px(body_h)),
                };
                window.with_content_mask(Some(ContentMask { bounds: body_clip }), |window| {
                    for row in start_row..end_row {
                        let row_y = oy + HEADER_HEIGHT + (row as f32 * ROW_HEIGHT) - scroll_y;
                        let row_bg = if hovered_row == Some(row) {
                            bg_hover
                        } else if row % 2 == 1 {
                            bg_zebra
                        } else {
                            bg_base
                        };
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(ox + ROW_NUM_WIDTH), px(row_y)),
                                size: size(px(body_w), px(ROW_HEIGHT)),
                            },
                            row_bg,
                        ));

                        // Garis horizontal tipis
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(ox + ROW_NUM_WIDTH), px(row_y + ROW_HEIGHT - 1.0)),
                                size: size(px(body_w), px(1.0)),
                            },
                            border_col,
                        ));

                        for col in start_col..end_col {
                            let col_w = this.grid.col_widths[col];
                            let cell_x = ox + ROW_NUM_WIDTH + this.grid.col_offsets[col] - scroll_x;

                            if selected_cell == Some((row, col)) {
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(cell_x), px(row_y)),
                                        size: size(px(col_w), px(ROW_HEIGHT - 1.0)),
                                    },
                                    bg_selected,
                                ));
                            }

                            let key = CellCacheKey {
                                row,
                                col,
                                width_px: col_w.round() as u32,
                            };

                            if !this.grid.cell_cache.contains_key(&key) {
                                let kind = this.table.format_cell_preview(
                                    row,
                                    col,
                                    &mut this.grid.scratch,
                                    MAX_PREVIEW_CHARS,
                                );
                                let color = match kind {
                                    CellKind::Null => text_null,
                                    CellKind::Number => text_number,
                                    CellKind::Bool => text_bool,
                                    CellKind::Blob => text_blob,
                                    CellKind::Text => text_primary,
                                };
                                let font = match kind {
                                    CellKind::Number | CellKind::Bool | CellKind::Blob => {
                                        font_mono.clone()
                                    }
                                    _ => font_ui.clone(),
                                };
                                let text: SharedString = this.grid.scratch.clone().into();
                                let run = TextRun {
                                    len: text.len(),
                                    font,
                                    color,
                                    background_color: None,
                                    underline: None,
                                    strikethrough: None,
                                };
                                let shaped = window
                                    .text_system()
                                    .shape_line(text, px(12.5), &[run], None);
                                this.grid.cell_cache.insert(
                                    key,
                                    CachedCell {
                                        line: shaped,
                                        kind,
                                        last_used_frame: frame_id,
                                    },
                                );
                            }

                            if let Some(entry) = this.grid.cell_cache.get_mut(&key) {
                                entry.last_used_frame = frame_id;
                                let cell_clip = Bounds {
                                    origin: point(px(cell_x + 4.0), px(row_y)),
                                    size: size(px((col_w - 8.0).max(0.0)), px(ROW_HEIGHT)),
                                };
                                let text_w: f32 = entry.line.width.into();
                                let draw_x = if entry.kind == CellKind::Number
                                    && text_w + CELL_PAD_X * 2.0 < col_w
                                {
                                    cell_x + col_w - CELL_PAD_X - text_w
                                } else {
                                    cell_x + CELL_PAD_X
                                };
                                window.with_content_mask(
                                    Some(ContentMask { bounds: cell_clip }),
                                    |window| {
                                        let _ = entry.line.paint(
                                            point(px(draw_x), px(row_y + 4.0)),
                                            px(ROW_HEIGHT - 6.0),
                                            window,
                                            cx,
                                        );
                                    },
                                );
                            }
                        }
                    }

                    // Garis vertikal kolom
                    for col in start_col..end_col {
                        let right_x =
                            ox + ROW_NUM_WIDTH + this.grid.col_offsets[col + 1] - scroll_x;
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(right_x - 1.0), px(oy + HEADER_HEIGHT)),
                                size: size(px(1.0), px(body_h)),
                            },
                            border_col,
                        ));
                    }
                });

                // 2. Row number gutter (kiri, sticky horizontal)
                let gutter_clip = Bounds {
                    origin: point(px(ox), px(oy + HEADER_HEIGHT)),
                    size: size(px(ROW_NUM_WIDTH), px(body_h)),
                };
                window.paint_quad(fill(gutter_clip, bg_gutter));
                window.with_content_mask(Some(ContentMask { bounds: gutter_clip }), |window| {
                    for row in start_row..end_row {
                        let row_y = oy + HEADER_HEIGHT + (row as f32 * ROW_HEIGHT) - scroll_y;
                        if hovered_row == Some(row) {
                            window.paint_quad(fill(
                                Bounds {
                                    origin: point(px(ox), px(row_y)),
                                    size: size(px(ROW_NUM_WIDTH), px(ROW_HEIGHT)),
                                },
                                bg_hover,
                            ));
                        }
                        if !this.grid.row_num_cache.contains_key(&row) {
                            let num_str: SharedString = (row + 1).to_string().into();
                            let run = TextRun {
                                len: num_str.len(),
                                font: font_mono.clone(),
                                color: text_muted,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            let shaped = window
                                .text_system()
                                .shape_line(num_str, px(11.5), &[run], None);
                            this.grid.row_num_cache.insert(row, (shaped, frame_id));
                        }
                        if let Some((shaped, last)) = this.grid.row_num_cache.get_mut(&row) {
                            *last = frame_id;
                            let tw: f32 = shaped.width.into();
                            let _ = shaped.paint(
                                point(px(ox + ROW_NUM_WIDTH - 10.0 - tw), px(row_y + 5.0)),
                                px(ROW_HEIGHT - 8.0),
                                window,
                                cx,
                            );
                        }
                    }
                });
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox + ROW_NUM_WIDTH - 1.0), px(oy)),
                        size: size(px(1.0), px(bh - SCROLLBAR_THICKNESS)),
                    },
                    border_strong,
                ));

                // 3. Sticky header bar (atas)
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox), px(oy)),
                        size: size(px(bw), px(HEADER_HEIGHT)),
                    },
                    bg_header,
                ));
                // Corner `#`
                let corner_label: SharedString = "#".into();
                let corner_run = TextRun {
                    len: 1,
                    font: font_header.clone(),
                    color: text_muted,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let corner_line =
                    window
                        .text_system()
                        .shape_line(corner_label, px(12.0), &[corner_run], None);
                let _ = corner_line.paint(
                    point(px(ox + ROW_NUM_WIDTH - 18.0), px(oy + 7.0)),
                    px(16.0),
                    window,
                    cx,
                );

                let header_clip = Bounds {
                    origin: point(px(ox + ROW_NUM_WIDTH), px(oy)),
                    size: size(px(body_w), px(HEADER_HEIGHT)),
                };
                window.with_content_mask(Some(ContentMask { bounds: header_clip }), |window| {
                    for col in start_col..end_col {
                        let col_w = this.grid.col_widths[col];
                        let cell_x = ox + ROW_NUM_WIDTH + this.grid.col_offsets[col] - scroll_x;
                        let hkey = (col, col_w.round() as u32);
                        if !this.grid.header_cache.contains_key(&hkey) {
                            let meta = &this.table.columns[col];
                            let full: SharedString =
                                format!("{}  {}", meta.name, meta.type_name).into();
                            let name_len = meta.name.len();
                            let runs = [
                                TextRun {
                                    len: name_len,
                                    font: font_header.clone(),
                                    color: text_header,
                                    background_color: None,
                                    underline: None,
                                    strikethrough: None,
                                },
                                TextRun {
                                    len: full.len() - name_len,
                                    font: font_mono.clone(),
                                    color: text_muted,
                                    background_color: None,
                                    underline: None,
                                    strikethrough: None,
                                },
                            ];
                            let shaped = window
                                .text_system()
                                .shape_line(full, px(12.0), &runs, None);
                            this.grid.header_cache.insert(hkey, shaped);
                        }

                        if let Some(line) = this.grid.header_cache.get(&hkey) {
                            let cclip = Bounds {
                                origin: point(px(cell_x + 4.0), px(oy)),
                                size: size(px((col_w - 8.0).max(0.0)), px(HEADER_HEIGHT)),
                            };
                            window.with_content_mask(
                                Some(ContentMask { bounds: cclip }),
                                |window| {
                                    let _ = line.paint(
                                        point(px(cell_x + CELL_PAD_X), px(oy + 7.0)),
                                        px(16.0),
                                        window,
                                        cx,
                                    );
                                },
                            );
                        }

                        // Resize divider handle
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(cell_x + col_w - 1.0), px(oy + 5.0)),
                                size: size(px(1.0), px(HEADER_HEIGHT - 10.0)),
                            },
                            border_strong,
                        ));
                    }
                });

                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox), px(oy + HEADER_HEIGHT - 1.0)),
                        size: size(px(bw), px(1.0)),
                    },
                    border_strong,
                ));

                // 4. Custom Scrollbars (mouse-draggable)
                // Vertical track & thumb
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox + bw - SCROLLBAR_THICKNESS), px(oy + HEADER_HEIGHT)),
                        size: size(px(SCROLLBAR_THICKNESS), px(body_h)),
                    },
                    track_bg,
                ));
                let vthumb = this.grid.v_thumb_rect(row_count);
                window.paint_quad(fill(vthumb, thumb_bg));

                // Horizontal track & thumb
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox), px(oy + bh - SCROLLBAR_THICKNESS)),
                        size: size(px(bw), px(SCROLLBAR_THICKNESS)),
                    },
                    track_bg,
                ));
                let hthumb = this.grid.h_thumb_rect();
                window.paint_quad(fill(hthumb, thumb_bg));

                this.grid.evict_cache_if_needed();
            }

            // Catat metrik performa frame & cold start
            let paint_ms = paint_start.elapsed().as_secs_f64() * 1000.0;
            this.metrics.record_first_paint_if_needed();
            this.metrics.record_frame(paint_ms);
            this.finish_ttfr_paint_if_pending();
        });

        // 5. Mouse listeners langsung di Element::paint (mouse-first, nol node Taffy tambahan)
        let hitbox = prepaint.hitbox.clone();

        // Scroll wheel (vertikal + Shift untuk horizontal)
        {
            let view = self.view.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                let delta = match ev.delta {
                    ScrollDelta::Lines(lines) => point(px(lines.x * 42.0), px(lines.y * ROW_HEIGHT * 3.0)),
                    ScrollDelta::Pixels(p) => p,
                };
                let dx: f32 = delta.x.into();
                let dy: f32 = delta.y.into();

                view.update(cx, |this, cx| {
                    let row_count = this.table.row_count();
                    if ev.modifiers.shift {
                        this.grid.scroll_x -= dy;
                    } else {
                        this.grid.scroll_y -= dy;
                        this.grid.scroll_x -= dx;
                    }
                    this.grid.clamp_scroll(row_count);
                    let (_, end_row) = this.grid.visible_row_range(row_count);
                    this.maybe_prefetch(end_row);
                    cx.notify();
                });
            });
        }

        // Mouse down: resize kolom, drag scrollbar thumb, klik track, atau pilih sel
        {
            let view = self.view.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || ev.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let pos = ev.position;
                view.update(cx, |this, cx| {
                    let row_count = this.table.row_count();
                    let px_x: f32 = pos.x.into();
                    let px_y: f32 = pos.y.into();

                    if let Some(col) = this.grid.hit_column_divider(pos) {
                        this.grid.drag_mode = DragMode::ResizeColumn {
                            col,
                            start_x: px_x,
                            start_width: this.grid.col_widths[col],
                        };
                        cx.notify();
                        return;
                    }

                    let vthumb = this.grid.v_thumb_rect(row_count);
                    if vthumb.contains(&pos) {
                        this.grid.drag_mode = DragMode::VScrollThumb {
                            start_y: px_y,
                            start_scroll_y: this.grid.scroll_y,
                        };
                        cx.notify();
                        return;
                    }

                    let hthumb = this.grid.h_thumb_rect();
                    if hthumb.contains(&pos) {
                        this.grid.drag_mode = DragMode::HScrollThumb {
                            start_x: px_x,
                            start_scroll_x: this.grid.scroll_x,
                        };
                        cx.notify();
                        return;
                    }

                    // Klik langsung di vertical scrollbar track -> lompat ke posisi tersebut
                    let ox: f32 = this.grid.viewport_bounds.origin.x.into();
                    let oy: f32 = this.grid.viewport_bounds.origin.y.into();
                    let bw: f32 = this.grid.viewport_bounds.size.width.into();
                    if px_x >= ox + bw - SCROLLBAR_THICKNESS && px_y >= oy + HEADER_HEIGHT {
                        let ratio =
                            ((px_y - (oy + HEADER_HEIGHT)) / this.grid.body_height()).clamp(0.0, 1.0);
                        this.grid.scroll_y = ratio * this.grid.max_scroll_y(row_count);
                        this.grid.clamp_scroll(row_count);
                        let (_, end_row) = this.grid.visible_row_range(row_count);
                        this.maybe_prefetch(end_row);
                        cx.notify();
                        return;
                    }

                    if let Some(cell) = this.grid.hit_cell(pos, row_count) {
                        this.grid.selected_cell = Some(cell);
                        cx.notify();
                    }
                });
            });
        }

        // Mouse move: drag resize / scrollbar thumb atau update hover row
        {
            let view = self.view.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let pos = ev.position;
                let hovered = hitbox.is_hovered(window);
                view.update(cx, |this, cx| {
                    let row_count = this.table.row_count();
                    let px_x: f32 = pos.x.into();
                    let px_y: f32 = pos.y.into();

                    match this.grid.drag_mode {
                        DragMode::ResizeColumn {
                            col,
                            start_x,
                            start_width,
                        } => {
                            this.grid.resize_column(col, start_width + (px_x - start_x));
                            this.grid.clamp_scroll(row_count);
                            cx.notify();
                        }
                        DragMode::VScrollThumb {
                            start_y,
                            start_scroll_y,
                        } => {
                            let track_h = this.grid.body_height();
                            let thumb_h: f32 = this.grid.v_thumb_rect(row_count).size.height.into();
                            let travel = (track_h - thumb_h).max(1.0);
                            let max_sy = this.grid.max_scroll_y(row_count);
                            let delta_scroll = ((px_y - start_y) / travel) * max_sy;
                            this.grid.scroll_y = start_scroll_y + delta_scroll;
                            this.grid.clamp_scroll(row_count);
                            let (_, end_row) = this.grid.visible_row_range(row_count);
                            this.maybe_prefetch(end_row);
                            cx.notify();
                        }
                        DragMode::HScrollThumb {
                            start_x,
                            start_scroll_x,
                        } => {
                            let track_w = this.grid.body_width();
                            let thumb_w: f32 = this.grid.h_thumb_rect().size.width.into();
                            let travel = (track_w - thumb_w).max(1.0);
                            let max_sx = this.grid.max_scroll_x();
                            let delta_scroll = ((px_x - start_x) / travel) * max_sx;
                            this.grid.scroll_x = start_scroll_x + delta_scroll;
                            this.grid.clamp_scroll(row_count);
                            cx.notify();
                        }
                        DragMode::None => {
                            let next_hover = if hovered {
                                this.grid.hit_cell(pos, row_count).map(|(r, _)| r)
                            } else {
                                None
                            };
                            if this.grid.hovered_row != next_hover {
                                this.grid.hovered_row = next_hover;
                                cx.notify();
                            }
                        }
                    }
                });
            });
        }

        // Mouse up: akhiri drag
        {
            let view = self.view.clone();
            window.on_mouse_event(move |_ev: &MouseUpEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                view.update(cx, |this, cx| {
                    if this.grid.drag_mode != DragMode::None {
                        this.grid.drag_mode = DragMode::None;
                        cx.notify();
                    }
                });
            });
        }
    }
}
