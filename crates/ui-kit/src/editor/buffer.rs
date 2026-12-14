//! Rope-backed SQL editor state with incremental `B1` lexing, bounded undo/redo,
//! UTF-8 safe cursor navigation, UTF-16 `EntityInputHandler` IME support,
//! viewport virtualization math, and `ShapedLine` viewport cache storage.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use db_core::schema::SchemaCache;
use db_sql::{LineCache, Token};
use gpui::{
    App, Bounds, Context, EntityInputHandler, FocusHandle, Pixels, Point, ShapedLine,
    UTF16Selection, Window, point, px, size,
};
use ropey::Rope;

use crate::editor::SqlEditorAction;

/// One code line: the `code` style line height (20px, equal to `row-diff`).
pub const DEFAULT_LINE_HEIGHT: f32 = ::tokens::TEXT_CODE.line_height;
/// Scrollbar track width (`space-3`, as in Invoke Git).
pub const DEFAULT_SCROLLBAR_WIDTH: f32 = ::tokens::SPACE_3;
/// Gutter padding around line numbers (`space-3`).
pub const GUTTER_PAD_LEFT: f32 = ::tokens::SPACE_3;
pub const GUTTER_PAD_RIGHT: f32 = ::tokens::SPACE_3;
/// Gap between the gutter divider and the text (`space-3`).
pub const TEXT_PAD_LEFT: f32 = ::tokens::SPACE_3;
pub const TEXT_PAD_RIGHT: f32 = ::tokens::SPACE_6;
pub const EDITOR_PAD_TOP: f32 = ::tokens::SPACE_2;
pub const EDITOR_PAD_BOTTOM: f32 = ::tokens::SPACE_6;
pub(crate) const MIN_THUMB_HEIGHT: f32 = ::tokens::SPACE_6;
pub(crate) const MAX_SHAPED_LINES: usize = 512;
pub(crate) const MAX_GUTTER_LINES: usize = 512;
const MAX_UNDO_ENTRIES: usize = 500;
const APPROX_CHAR_WIDTH_FALLBACK: f32 = 7.8;

pub(crate) type EditorActionCallback = Rc<dyn Fn(SqlEditorAction, &mut Window, &mut App)>;

#[derive(Debug, Clone)]
struct EditRecord {
    start: usize,
    old_text: String,
    new_text: String,
    before_cursor: usize,
    before_anchor: usize,
    after_cursor: usize,
    after_anchor: usize,
    before_revision: u64,
    after_revision: u64,
}

pub(crate) struct CachedShapedLine {
    pub(crate) line: ShapedLine,
    pub(crate) schema_gen: u64,
    pub(crate) context_hash: u64,
    pub(crate) last_used_frame: u64,
}

pub(crate) struct CachedGutterLine {
    pub(crate) line: ShapedLine,
    pub(crate) last_used_frame: u64,
}

/// Pure + GPUI-bound SQL editor buffer state.
pub struct SqlEditorState {
    pub(crate) rope: Rope,
    pub(crate) line_cache: LineCache,
    schema_cache: Option<Arc<SchemaCache>>,
    pub(crate) schema_generation: u64,
    focus_handle: Option<FocusHandle>,

    cursor: usize,
    anchor: usize,
    preferred_col: Option<usize>,
    marked_range: Option<Range<usize>>,

    dirty: bool,
    revision: u64,
    clean_revision: Option<u64>,
    undo_stack: VecDeque<EditRecord>,
    redo_stack: Vec<EditRecord>,

    // Viewport & scrolling state updated during prepaint/paint.
    pub(crate) viewport_bounds: Bounds<Pixels>,
    pub(crate) scroll_y: f32,
    pub(crate) scroll_x: f32,
    pub(crate) line_height: f32,
    pub(crate) scrollbar_width: f32,
    pub(crate) approx_char_width: f32,
    pub(crate) cursor_screen_position: Option<Point<Pixels>>,

    // Interactive mouse drag states.
    pub(crate) drag_thumb: Option<(f32, f32)>,
    pub(crate) dragging_selection: bool,

    // Per-line ShapedLine viewport cache + frame LRU tracking.
    pub(crate) frame_counter: u64,
    pub(crate) shaped_lines: HashMap<usize, CachedShapedLine>,
    pub(crate) gutter_lines: HashMap<(usize, bool), CachedGutterLine>,
    /// The theme the shaped-line caches were painted with; a paint with a
    /// different theme drops them so no old colours linger.
    pub(crate) cache_theme: Option<::tokens::Theme>,

    // Deferred action callback wired during `SqlEditorElement::paint` so IME
    // commits (`EntityInputHandler`) notify the host view cleanly.
    pub(crate) action_callback: Option<EditorActionCallback>,
}

impl SqlEditorState {
    pub fn new(focus_handle: FocusHandle, initial_text: &str) -> Self {
        let mut s = Self::new_headless(initial_text);
        s.focus_handle = Some(focus_handle);
        s
    }

