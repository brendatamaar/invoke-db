//! Custom GPUI `Element` (`VirtualGridElement`, 90 fps) bypassing Taffy for the
//! entire result body, with `ShapedLine` viewport LRU caching, `Q2` dirty/insert/delete
//! visual overlays, inline cell editing + caret, clickable foreign-key `↗` badges,
//! memory warning/cap banner strip, and custom draggable scrollbars.

use std::panic::Location;
use std::rc::Rc;

use db_core::storage::CellKind;
use gpui::{
    App, Bounds, ContentMask, Corners, CursorStyle, DefiniteLength, DispatchPhase, Edges, Element,
    ElementId, Entity, Font, FontStyle, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, IntoElement, KeyDownEvent, LayoutId, Length, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollWheelEvent, SharedString,
    StrikethroughStyle, Style, TextRun, Window, fill, point, px, size,
};

use crate::tokens::{ThemeTokens, theme};

use super::state::{
    CachedCell, CellCacheKey, DragMode, GRID_CELL_PAD_X, GRID_FK_BUTTON_WIDTH,
    GRID_MAX_PREVIEW_CHARS,
};
use super::{
    GRID_HEADER_HEIGHT, GRID_ROW_HEIGHT, GRID_ROW_NUM_WIDTH, GRID_SCROLLBAR_THICKNESS, GridAction,
    MemoryStatus, RowVisualState, VirtualGridState,
};

pub(super) type GridActionCallback = Rc<dyn Fn(GridAction, &mut Window, &mut App)>;

pub struct GridPrepaintState {
    hitbox: Hitbox,
}

/// Custom 90 fps 2D-virtualized GPUI Result Grid element.
pub struct VirtualGridElement {
    id: ElementId,
    state: Entity<VirtualGridState>,
    on_action: GridActionCallback,
    tokens: ThemeTokens,
}

impl VirtualGridElement {
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<VirtualGridState>,
        on_action: impl Fn(GridAction, &mut Window, &mut App) + 'static,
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

impl IntoElement for VirtualGridElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

fn format_memory_mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

impl Element for VirtualGridElement {
    type RequestLayoutState = ();
    type PrepaintState = GridPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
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
        // Same reason as the SQL editor: key listeners (inline cell edit: Enter, Escape, typed
        // characters) only run for nodes on the path to the focused handle.
        if let Some(fh) = self.state.read(cx).focus_handle().cloned() {
            window.set_focus_handle(&fh, cx);
        }

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let should_prefetch = self.state.update(cx, |state, _cx| {
            state.viewport_bounds = bounds;
            state.clamp_scroll();
            state.maybe_trigger_prefetch()
        });

        if should_prefetch {
            (self.on_action)(GridAction::PrefetchNextPage, window, cx);
        }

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
        let _perf = crate::perf::GridPaintGuard::new();
        let tokens = self.tokens.clone();
        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();

        // Fonts from the token text styles: `body` cells, `small` 500
        // headers, `code` for numbers/bools/blobs, `code-small` row numbers.
        let font_ui = tokens.font(&::tokens::TEXT_BODY);
        let font_header = tokens.font(&::tokens::TEXT_BODY_MEDIUM);
        let font_mono = tokens.mono_font();
        let font_row_num = tokens.font(&::tokens::TEXT_CODE_SMALL);
        let font_italic = Font {
            style: FontStyle::Italic,
            ..tokens.font(&::tokens::TEXT_BODY)
        };
        let cell_text_size = px(::tokens::TEXT_BODY.font_size);
        let header_text_size = px(::tokens::TEXT_SMALL.font_size);
        let row_num_text_size = px(::tokens::TEXT_CODE_SMALL.font_size);

        // Grid palette, every entry an Invoke Git palette token.
        let bg_base = tokens.bg_panel;
        // Alternate rows step down to the window colour: a quiet zebra in
        // both themes.
        let bg_zebra = tokens.bg_app;
        let bg_hover = tokens.bg_hover;
        let bg_selected = tokens.accent_soft;
        let bg_header = tokens.bg_raised;
        let bg_gutter = tokens.bg_panel;
        let border_col = tokens.line;
        let border_strong = tokens.line;
        let track_bg = tokens.scrollbar_track();
        let thumb_bg = tokens.scrollbar_thumb();
        let thumb_active = tokens.scrollbar_thumb_active();

        let text_primary = tokens.ink;
        let text_number = tokens.lane(6);
        let text_bool = tokens.lane(7);
        let text_blob = tokens.warning;
        let text_null = tokens.ink_faint;
        let text_muted = tokens.ink_faint;
        let text_header = tokens.ink;

        // Staged edits: the soft state fills, with the strong ink on the
        // gutter marker so a change is never shown by colour alone.
        let tint_updated = tokens.warning_soft;
        let tint_inserted = tokens.add_bg;
        let tint_deleted = tokens.remove_bg;
        let tint_dirty_cell = tokens.warning_soft;
        let fk_pill_bg = tokens.accent_soft;
        let fk_pill_hover_bg = tokens.bg_hover;

