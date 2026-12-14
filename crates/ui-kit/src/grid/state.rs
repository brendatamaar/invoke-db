//! Pure + GPUI-bound state for [`crate::grid::VirtualGridElement`]:
//! 2D virtualization math, column width heuristics & resizing, `ShapedLine`
//! viewport LRU caches, prefetch & memory budget guards, inline edit buffer,
//! edit overlays (`Q2`), and FK hit-testing.

use std::collections::HashMap;

use db_core::storage::{CellKind, ColumnMeta, ResultPage, ResultTable, sanitize_and_truncate};
use gpui::{Bounds, FocusHandle, Pixels, Point, ShapedLine, point, px, size};

use super::{
    CellOverride, FkColumnHint, GRID_DEFAULT_MEMORY_CAP_BYTES, GRID_DEFAULT_MEMORY_WARNING_BYTES,
    GRID_HEADER_HEIGHT, GRID_PREFETCH_THRESHOLD_ROWS, GRID_ROW_HEIGHT, GRID_ROW_NUM_WIDTH,
    GRID_SCROLLBAR_THICKNESS, GridAction, InlineEditBuffer, MemoryStatus, RowVisualState,
};

pub const GRID_MIN_COL_WIDTH: f32 = 72.0;
pub const GRID_MAX_COL_WIDTH: f32 = 900.0;
pub const GRID_DEFAULT_COL_WIDTH: f32 = 170.0;
pub const GRID_CELL_PAD_X: f32 = 10.0;
pub const GRID_MAX_PREVIEW_CHARS: usize = 160;
pub const GRID_FK_BUTTON_WIDTH: f32 = 22.0;
pub const GRID_BANNER_HEIGHT: f32 = 24.0;
pub(super) const MAX_SHAPE_CACHE_ENTRIES: usize = 1800;
pub(super) const MAX_ROW_NUM_CACHE_ENTRIES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum DragMode {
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
pub(super) struct CellCacheKey {
    pub row: usize,
    pub col: usize,
    pub width_px: u32,
    pub overlay_gen: u64,
}

pub(super) struct CachedCell {
    pub line: ShapedLine,
    pub kind: CellKind,
    pub last_used_frame: u64,
}

/// Pure + GPUI-bound 2D virtualized grid state.
pub struct VirtualGridState {
    table: ResultTable,
    pub eof: bool,
    pub fetch_in_flight: bool,
    pub memory_warning_bytes: usize,
    pub memory_cap_bytes: usize,
    pub scroll_y: f32,
    pub scroll_x: f32,
    pub col_widths: Vec<f32>,
    pub col_offsets: Vec<f32>,
    pub hovered_row: Option<usize>,
    pub selected_cell: Option<(usize, usize)>,
    pub viewport_bounds: Bounds<Pixels>,
    pub can_inline_edit: bool,

    pub(super) hovered_fk_cell: Option<(usize, usize)>,
    pub(super) drag_mode: DragMode,
    pub(super) focus_handle: Option<FocusHandle>,
    pub(super) row_states: HashMap<usize, RowVisualState>,
    pub(super) cell_overrides: HashMap<(usize, usize), CellOverride>,
    pub(super) inserted_rows: Vec<Vec<Option<String>>>,
    pub(super) fk_columns: HashMap<usize, FkColumnHint>,
    pub(super) editing_cell: Option<InlineEditBuffer>,

    pub(super) frame_counter: u64,
    pub(super) overlay_generation: u64,
    pub(super) cell_cache: HashMap<CellCacheKey, CachedCell>,
    pub(super) row_num_cache: HashMap<(usize, RowVisualState), (ShapedLine, u64)>,
    pub(super) header_cache: HashMap<(usize, u32, bool), ShapedLine>,
    pub(super) fk_glyph_cache: Option<ShapedLine>,
    /// The theme the shaped caches were painted with.
    pub(super) cache_theme: Option<::tokens::Theme>,
    pub(super) scratch: String,
}

impl Default for VirtualGridState {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualGridState {
    pub fn new() -> Self {
        Self {
            table: ResultTable::new(),
            eof: true,
            fetch_in_flight: false,
            memory_warning_bytes: GRID_DEFAULT_MEMORY_WARNING_BYTES,
            memory_cap_bytes: GRID_DEFAULT_MEMORY_CAP_BYTES,
            scroll_y: 0.0,
            scroll_x: 0.0,
            col_widths: Vec::new(),
            col_offsets: vec![0.0],
            hovered_row: None,
            selected_cell: None,
            viewport_bounds: Bounds::default(),
            can_inline_edit: false,
            hovered_fk_cell: None,
            drag_mode: DragMode::None,
            focus_handle: None,
            row_states: HashMap::new(),
            cell_overrides: HashMap::new(),
            inserted_rows: Vec::new(),
            fk_columns: HashMap::new(),
            editing_cell: None,
            frame_counter: 0,
            overlay_generation: 0,
            cell_cache: HashMap::with_capacity(MAX_SHAPE_CACHE_ENTRIES),
            row_num_cache: HashMap::with_capacity(256),
            header_cache: HashMap::with_capacity(64),
            fk_glyph_cache: None,
            cache_theme: None,
            scratch: String::with_capacity(256),
        }
    }

    /// Smart initial column width heuristic based on Postgres `type_name`.
    pub fn initial_column_width(type_name: &str) -> f32 {
        match type_name.to_ascii_lowercase().as_str() {
            "bool" | "boolean" => 84.0,
            "int2" | "int4" | "smallint" | "integer" | "int" => 96.0,
            "int8" | "bigint" | "float4" | "float8" | "real" | "double precision" | "numeric"
            | "decimal" | "money" => 124.0,
            "date" | "time" | "timetz" => 130.0,
            "timestamptz"
            | "timestamp"
            | "timestamp with time zone"
            | "timestamp without time zone" => 210.0,
            "uuid" => 280.0,
            "jsonb" | "json" => 260.0,
            "bytea" => 136.0,
            _ => GRID_DEFAULT_COL_WIDTH,
        }
    }

    pub fn table(&self) -> &ResultTable {
        &self.table
    }

    pub fn set_focus_handle(&mut self, handle: FocusHandle) {
        self.focus_handle = Some(handle);
    }

    pub fn focus_handle(&self) -> Option<&FocusHandle> {
        self.focus_handle.as_ref()
    }

    pub fn set_schema(&mut self, columns: Vec<ColumnMeta>) {
        self.col_widths = columns
            .iter()
            .map(|c| Self::initial_column_width(&c.type_name))
            .collect();
        self.rebuild_col_offsets();
        self.table.set_schema(columns);
        self.eof = false;
        self.fetch_in_flight = false;
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.hovered_row = None;
        self.hovered_fk_cell = None;
        self.selected_cell = None;
        self.drag_mode = DragMode::None;
        self.editing_cell = None;
        self.row_states.clear();
        self.cell_overrides.clear();
        self.inserted_rows.clear();
        self.invalidate_all_caches();
    }

    pub fn push_page(&mut self, page: ResultPage, eof: bool) {
        let had_inserted = !self.inserted_rows.is_empty();
        self.table.push_page(page);
        self.eof = eof;
        self.fetch_in_flight = false;
        // If draft inserted rows existed, their virtual row indices shifted.
        if had_inserted {
            self.bump_overlay_generation();
        }
    }

    pub fn set_fetch_in_flight(&mut self, in_flight: bool) {
        self.fetch_in_flight = in_flight;
    }

    pub fn clear(&mut self) {
        self.table.clear();
        self.eof = true;
        self.fetch_in_flight = false;
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.col_widths.clear();
        self.col_offsets.clear();
        self.col_offsets.push(0.0);
        self.hovered_row = None;
        self.hovered_fk_cell = None;
        self.selected_cell = None;
        self.drag_mode = DragMode::None;
        self.row_states.clear();
        self.cell_overrides.clear();
        self.inserted_rows.clear();
        self.fk_columns.clear();
        self.editing_cell = None;
        self.invalidate_all_caches();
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
    pub fn total_row_count(&self) -> usize {
        self.table.row_count() + self.inserted_rows.len()
    }

    #[inline]
    pub fn inserted_row_count(&self) -> usize {
        self.inserted_rows.len()
    }

    pub fn memory_status(&self) -> MemoryStatus {
        let bytes = self.table.memory_bytes();
        if bytes >= self.memory_cap_bytes {
            MemoryStatus::CapReached { bytes }
        } else if bytes >= self.memory_warning_bytes {
            MemoryStatus::Warning { bytes }
        } else {
            MemoryStatus::Normal
        }
    }

    #[inline]
    pub fn banner_height(&self) -> f32 {
        match self.memory_status() {
            MemoryStatus::Normal => 0.0,
            MemoryStatus::Warning { .. } | MemoryStatus::CapReached { .. } => GRID_BANNER_HEIGHT,
        }
    }

    pub fn should_prefetch(&self, visible_end_row: usize) -> bool {
        if self.eof
            || self.fetch_in_flight
            || matches!(self.memory_status(), MemoryStatus::CapReached { .. })
        {
            return false;
        }
        let remaining = self.table.row_count().saturating_sub(visible_end_row);
        remaining < GRID_PREFETCH_THRESHOLD_ROWS
    }

    /// Check whether the current viewport requires prefetching the next page;
    /// if so, marks `fetch_in_flight = true` and returns `true`.
    pub fn maybe_trigger_prefetch(&mut self) -> bool {
        let (_, end_row) = self.visible_row_range();
        if self.should_prefetch(end_row) {
            self.fetch_in_flight = true;
            true
        } else {
            false
        }
    }

    pub fn set_fk_columns(&mut self, links: Vec<FkColumnHint>) {
        self.fk_columns = links.into_iter().map(|h| (h.col_index, h)).collect();
        self.header_cache.clear();
        self.bump_overlay_generation();
    }

    pub fn fk_column(&self, col: usize) -> Option<&FkColumnHint> {
        self.fk_columns.get(&col)
    }

    pub fn set_can_inline_edit(&mut self, allowed: bool) {
        self.can_inline_edit = allowed;
        if !allowed {
            self.editing_cell = None;
        }
    }

    pub fn set_edit_overlay(
        &mut self,
        row_states: HashMap<usize, RowVisualState>,
        cell_overrides: HashMap<(usize, usize), CellOverride>,
        inserted_rows: Vec<Vec<Option<String>>>,
    ) {
        self.row_states = row_states;
        self.cell_overrides = cell_overrides;
        self.inserted_rows = inserted_rows;
        self.bump_overlay_generation();
        self.clamp_scroll();
    }

    pub fn row_visual_state(&self, row: usize) -> RowVisualState {
        if let Some(&state) = self.row_states.get(&row) {
            return state;
        }
        if row >= self.table.row_count() && row < self.total_row_count() {
            RowVisualState::Inserted
        } else {
            RowVisualState::Clean
        }
    }

    pub fn cell_override(&self, row: usize, col: usize) -> Option<&CellOverride> {
        self.cell_overrides.get(&(row, col))
    }

    pub fn start_inline_edit(&mut self, row: usize, col: usize, initial: String, is_null: bool) {
        self.editing_cell = Some(InlineEditBuffer {
            row,
            col,
            text: initial,
            is_null,
        });
    }

    pub fn cancel_inline_edit(&mut self) {
        self.editing_cell = None;
    }

    /// Cancel the active inline edit buffer and return `Some(GridAction::CancelInlineEdit)`
    /// if an edit was active.
    pub fn cancel_inline_edit_buffer(&mut self) -> Option<GridAction> {
        self.editing_cell
            .take()
            .map(|_| GridAction::CancelInlineEdit)
    }

    /// Push a single printable character to the active inline edit buffer.
    /// If the buffer was `NULL`, switches it to non-NULL starting with `ch`.
    pub fn edit_push_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        let Some(buf) = self.editing_cell.as_mut() else {
            return false;
        };
        if buf.is_null {
            buf.is_null = false;
            buf.text.clear();
        }
        buf.text.push(ch);
        true
    }

    /// Push a string slice (filtering out control chars/newlines) into the active edit buffer.
    pub fn edit_push_str(&mut self, s: &str) -> bool {
        let mut changed = false;
        for ch in s.chars() {
            if self.edit_push_char(ch) {
                changed = true;
            }
        }
        changed
    }

    /// Remove the last character from the active inline edit buffer.
    /// If the buffer was `NULL`, switches it to an empty non-NULL string.
    pub fn edit_backspace(&mut self) -> bool {
        let Some(buf) = self.editing_cell.as_mut() else {
            return false;
        };
        if buf.is_null {
            buf.is_null = false;
            buf.text.clear();
            return true;
        }
        buf.text.pop().is_some()
    }

    /// Toggle `NULL` state on the active inline edit buffer.
    pub fn edit_toggle_null(&mut self) -> bool {
        let Some(buf) = self.editing_cell.as_mut() else {
            return false;
        };
        buf.is_null = !buf.is_null;
        true
    }

    /// Commit and clear the active inline edit buffer, returning `GridAction::CommitInlineEdit`.
    pub fn commit_inline_edit_buffer(&mut self) -> Option<GridAction> {
        let buf = self.editing_cell.take()?;
        let value = if buf.is_null { None } else { Some(buf.text) };
        Some(GridAction::CommitInlineEdit {
            row: buf.row,
            col: buf.col,
            value,
        })
    }

    pub fn editing_cell(&self) -> Option<&InlineEditBuffer> {
        self.editing_cell.as_ref()
    }

    pub fn selected_cell(&self) -> Option<(usize, usize)> {
        self.selected_cell
    }

    /// Fast allocation-free NULL check across overlays, draft inserted rows, and server pages.
    pub fn cell_is_null(&self, row: usize, col: usize) -> bool {
        if let Some(ov) = self.cell_overrides.get(&(row, col)) {
            return ov.is_null;
        }
        if row >= self.table.row_count() {
            let draft_idx = row - self.table.row_count();
            return self
                .inserted_rows
                .get(draft_idx)
                .and_then(|r| r.get(col))
                .is_none_or(Option::is_none);
        }
        let Some((page_idx, local_row)) = self.table.locate_row(row) else {
            return true;
        };
        self.table.pages()[page_idx]
            .columns
            .get(col)
            .is_none_or(|column| column.is_null(local_row))
    }

    pub fn cell_full_value(&self, row: usize, col: usize) -> Option<String> {
        if let Some(ov) = self.cell_overrides.get(&(row, col)) {
            return if ov.is_null {
                None
            } else {
                Some(ov.display_text.clone())
            };
        }
        if row >= self.table.row_count() {
            let draft_idx = row - self.table.row_count();
            return self
                .inserted_rows
                .get(draft_idx)
                .and_then(|r| r.get(col))
                .and_then(Clone::clone);
        }
        self.table.full_value_text(row, col)
    }

    pub fn cell_raw_bytes(&self, row: usize, col: usize) -> Option<&[u8]> {
        if row >= self.table.row_count() {
            return None;
        }
        self.table.raw_bytes(row, col)
    }

    #[inline]
    pub fn total_cols_width(&self) -> f32 {
        *self.col_offsets.last().unwrap_or(&0.0)
    }

    #[inline]
    pub fn total_rows_height(&self) -> f32 {
        self.total_row_count() as f32 * GRID_ROW_HEIGHT
    }

    #[inline]
    pub fn body_width(&self) -> f32 {
        let w: f32 = self.viewport_bounds.size.width.into();
        (w - GRID_ROW_NUM_WIDTH - GRID_SCROLLBAR_THICKNESS).max(0.0)
    }

    #[inline]
    pub fn body_height(&self) -> f32 {
        let h: f32 = self.viewport_bounds.size.height.into();
        (h - GRID_HEADER_HEIGHT - GRID_SCROLLBAR_THICKNESS - self.banner_height()).max(0.0)
    }

    #[inline]
    pub fn max_scroll_y(&self) -> f32 {
        (self.total_rows_height() - self.body_height()).max(0.0)
    }

    #[inline]
    pub fn max_scroll_x(&self) -> f32 {
        (self.total_cols_width() - self.body_width()).max(0.0)
    }

    pub fn clamp_scroll(&mut self) {
        if !self.scroll_y.is_finite() {
            self.scroll_y = 0.0;
        }
        if !self.scroll_x.is_finite() {
            self.scroll_x = 0.0;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y());
        self.scroll_x = self.scroll_x.clamp(0.0, self.max_scroll_x());
    }

    pub fn scroll_by(&mut self, delta_x: f32, delta_y: f32) {
        self.scroll_x += delta_x;
        self.scroll_y += delta_y;
        self.clamp_scroll();
    }

    /// Scroll minimally so that `(row, col)` is visible in the viewport.
    pub fn scroll_to_cell(&mut self, row: usize, col: usize) {
        let row_count = self.total_row_count();
        if row_count > 0 {
            let r = row.min(row_count - 1);
            let top = r as f32 * GRID_ROW_HEIGHT;
            let bottom = top + GRID_ROW_HEIGHT;
            let bh = self.body_height();
            if bh <= 0.0 || top < self.scroll_y {
                self.scroll_y = top;
            } else if bottom > self.scroll_y + bh {
                self.scroll_y = bottom - bh;
            }
        }
        if col < self.col_widths.len() && self.col_offsets.len() == self.col_widths.len() + 1 {
            let left = self.col_offsets[col];
            let right = self.col_offsets[col + 1];
            let bw = self.body_width();
            if bw <= 0.0 || left < self.scroll_x {
                self.scroll_x = left;
            } else if right > self.scroll_x + bw {
                self.scroll_x = right - bw;
            }
        }
        self.clamp_scroll();
    }

    /// O(1) visible row range `[start, end)` clamped to `total_row_count()`.
    pub fn visible_row_range(&self) -> (usize, usize) {
        let row_count = self.total_row_count();
        let bh = self.body_height();
        if row_count == 0 || bh <= 0.0 {
            return (0, 0);
        }
        let start = (self.scroll_y / GRID_ROW_HEIGHT).floor().max(0.0) as usize;
        let end = ((self.scroll_y + bh) / GRID_ROW_HEIGHT).ceil().max(0.0) as usize;
        let start = start.min(row_count);
        let end = end.min(row_count).max(start);
        (start, end)
    }

    /// O(log C) binary-search visible column range `[start, end)` using prefix-sum `col_offsets`.
    pub fn visible_col_range(&self) -> (usize, usize) {
        let col_count = self.col_widths.len();
        let bw = self.body_width();
        if col_count == 0 || bw <= 0.0 || self.col_offsets.len() != col_count + 1 {
            return (0, 0);
        }
        let left = self.scroll_x;
        let right = self.scroll_x + bw;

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

    /// Resize column `col` to `new_width` (clamped to `[72.0, 900.0]`), rebuilding
    /// `col_offsets` and invalidating ONLY cache entries belonging to `col`.
    pub fn resize_column(&mut self, col: usize, new_width: f32) {
        if col >= self.col_widths.len() {
            return;
        }
        let clamped = new_width.clamp(GRID_MIN_COL_WIDTH, GRID_MAX_COL_WIDTH);
        if (self.col_widths[col] - clamped).abs() < 0.5 {
            return;
        }
        self.col_widths[col] = clamped;
        self.rebuild_col_offsets();
        self.cell_cache.retain(|k, _| k.col != col);
        self.header_cache.retain(|(c, _, _), _| *c != col);
        self.clamp_scroll();
    }

    /// Hit-test a point in window coordinates against the grid body, returning
    /// `Some((row, col, hit_fk_badge))`.
    ///
    /// `hit_fk_badge` is `true` only when `col` is registered in `fk_columns`,
    /// the cell value is non-NULL, and `pos.x` falls inside the rightmost
    /// `GRID_FK_BUTTON_WIDTH` (~22 px) of that cell.
    pub fn hit_test_cell_and_fk(&self, pos: Point<Pixels>) -> Option<(usize, usize, bool)> {
        let row_count = self.total_row_count();
        let col_count = self.col_widths.len();
        let bw = self.body_width();
        let bh = self.body_height();
        if row_count == 0
            || col_count == 0
            || bw <= 0.0
            || bh <= 0.0
            || self.col_offsets.len() != col_count + 1
        {
            return None;
        }

        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let x: f32 = pos.x.into();
        let y: f32 = pos.y.into();

        let body_left = ox + GRID_ROW_NUM_WIDTH;
        let body_top = oy + GRID_HEADER_HEIGHT;
        if x < body_left || x >= body_left + bw || y < body_top || y >= body_top + bh {
            return None;
        }

        let rel_y = y - body_top + self.scroll_y;
        if rel_y < 0.0 {
            return None;
        }
        let row = (rel_y / GRID_ROW_HEIGHT).floor() as usize;
        if row >= row_count {
            return None;
        }

        let content_x = x - body_left + self.scroll_x;
        if content_x < 0.0 || content_x >= self.total_cols_width() {
            return None;
        }
        let col = match self
            .col_offsets
            .binary_search_by(|off| off.total_cmp(&content_x))
        {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        if col >= col_count {
            return None;
        }

        let has_fk = self.fk_columns.contains_key(&col) && !self.cell_is_null(row, col);
        let cell_right = body_left + self.col_offsets[col + 1] - self.scroll_x;
        let hit_fk = has_fk && x >= (cell_right - GRID_FK_BUTTON_WIDTH) && x < cell_right;

        Some((row, col, hit_fk))
    }

    pub(super) fn hit_column_divider(&self, pos: Point<Pixels>) -> Option<usize> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();

        if px_y < oy || px_y > oy + GRID_HEADER_HEIGHT {
            return None;
        }
        let (start_col, end_col) = self.visible_col_range();
        for col in start_col..end_col {
            let right_edge = ox + GRID_ROW_NUM_WIDTH + self.col_offsets[col + 1] - self.scroll_x;
            if (px_x - right_edge).abs() <= 5.0 {
                return Some(col);
            }
        }
        None
    }

    pub(super) fn v_track_rect(&self) -> Bounds<Pixels> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let w: f32 = self.viewport_bounds.size.width.into();
        Bounds {
            origin: point(
                px(ox + w - GRID_SCROLLBAR_THICKNESS),
                px(oy + GRID_HEADER_HEIGHT),
            ),
            size: size(px(GRID_SCROLLBAR_THICKNESS), px(self.body_height())),
        }
    }

    pub(super) fn v_thumb_rect(&self) -> Bounds<Pixels> {
        let track = self.v_track_rect();
        let track_x: f32 = track.origin.x.into();
        let track_y: f32 = track.origin.y.into();
        let track_h = self.body_height().max(1.0);

        let total_h = self.total_rows_height().max(1.0);
        let min_thumb = 28.0_f32.min(track_h);
        let thumb_h = ((track_h / total_h) * track_h).clamp(min_thumb, track_h);
        let max_sy = self.max_scroll_y();
        let ratio = if max_sy > 0.0 {
            (self.scroll_y / max_sy).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = track_y + ratio * (track_h - thumb_h);

        Bounds {
            origin: point(px(track_x + 2.0), px(thumb_y)),
            size: size(px((GRID_SCROLLBAR_THICKNESS - 4.0).max(2.0)), px(thumb_h)),
        }
    }

    pub(super) fn h_track_rect(&self) -> Bounds<Pixels> {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let h: f32 = self.viewport_bounds.size.height.into();
        Bounds {
            origin: point(
                px(ox + GRID_ROW_NUM_WIDTH),
                px(oy + h - GRID_SCROLLBAR_THICKNESS),
            ),
            size: size(px(self.body_width()), px(GRID_SCROLLBAR_THICKNESS)),
        }
    }

    pub(super) fn h_thumb_rect(&self) -> Bounds<Pixels> {
        let track = self.h_track_rect();
        let track_x: f32 = track.origin.x.into();
        let track_y: f32 = track.origin.y.into();
        let track_w = self.body_width().max(1.0);

        let total_w = self.total_cols_width().max(1.0);
        let min_thumb = 32.0_f32.min(track_w);
        let thumb_w = ((track_w / total_w) * track_w).clamp(min_thumb, track_w);
        let max_sx = self.max_scroll_x();
        let ratio = if max_sx > 0.0 {
            (self.scroll_x / max_sx).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_x = track_x + ratio * (track_w - thumb_w);

        Bounds {
            origin: point(px(thumb_x), px(track_y + 2.0)),
            size: size(px(thumb_w), px((GRID_SCROLLBAR_THICKNESS - 4.0).max(2.0))),
        }
    }

    pub(super) fn infer_column_kind(&self, col: usize) -> CellKind {
        let Some(meta) = self.table.columns().get(col) else {
            return CellKind::Text;
        };
        match meta.type_name.to_ascii_lowercase().as_str() {
            "bool" | "boolean" => CellKind::Bool,
            "int2" | "int4" | "int8" | "smallint" | "integer" | "int" | "bigint" | "float4"
            | "float8" | "real" | "double precision" | "numeric" | "decimal" | "money" => {
                CellKind::Number
            }
            "bytea" => CellKind::Blob,
            _ => CellKind::Text,
        }
    }

    /// Format cell `(row, col)` into `self.scratch` (respecting `cell_overrides` and
    /// `inserted_rows`), returning `(CellKind, is_dirty)`.
    pub(super) fn format_cell_into_scratch(
        &mut self,
        row: usize,
        col: usize,
        max_chars: usize,
    ) -> (CellKind, bool) {
        self.scratch.clear();
        if let Some(ov) = self.cell_overrides.get(&(row, col)) {
            if ov.is_null {
                self.scratch.push_str("NULL");
                return (CellKind::Null, ov.is_dirty);
            }
            let display = ov.display_text.clone();
            let dirty = ov.is_dirty;
            let kind = self.infer_column_kind(col);
            sanitize_and_truncate(&display, max_chars, &mut self.scratch);
            return (kind, dirty);
        }

        if row >= self.table.row_count() {
            let draft_idx = row - self.table.row_count();
            let draft_val = self
                .inserted_rows
                .get(draft_idx)
                .and_then(|r| r.get(col))
                .and_then(|v| v.as_ref())
                .cloned();
            if let Some(text) = draft_val {
                let kind = self.infer_column_kind(col);
                sanitize_and_truncate(&text, max_chars, &mut self.scratch);
                return (kind, false);
            }
            self.scratch.push_str("NULL");
            return (CellKind::Null, false);
        }

        let kind = self
            .table
            .format_cell_into(row, col, max_chars, &mut self.scratch);
        (kind, false)
    }

    pub(super) fn evict_cache_if_needed(&mut self) {
        if self.cell_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.cell_cache
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.cell_cache.len() > MAX_SHAPE_CACHE_ENTRIES {
                self.cell_cache.clear();
            }
        }
        if self.row_num_cache.len() > MAX_ROW_NUM_CACHE_ENTRIES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.row_num_cache.retain(|_, (_, last)| *last >= cutoff);
            if self.row_num_cache.len() > MAX_ROW_NUM_CACHE_ENTRIES {
                self.row_num_cache.clear();
            }
        }
    }

    fn bump_overlay_generation(&mut self) {
        self.overlay_generation = self.overlay_generation.wrapping_add(1);
        self.cell_cache.clear();
        self.row_num_cache.clear();
    }

    fn invalidate_all_caches(&mut self) {
        self.overlay_generation = self.overlay_generation.wrapping_add(1);
        self.cell_cache.clear();
        self.row_num_cache.clear();
        self.header_cache.clear();
    }

    /// Drops every shaped cell, header, row number and the FK glyph, so the
    /// next paint reshapes with the current theme's colours. Paint also
    /// does this by itself when its tokens' theme differs from the cache's.
    pub fn invalidate_theme_cache(&mut self) {
        self.invalidate_all_caches();
        self.fk_glyph_cache = None;
        self.cache_theme = None;
    }

    /// Drops the caches when `theme` is not the one they were shaped with.
    pub(super) fn sync_cache_theme(&mut self, theme: ::tokens::Theme) {
        if self.cache_theme != Some(theme) {
            self.invalidate_theme_cache();
            self.cache_theme = Some(theme);
        }
    }

    #[cfg(test)]
    pub(super) fn cache_entry_counts(&self) -> (usize, usize, usize) {
        (
            self.cell_cache.len(),
            self.row_num_cache.len(),
            self.header_cache.len(),
        )
    }
}