    pub fn new_headless(initial_text: &str) -> Self {
        let rope = Rope::from_str(initial_text);
        let line_cache = LineCache::build(&rope);
        Self {
            rope,
            line_cache,
            schema_cache: None,
            schema_generation: 0,
            focus_handle: None,
            cursor: 0,
            anchor: 0,
            preferred_col: None,
            marked_range: None,
            dirty: false,
            revision: 0,
            clean_revision: Some(0),
            undo_stack: VecDeque::with_capacity(64),
            redo_stack: Vec::new(),
            viewport_bounds: Bounds::default(),
            scroll_y: 0.0,
            scroll_x: 0.0,
            line_height: DEFAULT_LINE_HEIGHT,
            scrollbar_width: DEFAULT_SCROLLBAR_WIDTH,
            approx_char_width: APPROX_CHAR_WIDTH_FALLBACK,
            cursor_screen_position: None,
            drag_thumb: None,
            dragging_selection: false,
            frame_counter: 0,
            shaped_lines: HashMap::with_capacity(128),
            gutter_lines: HashMap::with_capacity(128),
            cache_theme: None,
            action_callback: None,
        }
    }

    pub fn focus_handle(&self) -> Option<&FocusHandle> {
        self.focus_handle.as_ref()
    }

    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    pub fn selection_range(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn selected_text(&self) -> Option<String> {
        let range = self.selection_range();
        if range.is_empty() {
            return None;
        }
        let start_char = self.rope.byte_to_char(range.start);
        let end_char = self.rope.byte_to_char(range.end);
        Some(self.rope.slice(start_char..end_char).to_string())
    }

    pub fn cursor_line_col(&self) -> (usize, usize) {
        let line = self.rope.byte_to_line(self.cursor);
        let line_start_char = self.rope.line_to_char(line);
        let cursor_char = self.rope.byte_to_char(self.cursor);
        (line, cursor_char.saturating_sub(line_start_char))
    }

    pub fn line_cache(&self) -> &LineCache {
        &self.line_cache
    }

    pub fn merged_tokens(&self) -> Vec<Token> {
        self.line_cache.tokens()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.clean_revision = Some(self.revision);
        self.dirty = false;
    }

    pub fn cursor_screen_position(&self) -> Option<Point<Pixels>> {
        self.cursor_screen_position
    }

    /// Cursor position relative to the editor's top-left corner (for overlays
    /// positioned inside the editor's own container).
    pub fn cursor_local_position(&self) -> Option<Point<Pixels>> {
        self.cursor_screen_position
            .map(|p| p - self.viewport_bounds.origin)
    }

    /// Width of the editor as last laid out.
    pub fn viewport_pixel_width(&self) -> Pixels {
        self.viewport_bounds.size.width
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub fn set_schema_cache(&mut self, schema: Option<Arc<SchemaCache>>) {
        self.schema_cache = schema;
        self.schema_generation = self.schema_generation.wrapping_add(1);
        self.shaped_lines.clear();
    }

    /// Drops every shaped line (code and gutter), so the next paint reshapes
    /// with the current theme's colours. Paint also does this by itself
    /// when the theme it is given differs from the one the cache holds.
    pub fn invalidate_theme_cache(&mut self) {
        self.shaped_lines.clear();
        self.gutter_lines.clear();
        self.cache_theme = None;
    }

    /// Drops the caches when `theme` is not the one they were shaped with.
    pub(crate) fn sync_cache_theme(&mut self, theme: ::tokens::Theme) {
        if self.cache_theme != Some(theme) {
            self.invalidate_theme_cache();
            self.cache_theme = Some(theme);
        }
    }

    pub fn schema_cache(&self) -> Option<&Arc<SchemaCache>> {
        self.schema_cache.as_ref()
    }

    /// Replaces the entire buffer, resets undo/redo history, and marks clean.
    pub fn load_text(&mut self, text: &str) {
        self.rope = Rope::from_str(text);
        self.line_cache = LineCache::build(&self.rope);
        self.cursor = 0;
        self.anchor = 0;
        self.preferred_col = None;
        self.marked_range = None;
        self.revision = 0;
        self.clean_revision = Some(0);
        self.dirty = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.scroll_y = 0.0;
        self.scroll_x = 0.0;
        self.cursor_screen_position = None;
        self.drag_thumb = None;
        self.dragging_selection = false;
        self.shaped_lines.clear();
        self.gutter_lines.clear();
    }

    /// Replaces the whole document as an undoable edit (used e.g. by Format SQL).
    pub fn replace_all(&mut self, text: &str) {
        let len = self.rope.len_bytes();
        self.replace_byte_range(0..len, text);
    }

    /// Replaces `range` (clamped to valid UTF-8 char boundaries) with `replacement`,
    /// incrementally updating `LineCache` via `LineCache::apply_edit` and pushing
    /// an undo entry.
    pub fn replace_byte_range(&mut self, range: Range<usize>, replacement: &str) {
        let start = self.clamp_to_char_boundary(range.start);
        let end = self.clamp_to_char_boundary(range.end).max(start);

        let before_cursor = self.cursor;
        let before_anchor = self.anchor;

        let start_char = self.rope.byte_to_char(start);
        let end_char = self.rope.byte_to_char(end);
        let old_text = self.rope.slice(start_char..end_char).to_string();

        if old_text == replacement {
            let new_pos = start + replacement.len();
            self.cursor = new_pos;
            self.anchor = new_pos;
            self.preferred_col = None;
            self.marked_range = None;
            return;
        }

        self.apply_raw_edit(start, end, replacement);

        let new_pos = start + replacement.len();
        self.cursor = new_pos;
        self.anchor = new_pos;
        self.preferred_col = None;
        self.marked_range = None;

        // If the invalidated redo branch contained the saved clean revision,
        // that clean revision is no longer reachable via undo/redo.
        if let Some(clean_rev) = self.clean_revision
            && self
                .redo_stack
                .iter()
                .any(|r| r.after_revision == clean_rev)
        {
            self.clean_revision = None;
        }
        self.redo_stack.clear();

        let before_revision = self.revision;
        self.revision = self.revision.wrapping_add(1);
        let after_revision = self.revision;

        if self.undo_stack.len() >= MAX_UNDO_ENTRIES
            && let Some(evicted) = self.undo_stack.pop_front()
            && self.clean_revision == Some(evicted.before_revision)
        {
            self.clean_revision = None;
        }
        self.undo_stack.push_back(EditRecord {
            start,
            old_text,
            new_text: replacement.to_owned(),
            before_cursor,
            before_anchor,
            after_cursor: self.cursor,
            after_anchor: self.anchor,
            before_revision,
            after_revision,
        });
        self.dirty = self.clean_revision != Some(self.revision);
    }

    pub fn insert_text(&mut self, text: &str) {
        let range = self.selection_range();
        self.replace_byte_range(range, text);
    }

    pub fn backspace(&mut self) {
        let sel = self.selection_range();
        if !sel.is_empty() {
            self.replace_byte_range(sel, "");
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let prev = self.prev_cursor_boundary(self.cursor);
        self.replace_byte_range(prev..self.cursor, "");
    }

    pub fn delete_forward(&mut self) {
        let sel = self.selection_range();
        if !sel.is_empty() {
            self.replace_byte_range(sel, "");
            return;
        }
        if self.cursor >= self.rope.len_bytes() {
            return;
        }
        let next = self.next_cursor_boundary(self.cursor);
        self.replace_byte_range(self.cursor..next, "");
    }

    pub fn undo(&mut self) -> bool {
        let Some(record) = self.undo_stack.pop_back() else {
            return false;
        };
        let end = record.start + record.new_text.len();
        self.apply_raw_edit(record.start, end, &record.old_text);
        self.cursor = self.clamp_to_char_boundary(record.before_cursor);
        self.anchor = self.clamp_to_char_boundary(record.before_anchor);
        self.preferred_col = None;
        self.marked_range = None;
        self.revision = record.before_revision;
        self.dirty = self.clean_revision != Some(self.revision);
        self.redo_stack.push(record);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(record) = self.redo_stack.pop() else {
            return false;
        };
        let end = record.start + record.old_text.len();
        self.apply_raw_edit(record.start, end, &record.new_text);
        self.cursor = self.clamp_to_char_boundary(record.after_cursor);
        self.anchor = self.clamp_to_char_boundary(record.after_anchor);
        self.preferred_col = None;
        self.marked_range = None;
        self.revision = record.after_revision;
        self.dirty = self.clean_revision != Some(self.revision);
        self.undo_stack.push_back(record);
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn set_cursor_byte(&mut self, byte: usize, extend_selection: bool) {
        let clamped = self.clamp_to_char_boundary(byte);
        self.cursor = clamped;
        if !extend_selection {
            self.anchor = clamped;
        }
        self.preferred_col = None;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.rope.len_bytes();
        self.preferred_col = None;
    }

    /// Selects the word (or contiguous whitespace/punctuation run) containing `byte`.
    pub fn select_word_at(&mut self, byte: usize) {
        let clamped = self.clamp_to_char_boundary(byte);
        let len_chars = self.rope.len_chars();
        if len_chars == 0 {
            self.anchor = 0;
            self.cursor = 0;
            return;
        }
        let mut ch_idx = self.rope.byte_to_char(clamped);
        if ch_idx == len_chars {
            ch_idx = len_chars - 1;
        }
        let target_class = char_word_class(self.rope.char(ch_idx));
        if target_class == WordClass::LineBreak && ch_idx > 0 {
            let prev_class = char_word_class(self.rope.char(ch_idx - 1));
            if prev_class != WordClass::LineBreak {
                ch_idx -= 1;
            }
        }
        let class = char_word_class(self.rope.char(ch_idx));
        let mut start_ch = ch_idx;
        while start_ch > 0 && char_word_class(self.rope.char(start_ch - 1)) == class {
            start_ch -= 1;
        }
        let mut end_ch = ch_idx + 1;
        while end_ch < len_chars && char_word_class(self.rope.char(end_ch)) == class {
            end_ch += 1;
        }
        self.anchor = self.rope.char_to_byte(start_ch);
        self.cursor = self.rope.char_to_byte(end_ch);
        self.preferred_col = None;
    }

    /// Selects the entire line containing `byte` (including its line terminator if any).
    pub fn select_line_at(&mut self, byte: usize) {
        let clamped = self.clamp_to_char_boundary(byte);
        let line = self.rope.byte_to_line(clamped);
        self.anchor = self.rope.line_to_byte(line);
        self.cursor = if line + 1 < self.rope.len_lines() {
            self.rope.line_to_byte(line + 1)
        } else {
            self.rope.len_bytes()
        };
        self.preferred_col = None;
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.anchor != self.cursor {
            let start = self.selection_range().start;
            self.cursor = start;
            self.anchor = start;
            self.preferred_col = None;
            return;
        }
        let next = self.prev_cursor_boundary(self.cursor);
        self.cursor = next;
        if !extend {
            self.anchor = next;
        }
        self.preferred_col = None;
    }

    pub fn move_right(&mut self, extend: bool) {
        if !extend && self.anchor != self.cursor {
            let end = self.selection_range().end;
            self.cursor = end;
            self.anchor = end;
            self.preferred_col = None;
            return;
        }
        let next = self.next_cursor_boundary(self.cursor);
        self.cursor = next;
        if !extend {
            self.anchor = next;
        }
        self.preferred_col = None;
    }

    pub fn move_word_left(&mut self, extend: bool) {
        let mut ch = self.rope.byte_to_char(self.cursor);
        while ch > 0 && char_word_class(self.rope.char(ch - 1)) == WordClass::Whitespace {
            ch -= 1;
        }
        if ch > 0 {
            let cls = char_word_class(self.rope.char(ch - 1));
            if cls == WordClass::LineBreak {
                ch -= 1;
                if ch > 0 && self.rope.char(ch) == '\n' && self.rope.char(ch - 1) == '\r' {
                    ch -= 1;
                }
            } else {
                while ch > 0 && char_word_class(self.rope.char(ch - 1)) == cls {
                    ch -= 1;
                }
            }
        }
        let byte = self.rope.char_to_byte(ch);
        self.cursor = byte;
        if !extend {
            self.anchor = byte;
        }
        self.preferred_col = None;
    }

    pub fn move_word_right(&mut self, extend: bool) {
        let len = self.rope.len_chars();
        let mut ch = self.rope.byte_to_char(self.cursor);
        while ch < len && char_word_class(self.rope.char(ch)) == WordClass::Whitespace {
            ch += 1;
        }
        if ch < len {
            let cls = char_word_class(self.rope.char(ch));
            if cls == WordClass::LineBreak {
                if self.rope.char(ch) == '\r' && ch + 1 < len && self.rope.char(ch + 1) == '\n' {
                    ch += 2;
                } else {
                    ch += 1;
                }
            } else {
                while ch < len && char_word_class(self.rope.char(ch)) == cls {
                    ch += 1;
                }
            }
        }
        let byte = self.rope.char_to_byte(ch);
        self.cursor = byte;
        if !extend {
            self.anchor = byte;
        }
        self.preferred_col = None;
    }

    pub fn move_up(&mut self, extend: bool) {
        self.move_vertical(-1, extend);
    }

    pub fn move_down(&mut self, extend: bool) {
        self.move_vertical(1, extend);
    }

    pub fn move_page_up(&mut self, extend: bool) {
        let lines = (self.viewport_height() / self.line_height_safe())
            .floor()
            .max(1.0) as isize;
        self.move_vertical(-lines, extend);
    }

    pub fn move_page_down(&mut self, extend: bool) {
        let lines = (self.viewport_height() / self.line_height_safe())
            .floor()
            .max(1.0) as isize;
        self.move_vertical(lines, extend);
    }

    fn move_vertical(&mut self, delta_lines: isize, extend: bool) {
        let base_byte = if !extend && self.anchor != self.cursor {
            if delta_lines < 0 {
                self.selection_range().start
            } else {
                self.selection_range().end
            }
        } else {
            self.cursor
        };

        let cur_line = self.rope.byte_to_line(base_byte);
        let cur_col = self
            .rope
            .byte_to_char(base_byte)
            .saturating_sub(self.rope.line_to_char(cur_line));
        let desired_col = self.preferred_col.unwrap_or(cur_col);

        let last_line = self.rope.len_lines().saturating_sub(1);
        let target_byte = if delta_lines < 0 && cur_line == 0 {
            0
        } else if delta_lines > 0 && cur_line >= last_line {
            self.rope.len_bytes()
        } else {
            let target_line = if delta_lines < 0 {
                cur_line.saturating_sub(delta_lines.unsigned_abs())
            } else {
                (cur_line + delta_lines as usize).min(last_line)
            };
            self.byte_at_line_col(target_line, desired_col)
        };

        self.cursor = target_byte;
        if !extend {
            self.anchor = target_byte;
        }
        self.preferred_col = Some(desired_col);
    }

    pub fn move_home(&mut self, extend: bool) {
        let line = self.rope.byte_to_line(self.cursor);
        let line_start = self.rope.line_to_byte(line);
        self.cursor = line_start;
        if !extend {
            self.anchor = line_start;
        }
        self.preferred_col = None;
    }

    pub fn move_end(&mut self, extend: bool) {
        let line = self.rope.byte_to_line(self.cursor);
        let line_end = self.line_content_end_byte(line);
        self.cursor = line_end;
        if !extend {
            self.anchor = line_end;
        }
        self.preferred_col = None;
    }

    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    pub fn scroll_x(&self) -> f32 {
        self.scroll_x
    }

    pub fn scroll_by(&mut self, delta_y: f32) {
        self.scroll_y += delta_y;
        self.clamp_scroll();
    }

    pub fn scroll_by_xy(&mut self, delta_x: f32, delta_y: f32) {
        self.scroll_x = (self.scroll_x + delta_x).max(0.0);
        self.scroll_y += delta_y;
        self.clamp_scroll();
    }

    pub fn ensure_cursor_visible(&mut self) {
        let vh = self.viewport_height();
        let lh = self.line_height_safe();
        let (cursor_line, cursor_col) = self.cursor_line_col();

        if vh > 0.0 {
            let line_top = EDITOR_PAD_TOP + cursor_line as f32 * lh;
            let line_bottom = line_top + lh;
            if line_top < self.scroll_y + EDITOR_PAD_TOP {
                self.scroll_y = (line_top - EDITOR_PAD_TOP).max(0.0);
            } else if line_bottom > self.scroll_y + vh {
                self.scroll_y = line_bottom - vh;
            }
            self.clamp_scroll();
        }

        let text_vw = self.text_viewport_width();
        if text_vw > 0.0 {
            let cursor_x = self.cursor_x_in_line(cursor_line, cursor_col);
            let margin = 24.0_f32.min(text_vw * 0.25);
            if cursor_x < self.scroll_x {
                self.scroll_x = (cursor_x - margin).max(0.0);
            } else if cursor_x > self.scroll_x + text_vw - margin {
                self.scroll_x = (cursor_x - text_vw + margin * 2.0).max(0.0);
            }
        }
    }

    // -----------------------------------------------------------------------
    // UTF-16 conversion helpers (O(log N) via ropey)
    // -----------------------------------------------------------------------

    /// Converts a UTF-8 byte offset in the buffer into a UTF-16 code unit offset.
    pub fn byte_to_utf16(&self, byte: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(byte);
        let ch = self.rope.byte_to_char(clamped);
        self.rope.char_to_utf16_cu(ch)
    }

    /// Converts a UTF-16 code unit offset into a valid UTF-8 byte offset.
    pub fn utf16_to_byte(&self, utf16: usize) -> usize {
        let clamped = utf16.min(self.rope.len_utf16_cu());
        let ch = self.rope.utf16_cu_to_char(clamped);
        self.rope.char_to_byte(ch)
    }

    // -----------------------------------------------------------------------
    // Virtualization & viewport geometry helpers
    // -----------------------------------------------------------------------

    #[inline]
    pub(crate) fn line_height_safe(&self) -> f32 {
        self.line_height.max(1.0)
    }

    #[inline]
    pub(crate) fn viewport_height(&self) -> f32 {
        let h: f32 = self.viewport_bounds.size.height.into();
        h.max(0.0)
    }

    #[inline]
    pub(crate) fn viewport_width(&self) -> f32 {
        let w: f32 = self.viewport_bounds.size.width.into();
        w.max(0.0)
    }

    #[inline]
    pub fn gutter_width(&self) -> f32 {
        let digits = (self.rope.len_lines().max(1).ilog10() as usize + 1).max(3);
        GUTTER_PAD_LEFT + (digits as f32 * self.approx_char_width.max(6.0)) + GUTTER_PAD_RIGHT
    }

    #[inline]
    pub fn total_height(&self) -> f32 {
        EDITOR_PAD_TOP
            + (self.rope.len_lines() as f32 * self.line_height_safe())
            + EDITOR_PAD_BOTTOM
    }

    #[inline]
    pub fn max_scroll_y(&self) -> f32 {
        let vh = self.viewport_height();
        if vh <= 0.0 {
            return self.total_height();
        }
        (self.total_height() - vh).max(0.0)
    }

    pub fn clamp_scroll(&mut self) {
        if !self.scroll_y.is_finite() {
            self.scroll_y = 0.0;
        }
        if !self.scroll_x.is_finite() || self.scroll_x < 0.0 {
            self.scroll_x = 0.0;
        }
        let vh = self.viewport_height();
        if vh > 0.0 {
            self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y());
        } else {
            self.scroll_y = self.scroll_y.max(0.0);
        }
    }

    /// O(1) visible line range clamped to `0..self.line_count()`.
    pub fn visible_line_range(&self) -> Range<usize> {
        let vh = self.viewport_height();
        let total = self.rope.len_lines();
        if total == 0 || vh <= 0.0 {
            return 0..0;
        }
        let lh = self.line_height_safe();
        let start = ((self.scroll_y - EDITOR_PAD_TOP) / lh).floor().max(0.0) as usize;
        let end = ((self.scroll_y + vh - EDITOR_PAD_TOP) / lh).ceil().max(0.0) as usize;
        let start = start.min(total);
        let end = end.min(total).max(start);
        start..end
    }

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

    pub(crate) fn text_origin_x(&self) -> f32 {
        let ox: f32 = self.viewport_bounds.origin.x.into();
        ox + self.gutter_width() + TEXT_PAD_LEFT - self.scroll_x
    }

    pub(crate) fn text_viewport_width(&self) -> f32 {
        let vw = self.viewport_width();
        let sb = if self.scrollbar_track_rect().is_some() {
            self.scrollbar_width
        } else {
            0.0
        };
        (vw - self.gutter_width() - sb - TEXT_PAD_LEFT).max(0.0)
    }

    pub(crate) fn line_content_str(&self, line: usize) -> String {
        let Some(entry) = self.line_cache.lines().get(line) else {
            return String::new();
        };
        let start_byte = self.rope.line_to_byte(line);
        let end_byte = (start_byte + entry.content_len).min(self.rope.len_bytes());
        let sc = self.rope.byte_to_char(start_byte);
        let ec = self.rope.byte_to_char(end_byte);
        self.rope.slice(sc..ec).to_string()
    }

    pub(crate) fn line_content_end_byte(&self, line: usize) -> usize {
        let start = self.rope.line_to_byte(line);
        let content_len = self
            .line_cache
            .lines()
            .get(line)
            .map_or(0, |e| e.content_len);
        (start + content_len).min(self.rope.len_bytes())
    }

    pub(crate) fn cursor_x_in_line(&self, line: usize, col_chars: usize) -> f32 {
        let line_start = self.rope.line_to_byte(line);
        let cursor_local_byte = self.cursor.saturating_sub(line_start);
        if let Some(cached) = self.shaped_lines.get(&line) {
            let clamped = cursor_local_byte.min(cached.line.text.len());
            return f32::from(cached.line.x_for_index(clamped));
        }
        col_chars as f32 * self.approx_char_width
    }

    /// Maps a window point into a valid UTF-8 byte offset in the rope.
    pub(crate) fn hit_test_byte_offset(&self, pos: Point<Pixels>) -> usize {
        let total = self.rope.len_lines();
        if total == 0 {
            return 0;
        }
        let oy: f32 = self.viewport_bounds.origin.y.into();
        let px_x: f32 = pos.x.into();
        let px_y: f32 = pos.y.into();

        let rel_y = px_y - oy - EDITOR_PAD_TOP + self.scroll_y;
        let line = if rel_y <= 0.0 {
            0
        } else {
            ((rel_y / self.line_height_safe()).floor() as usize).min(total - 1)
        };

        let line_start = self.rope.line_to_byte(line);
        let content_len = self
            .line_cache
            .lines()
            .get(line)
            .map_or(0, |e| e.content_len);
        if content_len == 0 {
            return line_start;
        }

        let local_x = (px_x - self.text_origin_x()).max(0.0);
        let local_byte = if let Some(cached) = self.shaped_lines.get(&line) {
            cached
                .line
                .closest_index_for_x(px(local_x))
                .min(content_len)
        } else {
            let approx_col = (local_x / self.approx_char_width.max(1.0)).round() as usize;
            let abs = self.byte_at_line_col(line, approx_col);
            abs.saturating_sub(line_start)
        };

        self.clamp_to_char_boundary((line_start + local_byte).min(line_start + content_len))
    }

    pub(crate) fn evict_caches_if_needed(&mut self) {
        if self.shaped_lines.len() > MAX_SHAPED_LINES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.shaped_lines
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.shaped_lines.len() > MAX_SHAPED_LINES {
                self.shaped_lines.clear();
            }
        }
        if self.gutter_lines.len() > MAX_GUTTER_LINES {
            let cutoff = self.frame_counter.saturating_sub(2);
            self.gutter_lines
                .retain(|_, entry| entry.last_used_frame >= cutoff);
            if self.gutter_lines.len() > MAX_GUTTER_LINES {
                self.gutter_lines.clear();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Core incremental rope + B1 LineCache mutation
    // -----------------------------------------------------------------------

    /// Applies an edit directly to `self.rope` and updates `self.line_cache`
    /// strictly incrementally via `LineCache::apply_edit`.
    fn apply_raw_edit(&mut self, start: usize, end: usize, replacement: &str) {
        let old_len_lines = self.rope.len_lines();
        let start_char = self.rope.byte_to_char(start);
        let end_char = self.rope.byte_to_char(end);

        // Identify the exact range of old lines whose content or terminator may change.
        let mut old_start_line = self.rope.byte_to_line(start);
        let mut old_end_line = self.rope.byte_to_line(end);

        // Guard CRLF merging across line boundaries:
        // If the character immediately preceding `start` is `\r`, inserting `\n` or
        // deleting text before a `\n` can merge `\r` + `\n` into a single `\r\n`,
        // changing the previous line's terminator.
        if old_start_line > 0 && start_char > 0 && self.rope.char(start_char - 1) == '\r' {
            old_start_line -= 1;
        }
        // Similarly, if `replacement` ends with `\r` and the char at `end_char` is `\n`,
        // ensure the line containing `end_char` is covered (already true unless `end_char`
        // happens to be on `old_end_line + 1`).
        if end_char < self.rope.len_chars() {
            let end_char_line = self.rope.char_to_line(end_char);
            if end_char_line > old_end_line {
                old_end_line = end_char_line;
            }
        }

        let old_end_exclusive = (old_end_line + 1).min(old_len_lines);
        let unchanged_tail_lines = old_len_lines - old_end_exclusive;

        // Mutate the rope.
        if start_char < end_char {
            self.rope.remove(start_char..end_char);
        }
        if !replacement.is_empty() {
            self.rope.insert(start_char, replacement);
        }

        let new_len_lines = self.rope.len_lines();
        let new_line_count = new_len_lines
            .saturating_sub(old_start_line)
            .saturating_sub(unchanged_tail_lines);

        // Incremental B1 update (NEVER calls LineCache::build on normal edits!).
        let relexed = self.line_cache.apply_edit(
            old_start_line..old_end_exclusive,
            new_line_count,
            &self.rope,
        );

        // Invalidate only affected ShapedLine viewport cache entries.
        if new_len_lines == old_len_lines {
            for line_idx in old_start_line..(old_start_line + relexed) {
                self.shaped_lines.remove(&line_idx);
            }
        } else {
            self.shaped_lines.retain(|&idx, _| idx < old_start_line);
        }
    }

    // -----------------------------------------------------------------------
    // Internal UTF-8 boundary helpers
    // -----------------------------------------------------------------------

    fn clamp_to_char_boundary(&self, byte: usize) -> usize {
        let clamped = byte.min(self.rope.len_bytes());
        let ch = self.rope.byte_to_char(clamped);
        self.rope.char_to_byte(ch)
    }

    fn prev_cursor_boundary(&self, byte: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(byte);
        let ch = self.rope.byte_to_char(clamped);
        if ch == 0 {
            return 0;
        }
        let mut prev_ch = ch - 1;
        // Treat `\r\n` as one atomic line break when moving/backspacing.
        if prev_ch > 0 && self.rope.char(prev_ch) == '\n' && self.rope.char(prev_ch - 1) == '\r' {
            prev_ch -= 1;
        }
        self.rope.char_to_byte(prev_ch)
    }

    fn next_cursor_boundary(&self, byte: usize) -> usize {
        let clamped = self.clamp_to_char_boundary(byte);
        let len_chars = self.rope.len_chars();
        let ch = self.rope.byte_to_char(clamped);
        if ch >= len_chars {
            return self.rope.len_bytes();
        }
        let mut next_ch = ch + 1;
        // Treat `\r\n` as one atomic line break when moving/deleting forward.
        if next_ch < len_chars && self.rope.char(ch) == '\r' && self.rope.char(next_ch) == '\n' {
            next_ch += 1;
        }
        self.rope.char_to_byte(next_ch)
    }

    fn byte_at_line_col(&self, line: usize, col_chars: usize) -> usize {
        let line = line.min(self.rope.len_lines().saturating_sub(1));
        let line_start_char = self.rope.line_to_char(line);
        let line_end_byte = self.line_content_end_byte(line);
        let line_end_char = self.rope.byte_to_char(line_end_byte);
        let max_col = line_end_char.saturating_sub(line_start_char);
        let target_char = line_start_char + col_chars.min(max_col);
        self.rope.char_to_byte(target_char)
    }

    fn emit_deferred_action(&self, action: SqlEditorAction, window: &mut Window, cx: &mut App) {
        if let Some(cb) = self.action_callback.clone() {
            window.defer(cx, move |window, cx| {
                (cb)(action, window, cx);
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Word,
    Whitespace,
    LineBreak,
    Punctuation,
}

fn char_word_class(c: char) -> WordClass {
    if matches!(
        c,
        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    ) {
        WordClass::LineBreak
    } else if c.is_alphanumeric() || c == '_' {
        WordClass::Word
    } else if c.is_whitespace() {
        WordClass::Whitespace
    } else {
        WordClass::Punctuation
    }
}

impl EntityInputHandler for SqlEditorState {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = self.utf16_to_byte(range_utf16.start);
        let end = self.utf16_to_byte(range_utf16.end).max(start);
        let actual_utf16 = self.byte_to_utf16(start)..self.byte_to_utf16(end);
        adjusted_range.replace(actual_utf16);
        let sc = self.rope.byte_to_char(start);
        let ec = self.rope.byte_to_char(end);
        Some(self.rope.slice(sc..ec).to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let sel = self.selection_range();
        Some(UTF16Selection {
            range: self.byte_to_utf16(sel.start)..self.byte_to_utf16(sel.end),
            reversed: self.cursor < self.anchor,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|r| self.byte_to_utf16(r.start)..self.byte_to_utf16(r.end))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::perf::mark_input();
        let range = range_utf16
            .map(|r| {
                let s = self.utf16_to_byte(r.start);
                let e = self.utf16_to_byte(r.end).max(s);
                s..e
            })
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selection_range());

        self.replace_byte_range(range, text);
        self.ensure_cursor_visible();
        self.emit_deferred_action(SqlEditorAction::TextChanged, window, cx);
        cx.notify();
        window.refresh();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|r| {
                let s = self.utf16_to_byte(r.start);
                let e = self.utf16_to_byte(r.end).max(s);
                s..e
            })
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selection_range());

        let base_byte = range.start;
        self.replace_byte_range(range, new_text);

        if !new_text.is_empty() {
            self.marked_range = Some(base_byte..(base_byte + new_text.len()));
        } else {
            self.marked_range = None;
        }

        if let Some(rel_utf16) = new_selected_range_utf16 {
            let base_utf16 = self.byte_to_utf16(base_byte);
            let max_utf16 = self.byte_to_utf16(base_byte + new_text.len());
            let sel_start = self.utf16_to_byte((base_utf16 + rel_utf16.start).min(max_utf16));
            let sel_end = self.utf16_to_byte((base_utf16 + rel_utf16.end).min(max_utf16));
            self.anchor = sel_start;
            self.cursor = sel_end;
        } else {
            let end_byte = base_byte + new_text.len();
            self.anchor = end_byte;
            self.cursor = end_byte;
        }

        self.ensure_cursor_visible();
        self.emit_deferred_action(SqlEditorAction::TextChanged, window, cx);
        cx.notify();
        window.refresh();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let start_byte = self.utf16_to_byte(range_utf16.start);
        let end_byte = self.utf16_to_byte(range_utf16.end).max(start_byte);

        let line = self.rope.byte_to_line(start_byte);
        let line_start = self.rope.line_to_byte(line);
        let line_end = self.line_content_end_byte(line);

        let local_start = start_byte.saturating_sub(line_start);
        let local_end = end_byte.min(line_end).saturating_sub(line_start);

        let ox: f32 = element_bounds.origin.x.into();
        let oy: f32 = element_bounds.origin.y.into();
        let lh = self.line_height_safe();
        let text_x0 = ox + self.gutter_width() + TEXT_PAD_LEFT - self.scroll_x;

        let (x_start, x_end) = if let Some(cached) = self.shaped_lines.get(&line) {
            let max_len = cached.line.text.len();
            let xs: f32 = cached.line.x_for_index(local_start.min(max_len)).into();
            let xe: f32 = cached.line.x_for_index(local_end.min(max_len)).into();
            (text_x0 + xs, text_x0 + xe)
        } else {
            let line_start_char = self.rope.line_to_char(line);
            let sc = self
                .rope
                .byte_to_char(start_byte)
                .saturating_sub(line_start_char);
            let ec = self
                .rope
                .byte_to_char(end_byte.min(line_end))
                .saturating_sub(line_start_char);
            (
                text_x0 + sc as f32 * self.approx_char_width,
                text_x0 + ec as f32 * self.approx_char_width,
            )
        };

        let y = oy + EDITOR_PAD_TOP + (line as f32 * lh) - self.scroll_y;
        Some(Bounds {
            origin: point(px(x_start), px(y)),
            size: size(px((x_end - x_start).max(1.0)), px(lh)),
        })
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let byte = self.hit_test_byte_offset(point);
        Some(self.byte_to_utf16(byte))
    }
}