        // Set resize cursor while actively dragging a column divider.
        let is_resizing = matches!(self.state.read(cx).drag_mode, DragMode::ResizeColumn { .. });
        if is_resizing {
            window.set_cursor_style(CursorStyle::ResizeLeftRight, &prepaint.hitbox);
        }

        // Base grid fill.
        window.paint_quad(fill(bounds, bg_base));

        self.state.update(cx, |state, cx| {
            state.sync_cache_theme(tokens.theme_mode);
            state.frame_counter = state.frame_counter.wrapping_add(1);
            let frame_id = state.frame_counter;
            let overlay_gen = state.overlay_generation;
            let col_count = state.table().col_count();
            let body_w = state.body_width();
            let body_h = state.body_height();
            let mem_status = state.memory_status();
            let banner_h = state.banner_height();

            if col_count == 0 {
                let msg: SharedString = "No result set loaded.".into();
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
                    .shape_line(msg, cell_text_size, &[run], None);
                let _ = line.paint(
                    point(px(ox + tokens.spacing_lg), px(oy + tokens.spacing_lg)),
                    px(::tokens::TEXT_BODY.line_height),
                    window,
                    cx,
                );
                return;
            }

            let (start_row, end_row) = state.visible_row_range();
            let (start_col, end_col) = state.visible_col_range();
            let scroll_x = state.scroll_x;
            let scroll_y = state.scroll_y;
            let hovered_row = state.hovered_row;
            let hovered_fk_cell = state.hovered_fk_cell;
            let selected_cell = state.selected_cell;
            let active_edit = state.editing_cell.clone();

            // Lazily shape the `↗` FK badge glyph once.
            if state.fk_glyph_cache.is_none() {
                let glyph: SharedString = "↗".into();
                let run = TextRun {
                    len: glyph.len(),
                    font: font_ui.clone(),
                    color: tokens.accent,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                state.fk_glyph_cache = Some(
                    window
                        .text_system()
                        .shape_line(glyph, header_text_size, &[run], None),
                );
            }

            // 1. Body rows + cells (clipped strictly to data body).
            let body_clip = Bounds {
                origin: point(px(ox + GRID_ROW_NUM_WIDTH), px(oy + GRID_HEADER_HEIGHT)),
                size: size(px(body_w), px(body_h)),
            };
            window.with_content_mask(Some(ContentMask { bounds: body_clip }), |window| {
                for row in start_row..end_row {
                    let row_y = oy + GRID_HEADER_HEIGHT + (row as f32 * GRID_ROW_HEIGHT) - scroll_y;
                    let row_state = state.row_visual_state(row);
                    let row_bg = if hovered_row == Some(row) {
                        bg_hover
                    } else if row % 2 == 1 {
                        bg_zebra
                    } else {
                        bg_base
                    };
                    let row_bounds = Bounds {
                        origin: point(px(ox + GRID_ROW_NUM_WIDTH), px(row_y)),
                        size: size(px(body_w), px(GRID_ROW_HEIGHT)),
                    };
                    window.paint_quad(fill(row_bounds, row_bg));

                    // Q2 row visual state overlay tint.
                    let row_tint: Option<Hsla> = match row_state {
                        RowVisualState::Clean => None,
                        RowVisualState::Updated => Some(tint_updated),
                        RowVisualState::Inserted => Some(tint_inserted),
                        RowVisualState::Deleted => Some(tint_deleted),
                    };
                    if let Some(tint) = row_tint {
                        window.paint_quad(fill(row_bounds, tint));
                    }

                    // Thin horizontal separator hairline.
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(
                                px(ox + GRID_ROW_NUM_WIDTH),
                                px(row_y + GRID_ROW_HEIGHT - 1.0),
                            ),
                            size: size(px(body_w), px(1.0)),
                        },
                        border_col,
                    ));

                    for col in start_col..end_col {
                        let col_w = state.col_widths[col];
                        let cell_x = ox + GRID_ROW_NUM_WIDTH + state.col_offsets[col] - scroll_x;
                        let cell_bounds = Bounds {
                            origin: point(px(cell_x), px(row_y)),
                            size: size(px(col_w), px(GRID_ROW_HEIGHT - 1.0)),
                        };

                        // Active inline editor cell?
                        if let Some(ref edit_buf) = active_edit
                            && edit_buf.row == row
                            && edit_buf.col == col
                        {
                            let mut input_quad = fill(cell_bounds, tokens.bg_panel);
                            input_quad.border_widths = Edges::all(px(::tokens::SPACE_1 / 2.0));
                            input_quad.border_color = tokens.focus;
                            input_quad.corner_radii = Corners::all(px(tokens.radius_sm));
                            window.paint_quad(input_quad);

                            let inner_left = cell_x + 6.0;
                            let inner_w = (col_w - 12.0).max(0.0);
                            let input_clip = Bounds {
                                origin: point(px(inner_left), px(row_y + 1.0)),
                                size: size(px(inner_w), px(GRID_ROW_HEIGHT - 3.0)),
                            };
                            let (display_str, edit_font, edit_color) = if edit_buf.is_null {
                                (
                                    SharedString::from("NULL"),
                                    font_italic.clone(),
                                    text_null,
                                )
                            } else {
                                (
                                    SharedString::from(edit_buf.text.clone()),
                                    font_mono.clone(),
                                    text_primary,
                                )
                            };
                            let run = TextRun {
                                len: display_str.len(),
                                font: edit_font,
                                color: edit_color,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            let shaped = window.text_system().shape_line(
                                display_str,
                                cell_text_size,
                                &[run],
                                None,
                            );
                            let text_w: f32 = shaped.width.into();
                            let draw_x = if text_w > (inner_w - 3.0) && inner_w > 4.0 {
                                inner_left - (text_w - (inner_w - 3.0))
                            } else {
                                inner_left
                            };
                            window.with_content_mask(
                                Some(ContentMask { bounds: input_clip }),
                                |window| {
                                    let _ = shaped.paint(
                                        point(px(draw_x), px(row_y)),
                                        px(GRID_ROW_HEIGHT - 1.0),
                                        window,
                                        cx,
                                    );
                                    // Focus caret right after the typed text.
                                    let caret_x = (draw_x + text_w + 1.0).max(inner_left);
                                    window.paint_quad(fill(
                                        Bounds {
                                            origin: point(px(caret_x), px(row_y + 4.0)),
                                            size: size(px(1.5), px(GRID_ROW_HEIGHT - 9.0)),
                                        },
                                        tokens.accent,
                                    ));
                                },
                            );
                            continue;
                        }

                        let is_dirty = state
                            .cell_overrides
                            .get(&(row, col))
                            .is_some_and(|ov| ov.is_dirty);
                        let is_selected = selected_cell == Some((row, col));

                        if is_dirty {
                            let mut dirty_quad = fill(cell_bounds, tint_dirty_cell);
                            dirty_quad.border_widths = Edges::all(px(1.0));
                            dirty_quad.border_color = tokens.warning;
                            window.paint_quad(dirty_quad);
                        } else if is_selected {
                            let mut sel_quad = fill(cell_bounds, bg_selected);
                            sel_quad.border_widths = Edges::all(px(1.0));
                            sel_quad.border_color = tokens.accent;
                            window.paint_quad(sel_quad);
                        }

                        let has_fk =
                            state.fk_columns.contains_key(&col) && !state.cell_is_null(row, col);
                        let fk_reserve = if has_fk && col_w >= GRID_FK_BUTTON_WIDTH + 6.0 {
                            GRID_FK_BUTTON_WIDTH
                        } else {
                            0.0
                        };

                        let key = CellCacheKey {
                            row,
                            col,
                            width_px: col_w.round() as u32,
                            overlay_gen,
                        };

                        if !state.cell_cache.contains_key(&key) {
                            let (kind, dirty) = state.format_cell_into_scratch(
                                row,
                                col,
                                GRID_MAX_PREVIEW_CHARS,
                            );
                            let is_deleted = row_state == RowVisualState::Deleted;
                            let on_edit_bg =
                                dirty || matches!(row_state, RowVisualState::Inserted | RowVisualState::Deleted);
                            // Keep cell text strictly `ink` on every edit background
                            // (add-bg, remove-bg, warning-soft) so contrast stays >= 4.5:1.
                            let color = if on_edit_bg {
                                text_primary
                            } else {
                                match kind {
                                    CellKind::Null => text_null,
                                    CellKind::Number => text_number,
                                    CellKind::Bool => text_bool,
                                    CellKind::Blob => text_blob,
                                    CellKind::Text => text_primary,
                                }
                            };
                            let font = match kind {
                                CellKind::Null => font_italic.clone(),
                                CellKind::Number | CellKind::Bool | CellKind::Blob => {
                                    font_mono.clone()
                                }
                                CellKind::Text => font_ui.clone(),
                            };
                            let strikethrough = if is_deleted {
                                Some(StrikethroughStyle {
                                    thickness: px(1.0),
                                    color: Some(tokens.remove_ink),
                                })
                            } else {
                                None
                            };
                            let text: SharedString = state.scratch.clone().into();
                            let run = TextRun {
                                len: text.len(),
                                font,
                                color,
                                background_color: None,
                                underline: None,
                                strikethrough,
                            };
                            let shaped = window
                                .text_system()
                                .shape_line(text, cell_text_size, &[run], None);
                            state.cell_cache.insert(
                                key,
                                CachedCell {
                                    line: shaped,
                                    kind,
                                    last_used_frame: frame_id,
                                },
                            );
                        }

                        if let Some(entry) = state.cell_cache.get_mut(&key) {
                            entry.last_used_frame = frame_id;
                            let text_avail_w = (col_w - 8.0 - fk_reserve).max(0.0);
                            let cell_clip = Bounds {
                                origin: point(px(cell_x + 4.0), px(row_y)),
                                size: size(px(text_avail_w), px(GRID_ROW_HEIGHT)),
                            };
                            let text_w: f32 = entry.line.width.into();
                            let usable_col_w = (col_w - fk_reserve).max(0.0);
                            let draw_x = if entry.kind == CellKind::Number
                                && text_w + GRID_CELL_PAD_X * 2.0 < usable_col_w
                            {
                                cell_x + usable_col_w - GRID_CELL_PAD_X - text_w
                            } else {
                                cell_x + GRID_CELL_PAD_X
                            };
                            window.with_content_mask(
                                Some(ContentMask { bounds: cell_clip }),
                                |window| {
                                    let _ = entry.line.paint(
                                        point(px(draw_x), px(row_y)),
                                        px(GRID_ROW_HEIGHT - 1.0),
                                        window,
                                        cx,
                                    );
                                },
                            );
                        }

                        // Compact clickable `↗` foreign-key pill at right edge of cell.
                        if fk_reserve > 0.0 {
                            let pill_w = 18.0;
                            let pill_h = 18.0;
                            let pill_x = cell_x + col_w - GRID_FK_BUTTON_WIDTH + 2.0;
                            let pill_y = row_y + ((GRID_ROW_HEIGHT - 1.0 - pill_h) * 0.5).max(0.0);
                            let is_fk_hovered = hovered_fk_cell == Some((row, col));
                            let mut pill_quad = fill(
                                Bounds {
                                    origin: point(px(pill_x), px(pill_y)),
                                    size: size(px(pill_w), px(pill_h)),
                                },
                                if is_fk_hovered {
                                    fk_pill_hover_bg
                                } else {
                                    fk_pill_bg
                                },
                            );
                            pill_quad.corner_radii = Corners::all(px(tokens.radius_sm));
                            if is_fk_hovered {
                                pill_quad.border_widths = Edges::all(px(1.0));
                                pill_quad.border_color = tokens.line_control;
                            }
                            window.paint_quad(pill_quad);

                            if let Some(ref glyph) = state.fk_glyph_cache {
                                let gw: f32 = glyph.width.into();
                                let gx = pill_x + ((pill_w - gw) * 0.5).max(0.0);
                                let gy = pill_y + 2.0;
                                let _ = glyph.paint(
                                    point(px(gx), px(gy)),
                                    px(pill_h - 4.0),
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                }

                // Vertical column hairlines.
                for col in start_col..end_col {
                    let right_x =
                        ox + GRID_ROW_NUM_WIDTH + state.col_offsets[col + 1] - scroll_x;
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(px(right_x - 1.0), px(oy + GRID_HEADER_HEIGHT)),
                            size: size(px(1.0), px(body_h)),
                        },
                        border_col,
                    ));
                }
            });

            // 2. Sticky row number gutter (left).
            let gutter_clip = Bounds {
                origin: point(px(ox), px(oy + GRID_HEADER_HEIGHT)),
                size: size(px(GRID_ROW_NUM_WIDTH), px(body_h)),
            };
            window.paint_quad(fill(gutter_clip, bg_gutter));
            window.with_content_mask(Some(ContentMask { bounds: gutter_clip }), |window| {
                for row in start_row..end_row {
                    let row_y = oy + GRID_HEADER_HEIGHT + (row as f32 * GRID_ROW_HEIGHT) - scroll_y;
                    let row_state = state.row_visual_state(row);
                    let g_row_bounds = Bounds {
                        origin: point(px(ox), px(row_y)),
                        size: size(px(GRID_ROW_NUM_WIDTH), px(GRID_ROW_HEIGHT)),
                    };

                    if hovered_row == Some(row) {
                        window.paint_quad(fill(g_row_bounds, bg_hover));
                    }
                    let accent_bar_color = match row_state {
                        RowVisualState::Clean => None,
                        RowVisualState::Updated => {
                            window.paint_quad(fill(g_row_bounds, tint_updated));
                            Some(tokens.warning)
                        }
                        RowVisualState::Inserted => {
                            window.paint_quad(fill(g_row_bounds, tint_inserted));
                            Some(tokens.add_ink)
                        }
                        RowVisualState::Deleted => {
                            window.paint_quad(fill(g_row_bounds, tint_deleted));
                            Some(tokens.remove_ink)
                        }
                    };
                    if let Some(bar_color) = accent_bar_color {
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(ox), px(row_y)),
                                size: size(px(::tokens::SPACE_1 / 2.0), px(GRID_ROW_HEIGHT)),
                            },
                            bar_color,
                        ));
                    }

                    let rkey = (row, row_state);
                    let (shaped, last) = state.row_num_cache.entry(rkey).or_insert_with(|| {
                        let (label, color) = match row_state {
                            RowVisualState::Inserted => {
                                (SharedString::from(format!("+{}", row + 1)), tokens.add_ink)
                            }
                            RowVisualState::Deleted => {
                                (SharedString::from(format!("−{}", row + 1)), tokens.remove_ink)
                            }
                            RowVisualState::Updated => {
                                (SharedString::from((row + 1).to_string()), tokens.warning)
                            }
                            RowVisualState::Clean => {
                                (SharedString::from((row + 1).to_string()), text_muted)
                            }
                        };
                        let run = TextRun {
                            len: label.len(),
                            font: font_row_num.clone(),
                            color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window
                            .text_system()
                            .shape_line(label, row_num_text_size, &[run], None);
                        (shaped, frame_id)
                    });
                    *last = frame_id;
                    let tw: f32 = shaped.width.into();
                    let _ = shaped.paint(
                        point(px(ox + GRID_ROW_NUM_WIDTH - GRID_CELL_PAD_X - tw), px(row_y)),
                        px(GRID_ROW_HEIGHT - 1.0),
                        window,
                        cx,
                    );
                }
            });
            window.paint_quad(fill(
                Bounds {
                    origin: point(px(ox + GRID_ROW_NUM_WIDTH - 1.0), px(oy)),
                    size: size(px(1.0), px((bh - GRID_SCROLLBAR_THICKNESS - banner_h).max(0.0))),
                },
                border_strong,
            ));

            // 3. Sticky column header bar (top).
            window.paint_quad(fill(
                Bounds {
                    origin: point(px(ox), px(oy)),
                    size: size(px(bw), px(GRID_HEADER_HEIGHT)),
                },
                bg_header,
            ));
            let corner_label: SharedString = "#".into();
            let corner_run = TextRun {
                len: 1,
                font: font_header.clone(),
                color: text_muted,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let corner_line = window.text_system().shape_line(
                corner_label,
                header_text_size,
                &[corner_run],
                None,
            );
            let _ = corner_line.paint(
                point(px(ox + GRID_ROW_NUM_WIDTH - GRID_CELL_PAD_X - f32::from(corner_line.width)), px(oy)),
                px(GRID_HEADER_HEIGHT - 1.0),
                window,
                cx,
            );

            let header_clip = Bounds {
                origin: point(px(ox + GRID_ROW_NUM_WIDTH), px(oy)),
                size: size(px(body_w), px(GRID_HEADER_HEIGHT)),
            };
            window.with_content_mask(Some(ContentMask { bounds: header_clip }), |window| {
                for col in start_col..end_col {
                    let col_w = state.col_widths[col];
                    let cell_x = ox + GRID_ROW_NUM_WIDTH + state.col_offsets[col] - scroll_x;
                    let is_fk = state.fk_columns.contains_key(&col);
                    let hkey = (col, col_w.round() as u32, is_fk);

                    if !state.header_cache.contains_key(&hkey) {
                        let meta = &state.table().columns()[col];
                        let (full, runs): (SharedString, Vec<TextRun>) = if is_fk {
                            let fk_marker = " ↗";
                            let full: SharedString =
                                format!("{}{}  {}", meta.name, fk_marker, meta.type_name).into();
                            let name_len = meta.name.len();
                            let marker_len = fk_marker.len();
                            let tail_len = full.len() - name_len - marker_len;
                            (
                                full,
                                vec![
                                    TextRun {
                                        len: name_len,
                                        font: font_header.clone(),
                                        color: text_header,
                                        background_color: None,
                                        underline: None,
                                        strikethrough: None,
                                    },
                                    TextRun {
                                        len: marker_len,
                                        font: font_header.clone(),
                                        color: tokens.accent,
                                        background_color: None,
                                        underline: None,
                                        strikethrough: None,
                                    },
                                    TextRun {
                                        len: tail_len,
                                        font: font_mono.clone(),
                                        color: text_muted,
                                        background_color: None,
                                        underline: None,
                                        strikethrough: None,
                                    },
                                ],
                            )
                        } else {
                            let full: SharedString =
                                format!("{}  {}", meta.name, meta.type_name).into();
                            let name_len = meta.name.len();
                            let tail_len = full.len() - name_len;
                            (
                                full,
                                vec![
                                    TextRun {
                                        len: name_len,
                                        font: font_header.clone(),
                                        color: text_header,
                                        background_color: None,
                                        underline: None,
                                        strikethrough: None,
                                    },
                                    TextRun {
                                        len: tail_len,
                                        font: font_mono.clone(),
                                        color: text_muted,
                                        background_color: None,
                                        underline: None,
                                        strikethrough: None,
                                    },
                                ],
                            )
                        };
                        let shaped = window
                            .text_system()
                            .shape_line(full, header_text_size, &runs, None);
                        state.header_cache.insert(hkey, shaped);
                    }

                    if let Some(line) = state.header_cache.get(&hkey) {
                        let cclip = Bounds {
                            origin: point(px(cell_x + 4.0), px(oy)),
                            size: size(px((col_w - 8.0).max(0.0)), px(GRID_HEADER_HEIGHT)),
                        };
                        window.with_content_mask(Some(ContentMask { bounds: cclip }), |window| {
                            let _ = line.paint(
                                point(px(cell_x + GRID_CELL_PAD_X), px(oy)),
                                px(GRID_HEADER_HEIGHT - 1.0),
                                window,
                                cx,
                            );
                        });
                    }

                    // Column resize divider handle.
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(px(cell_x + col_w - 1.0), px(oy + 5.0)),
                            size: size(px(1.0), px(GRID_HEADER_HEIGHT - 10.0)),
                        },
                        border_strong,
                    ));
                }
            });
            window.paint_quad(fill(
                Bounds {
                    origin: point(px(ox), px(oy + GRID_HEADER_HEIGHT - 1.0)),
                    size: size(px(bw), px(1.0)),
                },
                border_strong,
            ));

            // 4. Memory warning / cap banner strip (above horizontal scrollbar when active).
            if banner_h > 0.0 {
                let banner_y = oy + bh - GRID_SCROLLBAR_THICKNESS - banner_h;
                let banner_bounds = Bounds {
                    origin: point(px(ox), px(banner_y)),
                    size: size(px(bw), px(banner_h)),
                };
                let (banner_bg, banner_accent, banner_msg): (Hsla, Hsla, SharedString) =
                    match mem_status {
                        MemoryStatus::Warning { bytes } => (
                            tokens.warning_soft,
                            tokens.warning,
                            format!(
                                "Warning: result buffer using {:.1} MB — deep streaming active",
                                format_memory_mb(bytes)
                            )
                            .into(),
                        ),
                        MemoryStatus::CapReached { bytes } => (
                            tokens.remove_bg,
                            tokens.danger,
                            format!(
                                "Memory cap reached ({:.1} MB) — automatic prefetch paused to prevent OOM",
                                format_memory_mb(bytes)
                            )
                            .into(),
                        ),
                        MemoryStatus::Normal => unreachable!("banner_h > 0 implies non-normal"),
                    };
                window.paint_quad(fill(banner_bounds, banner_bg));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox), px(banner_y)),
                        size: size(px(bw), px(1.0)),
                    },
                    banner_accent,
                ));
                let run = TextRun {
                    len: banner_msg.len(),
                    font: font_header.clone(),
                    color: banner_accent,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(
                    banner_msg,
                    header_text_size,
                    &[run],
                    None,
                );
                window.with_content_mask(Some(ContentMask { bounds: banner_bounds }), |window| {
                    let _ = shaped.paint(
                        point(px(ox + GRID_CELL_PAD_X), px(banner_y)),
                        px(banner_h),
                        window,
                        cx,
                    );
                });
            }

            // 5. Custom scrollbars (vertical + horizontal).
            let v_track = state.v_track_rect();
            window.paint_quad(fill(v_track, track_bg));
            let mut v_thumb = fill(
                state.v_thumb_rect(),
                if matches!(state.drag_mode, DragMode::VScrollThumb { .. }) {
                    thumb_active
                } else {
                    thumb_bg
                },
            );
            v_thumb.corner_radii = Corners::all(px(tokens.radius_sm));
            window.paint_quad(v_thumb);

            window.paint_quad(fill(
                Bounds {
                    origin: point(px(ox), px(oy + bh - GRID_SCROLLBAR_THICKNESS)),
                    size: size(px(bw), px(GRID_SCROLLBAR_THICKNESS)),
                },
                track_bg,
            ));
            let mut h_thumb = fill(
                state.h_thumb_rect(),
                if matches!(state.drag_mode, DragMode::HScrollThumb { .. }) {
                    thumb_active
                } else {
                    thumb_bg
                },
            );
            h_thumb.corner_radii = Corners::all(px(tokens.radius_sm));
            window.paint_quad(h_thumb);

            state.evict_cache_if_needed();
        });

        // 6. Mouse & keyboard listeners.
        let hitbox = prepaint.hitbox.clone();

        // Scroll wheel (vertical + Shift horizontal).
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                let delta = match ev.delta {
                    ScrollDelta::Lines(lines) => {
                        point(px(lines.x * 42.0), px(lines.y * GRID_ROW_HEIGHT * 3.0))
                    }
                    ScrollDelta::Pixels(p) => p,
                };
                let dx: f32 = delta.x.into();
                let dy: f32 = delta.y.into();

                let should_prefetch = state.update(cx, |state, cx| {
                    if ev.modifiers.shift {
                        let horiz = if dy.abs() > dx.abs() { dy } else { dx };
                        state.scroll_x -= horiz;
                    } else {
                        state.scroll_y -= dy;
                        state.scroll_x -= dx;
                    }
                    state.clamp_scroll();
                    let next_hit = state.hit_test_cell_and_fk(ev.position);
                    state.hovered_row = next_hit.map(|(r, _, _)| r);
                    state.hovered_fk_cell =
                        next_hit.and_then(|(r, c, fk)| if fk { Some((r, c)) } else { None });
                    let prefetch = state.maybe_trigger_prefetch();
                    cx.notify();
                    window.refresh();
                    prefetch
                });

                if should_prefetch {
                    (on_action)(GridAction::PrefetchNextPage, window, cx);
                }
            });
        }

        // Mouse down (left): column resize, scrollbar drag/jump, FK nav, select, or inline edit.
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                    return;
                }
                if !hitbox.is_hovered(window) {
                    let commit_action = state.update(cx, |state, cx| {
                        let act = state.commit_inline_edit_buffer();
                        if act.is_some() {
                            cx.notify();
                            window.refresh();
                        }
                        act
                    });
                    if let Some(act) = commit_action {
                        (on_action)(act, window, cx);
                    }
                    return;
                }

                let pos = ev.position;
                let click_count = ev.click_count;

                let (focus_to_set, actions) = state.update(cx, |state, cx| {
                    let fh = state.focus_handle().cloned();
                    let mut actions: Vec<GridAction> = Vec::new();
                    let px_x: f32 = pos.x.into();
                    let px_y: f32 = pos.y.into();

                    // 1. Header column divider resize.
                    if let Some(col) = state.hit_column_divider(pos) {
                        state.drag_mode = DragMode::ResizeColumn {
                            col,
                            start_x: px_x,
                            start_width: state.col_widths[col],
                        };
                        cx.notify();
                        window.refresh();
                        return (fh, actions);
                    }

                    // 2. Vertical scrollbar thumb.
                    if state.v_thumb_rect().contains(&pos) {
                        state.drag_mode = DragMode::VScrollThumb {
                            start_y: px_y,
                            start_scroll_y: state.scroll_y,
                        };
                        cx.notify();
                        window.refresh();
                        return (fh, actions);
                    }

                    // 3. Horizontal scrollbar thumb.
                    if state.h_thumb_rect().contains(&pos) {
                        state.drag_mode = DragMode::HScrollThumb {
                            start_x: px_x,
                            start_scroll_x: state.scroll_x,
                        };
                        cx.notify();
                        window.refresh();
                        return (fh, actions);
                    }

                    // 4. Vertical scrollbar track click -> jump & start drag.
                    let v_track = state.v_track_rect();
                    if v_track.contains(&pos) {
                        let track_y: f32 = v_track.origin.y.into();
                        let track_h = state.body_height().max(1.0);
                        let ratio = ((px_y - track_y) / track_h).clamp(0.0, 1.0);
                        state.scroll_y = ratio * state.max_scroll_y();
                        state.clamp_scroll();
                        state.drag_mode = DragMode::VScrollThumb {
                            start_y: px_y,
                            start_scroll_y: state.scroll_y,
                        };
                        if state.maybe_trigger_prefetch() {
                            actions.push(GridAction::PrefetchNextPage);
                        }
                        cx.notify();
                        window.refresh();
                        return (fh, actions);
                    }

                    // 5. Horizontal scrollbar track click -> jump & start drag.
                    let h_track = state.h_track_rect();
                    if h_track.contains(&pos) {
                        let track_x: f32 = h_track.origin.x.into();
                        let track_w = state.body_width().max(1.0);
                        let ratio = ((px_x - track_x) / track_w).clamp(0.0, 1.0);
                        state.scroll_x = ratio * state.max_scroll_x();
                        state.clamp_scroll();
                        state.drag_mode = DragMode::HScrollThumb {
                            start_x: px_x,
                            start_scroll_x: state.scroll_x,
                        };
                        cx.notify();
                        window.refresh();
                        return (fh, actions);
                    }

                    // 6. Cell & FK badge hit test.
                    if let Some((row, col, hit_fk)) = state.hit_test_cell_and_fk(pos) {
                        let same_editing_cell = state
                            .editing_cell
                            .as_ref()
                            .is_some_and(|e| e.row == row && e.col == col);

                        // Clicking inside the cell currently being edited keeps the editor open.
                        if same_editing_cell && !hit_fk {
                            return (fh, actions);
                        }

                        if let Some(commit_act) = state.commit_inline_edit_buffer() {
                            actions.push(commit_act);
                        }

                        state.selected_cell = Some((row, col));

                        if hit_fk {
                            if let (Some(fk), Some(raw_value)) = (
                                state.fk_column(col).cloned(),
                                state.cell_full_value(row, col),
                            ) {
                                actions.push(GridAction::NavigateForeignKey {
                                    row,
                                    col,
                                    raw_value,
                                    target_schema: fk.target_schema,
                                    target_table: fk.target_table,
                                    target_column: fk.target_column,
                                });
                            }
                        } else if click_count >= 2 {
                            if state.can_inline_edit {
                                actions.push(GridAction::StartInlineEdit { row, col });
                            } else {
                                actions.push(GridAction::OpenValueViewer { row, col });
                            }
                        } else {
                            actions.push(GridAction::SelectCell { row, col });
                        }

                        cx.notify();
                        window.refresh();
                    }

                    (fh, actions)
                });

                if let Some(fh) = focus_to_set {
                    window.focus(&fh);
                    // Claim the click so the app root (a tracked-focus div) does not take focus back in the
                    // bubble phase; see the identical note in the SQL editor element.
                    window.prevent_default();
                }
                for action in actions {
                    (on_action)(action, window, cx);
                }
            });
        }

        // Mouse move: drag resize / scroll thumbs, or update hover row & FK badge hover.
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let pos = ev.position;
                let hovered = hitbox.is_hovered(window);

                let should_prefetch = state.update(cx, |state, cx| {
                    let px_x: f32 = pos.x.into();
                    let px_y: f32 = pos.y.into();

                    match state.drag_mode {
                        DragMode::ResizeColumn {
                            col,
                            start_x,
                            start_width,
                        } => {
                            state.resize_column(col, start_width + (px_x - start_x));
                            cx.notify();
                            window.refresh();
                            false
                        }
                        DragMode::VScrollThumb {
                            start_y,
                            start_scroll_y,
                        } => {
                            let track_h = state.body_height();
                            let thumb_h: f32 = state.v_thumb_rect().size.height.into();
                            let travel = (track_h - thumb_h).max(1.0);
                            let max_sy = state.max_scroll_y();
                            let delta_scroll = ((px_y - start_y) / travel) * max_sy;
                            state.scroll_y = start_scroll_y + delta_scroll;
                            state.clamp_scroll();
                            let prefetch = state.maybe_trigger_prefetch();
                            cx.notify();
                            window.refresh();
                            prefetch
                        }
                        DragMode::HScrollThumb {
                            start_x,
                            start_scroll_x,
                        } => {
                            let track_w = state.body_width();
                            let thumb_w: f32 = state.h_thumb_rect().size.width.into();
                            let travel = (track_w - thumb_w).max(1.0);
                            let max_sx = state.max_scroll_x();
                            let delta_scroll = ((px_x - start_x) / travel) * max_sx;
                            state.scroll_x = start_scroll_x + delta_scroll;
                            state.clamp_scroll();
                            cx.notify();
                            window.refresh();
                            false
                        }
                        DragMode::None => {
                            let hit = if hovered {
                                state.hit_test_cell_and_fk(pos)
                            } else {
                                None
                            };
                            let next_hover = hit.map(|(r, _, _)| r);
                            let next_fk =
                                hit.and_then(|(r, c, fk)| if fk { Some((r, c)) } else { None });
                            if state.hovered_row != next_hover || state.hovered_fk_cell != next_fk {
                                state.hovered_row = next_hover;
                                state.hovered_fk_cell = next_fk;
                                cx.notify();
                                window.refresh();
                            }
                            false
                        }
                    }
                });

                if should_prefetch {
                    (on_action)(GridAction::PrefetchNextPage, window, cx);
                }
            });
        }

        // Mouse up: end any active drag.
        {
            let state = self.state.clone();
            window.on_mouse_event(move |_ev: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                state.update(cx, |state, cx| {
                    if state.drag_mode != DragMode::None {
                        state.drag_mode = DragMode::None;
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }

        // Keyboard input for active inline cell editor (captured so parent/editor never steals keys).
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            window.on_key_event(move |ev: &KeyDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                if state.read(cx).editing_cell().is_none() {
                    return;
                }

                let key = ev.keystroke.key.as_str();
                let mods = &ev.keystroke.modifiers;
                let primary = mods.control || mods.platform;

                // Enter -> commit inline edit.
                if key == "enter" && !primary && !mods.alt {
                    cx.stop_propagation();
                    let action = state.update(cx, |state, cx| {
                        let act = state.commit_inline_edit_buffer();
                        cx.notify();
                        window.refresh();
                        act
                    });
                    if let Some(act) = action {
                        (on_action)(act, window, cx);
                    }
                    return;
                }

                // Escape -> cancel inline edit.
                if key == "escape" {
                    cx.stop_propagation();
                    let action = state.update(cx, |state, cx| {
                        let act = state.cancel_inline_edit_buffer();
                        cx.notify();
                        window.refresh();
                        act
                    });
                    if let Some(act) = action {
                        (on_action)(act, window, cx);
                    }
                    return;
                }

                // Ctrl+Shift+N / Cmd+Shift+N -> toggle NULL.
                if primary && mods.shift && !mods.alt && key.eq_ignore_ascii_case("n") {
                    cx.stop_propagation();
                    state.update(cx, |state, cx| {
                        if state.edit_toggle_null() {
                            cx.notify();
                            window.refresh();
                        }
                    });
                    return;
                }

                // Ctrl+V / Cmd+V -> paste into inline editor.
                if primary && !mods.shift && !mods.alt && key.eq_ignore_ascii_case("v") {
                    cx.stop_propagation();
                    if let Some(pasted) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        state.update(cx, |state, cx| {
                            if state.edit_push_str(&pasted) {
                                cx.notify();
                                window.refresh();
                            }
                        });
                    }
                    return;
                }

                // Backspace -> delete last char (or clear NULL to "").
                if key == "backspace" && !mods.alt {
                    cx.stop_propagation();
                    state.update(cx, |state, cx| {
                        if state.edit_backspace() {
                            cx.notify();
                            window.refresh();
                        }
                    });
                    return;
                }

                // Printable characters.
                if !primary && !mods.alt {
                    let text_to_insert: Option<String> =
                        if let Some(ref key_char) = ev.keystroke.key_char {
                            Some(key_char.clone())
                        } else if key == "space" {
                            Some(" ".to_string())
                        } else {
                            None
                        };
                    if let Some(chars) = text_to_insert {
                        cx.stop_propagation();
                        state.update(cx, |state, cx| {
                            if state.edit_push_str(&chars) {
                                cx.notify();
                                window.refresh();
                            }
                        });
                    }
                }
            });
        }
    }
}
