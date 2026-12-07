//! Custom GPUI `Element` for the SQL editor bypassing Taffy for viewport lines.
//!
//! Renders O(1) visible lines with per-line `ShapedLine` caching, line-number
//! gutter, active-line highlight, single/multi-line selection rectangles,
//! IME marked-text underline, caret + screen-position tracking for autocomplete
//! anchoring, custom draggable vertical scrollbar, and mouse + keyboard + IME
//! event handling.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Corners, CursorStyle, DefiniteLength, DispatchPhase,
    Element, ElementId, ElementInputHandler, Entity, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, IntoElement, KeyDownEvent, LayoutId, Length, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollWheelEvent, SharedString, Style,
    TextRun, Window, fill, hsla, point, px, size,
};

use crate::editor::buffer::{
    CachedGutterLine, CachedShapedLine, EDITOR_PAD_TOP, EditorActionCallback, GUTTER_PAD_RIGHT,
    SqlEditorState, TEXT_PAD_LEFT,
};
use crate::editor::highlight::{StatementContext, build_text_runs};
use crate::editor::{CompletionKey, SqlEditorAction};
use crate::tokens::{ThemeTokens, theme};

pub struct SqlEditorPrepaintState {
    hitbox: Hitbox,
    text_hitbox: Hitbox,
}

pub struct SqlEditorElement {
    id: ElementId,
    state: Entity<SqlEditorState>,
    on_action: EditorActionCallback,
    on_completion_key: Option<CompletionKeyCallback>,
    tokens: ThemeTokens,
}

/// Returns `true` when the popup consumed the key.
type CompletionKeyCallback = Rc<dyn Fn(CompletionKey, &mut Window, &mut App) -> bool>;

impl SqlEditorElement {
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<SqlEditorState>,
        on_action: impl Fn(SqlEditorAction, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            state,
            on_action: Rc::new(on_action),
            on_completion_key: None,
            tokens: theme(),
        }
    }

    /// Offer Up / Down / Enter / Tab / Escape to a completion popup first.
    pub fn on_completion_key(
        mut self,
        handler: impl Fn(CompletionKey, &mut Window, &mut App) -> bool + 'static,
    ) -> Self {
        self.on_completion_key = Some(Rc::new(handler));
        self
    }

    pub fn with_tokens(mut self, tokens: ThemeTokens) -> Self {
        self.tokens = tokens;
        self
    }
}

impl IntoElement for SqlEditorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SqlEditorElement {
    type RequestLayoutState = ();
    type PrepaintState = SqlEditorPrepaintState;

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
        // GPUI routes a key press only through the nodes on the path to the node that owns the
        // focused handle. The key listeners registered in `paint` live on this element's node, so
        // the editor must claim its focus handle here; otherwise printable text still arrives
        // (input handler) but Backspace, arrows, Home/End, Ctrl+A/Z/C/V, Enter and Ctrl+Enter do not.
        if let Some(fh) = self.state.read(cx).focus_handle().cloned() {
            window.set_focus_handle(&fh, cx);
        }

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let text_bounds = self.state.update(cx, |state, _cx| {
            state.viewport_bounds = bounds;
            state.clamp_scroll();
            let ox: f32 = bounds.origin.x.into();
            let oy: f32 = bounds.origin.y.into();
            let bw: f32 = bounds.size.width.into();
            let bh: f32 = bounds.size.height.into();
            let gw = state.gutter_width();
            let sb = if state.scrollbar_track_rect().is_some() {
                state.scrollbar_width
            } else {
                0.0
            };
            Bounds {
                origin: point(px(ox + gw), px(oy)),
                size: size(px((bw - gw - sb).max(0.0)), px(bh)),
            }
        });

        let text_hitbox = window.insert_hitbox(text_bounds, HitboxBehavior::Normal);

        SqlEditorPrepaintState {
            hitbox,
            text_hitbox,
        }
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
        let _perf = crate::perf::EditorPaintGuard::new();
        let tokens = self.tokens.clone();
        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();

        // Register IME input handler when focused.
        let focus_handle = self.state.read(cx).focus_handle().cloned();
        let is_focused = focus_handle
            .as_ref()
            .is_some_and(|fh| fh.is_focused(window));
        if let Some(fh) = focus_handle.as_ref() {
            window.handle_input(fh, ElementInputHandler::new(bounds, self.state.clone()), cx);
        }

        // Set I-beam cursor over editable text area.
        window.set_cursor_style(CursorStyle::IBeam, &prepaint.text_hitbox);

        let font_size = px(tokens.text_md);
        let gutter_font_size = px(tokens.text_xs);
        let mono_font = tokens.mono_font();
        let on_action_for_state = self.on_action.clone();

        // Measure monospace single-digit advance width once per paint for crisp gutter sizing.
        let sample_digit = window.text_system().shape_line(
            SharedString::from("0"),
            font_size,
            &[TextRun {
                len: 1,
                font: mono_font.clone(),
                color: tokens.text_primary,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );
        let char_w = f32::from(sample_digit.width).max(6.0);

        self.state.update(cx, |state, cx| {
            state.action_callback = Some(on_action_for_state);
            state.approx_char_width = char_w;
            state.frame_counter = state.frame_counter.wrapping_add(1);
            let frame_id = state.frame_counter;
            let schema_gen = state.schema_generation;

            let lh = state.line_height_safe();
            let scroll_y = state.scroll_y;
            let scroll_x = state.scroll_x;
            let gw = state.gutter_width();
            let track_rect = state.scrollbar_track_rect();
            let thumb_rect = state.thumb_rect();
            let content_right = if track_rect.is_some() {
                ox + bw - state.scrollbar_width
            } else {
                ox + bw
            };
            let text_area_x = ox + gw;
            let text_area_w = (content_right - text_area_x).max(0.0);
            let text_origin_x = text_area_x + TEXT_PAD_LEFT - scroll_x;

            let visible = state.visible_line_range();
            let (cursor_line, _) = state.cursor_line_col();
            let cursor_byte = state.cursor_byte();
            let selection = state.selection_range();
            let marked = state.marked_range();

            // Build bounded local table/alias context once for the visible viewport.
            let schema_arc = state.schema_cache().cloned();
            let stmt_ctx = StatementContext::from_line_window(
                &state.line_cache,
                visible.clone(),
                schema_arc.as_deref(),
            );
            let ctx_hash = stmt_ctx.fingerprint;

            // Reset cursor screen position; updated below if cursor line is visible.
            state.cursor_screen_position = None;

            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                // 1. Editor & gutter backgrounds + gutter separator hairline
                window.paint_quad(fill(bounds, tokens.bg_input));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(ox), px(oy)),
                        size: size(px(gw), px(bh)),
                    },
                    tokens.bg_sidebar,
                ));
                window.paint_quad(fill(
                    Bounds {
                        origin: point(px(text_area_x), px(oy)),
                        size: size(px(1.0), px(bh)),
                    },
                    tokens.border_subtle,
                ));

                // 2. Active-line highlight + gutter line numbers
                let active_line_bg = hsla(
                    tokens.bg_surface.h,
                    tokens.bg_surface.s,
                    tokens.bg_surface.l,
                    0.55,
                );
                let active_gutter_bg = hsla(
                    tokens.bg_surface.h,
                    tokens.bg_surface.s,
                    tokens.bg_surface.l,
                    0.45,
                );

                for line_idx in visible.clone() {
                    let line_y = oy + EDITOR_PAD_TOP + (line_idx as f32 * lh) - scroll_y;
                    let is_active = line_idx == cursor_line;

                    if is_active {
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(ox), px(line_y)),
                                size: size(px(gw), px(lh)),
                            },
                            active_gutter_bg,
                        ));
                        window.paint_quad(fill(
                            Bounds {
                                origin: point(px(text_area_x + 1.0), px(line_y)),
                                size: size(px((text_area_w - 1.0).max(0.0)), px(lh)),
                            },
                            active_line_bg,
                        ));
                    }

                    // Gutter line number (cached)
                    let gkey = (line_idx, is_active);
                    let g_entry = state.gutter_lines.entry(gkey).or_insert_with(|| {
                        let num_str: SharedString = (line_idx + 1).to_string().into();
                        let color = if is_active {
                            tokens.text_secondary
                        } else {
                            tokens.text_disabled
                        };
                        let run = TextRun {
                            len: num_str.len(),
                            font: mono_font.clone(),
                            color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window.text_system().shape_line(
                            num_str,
                            gutter_font_size,
                            &[run],
                            None,
                        );
                        CachedGutterLine {
                            line: shaped,
                            last_used_frame: frame_id,
                        }
                    });
                    g_entry.last_used_frame = frame_id;
                    let num_w: f32 = g_entry.line.width.into();
                    let num_x = (ox + gw - GUTTER_PAD_RIGHT - num_w).max(ox + 2.0);
                    let num_y = line_y + ((lh - tokens.text_xs) * 0.5 - 1.0).max(0.0);
                    let _ = g_entry
                        .line
                        .paint(point(px(num_x), px(num_y)), px(lh), window, cx);
                }

                // 3. Text viewport: selections, syntax-highlighted lines, IME underline, caret
                let text_clip = Bounds {
                    origin: point(px(text_area_x + 1.0), px(oy)),
                    size: size(px((text_area_w - 1.0).max(0.0)), px(bh)),
                };
                let selection_bg = hsla(tokens.accent.h, tokens.accent.s, tokens.accent.l, 0.28);
                let text_y_offset = ((lh - tokens.text_md) * 0.5 - 1.5).max(0.0);

                window.with_content_mask(Some(ContentMask { bounds: text_clip }), |window| {
                    for line_idx in visible {
                        let line_y = oy + EDITOR_PAD_TOP + (line_idx as f32 * lh) - scroll_y;
                        let line_start = state.rope.line_to_byte(line_idx);
                        let Some(entry) = state.line_cache.lines().get(line_idx) else {
                            continue;
                        };
                        let content_len = entry.content_len;
                        let line_content_end = line_start + content_len;
                        let line_full_end = line_content_end + entry.eol.len();

                        // Compute line-relative IME marked subrange if any.
                        let marked_subrange: Option<Range<usize>> = marked.as_ref().and_then(|m| {
                            if m.end <= line_start || m.start >= line_content_end {
                                None
                            } else {
                                Some(
                                    m.start.saturating_sub(line_start)
                                        ..m.end.min(line_content_end).saturating_sub(line_start),
                                )
                            }
                        });

                        // Shape or fetch cached ShapedLine.
                        let transient_marked_line = if marked_subrange.is_some() {
                            let line_text = state.line_content_str(line_idx);
                            let runs = build_text_runs(
                                &line_text,
                                entry,
                                schema_arc.as_deref(),
                                &stmt_ctx,
                                &tokens,
                                marked_subrange.clone(),
                            );
                            Some(window.text_system().shape_line(
                                SharedString::from(line_text),
                                font_size,
                                &runs,
                                None,
                            ))
                        } else {
                            let needs_shape = match state.shaped_lines.get(&line_idx) {
                                Some(cached) => {
                                    cached.schema_gen != schema_gen
                                        || cached.context_hash != ctx_hash
                                }
                                None => true,
                            };
                            if needs_shape {
                                let line_text = state.line_content_str(line_idx);
                                let runs = build_text_runs(
                                    &line_text,
                                    entry,
                                    schema_arc.as_deref(),
                                    &stmt_ctx,
                                    &tokens,
                                    None,
                                );
                                let shaped = window.text_system().shape_line(
                                    SharedString::from(line_text),
                                    font_size,
                                    &runs,
                                    None,
                                );
                                state.shaped_lines.insert(
                                    line_idx,
                                    CachedShapedLine {
                                        line: shaped,
                                        schema_gen,
                                        context_hash: ctx_hash,
                                        last_used_frame: frame_id,
                                    },
                                );
                            }
                            if let Some(cached) = state.shaped_lines.get_mut(&line_idx) {
                                cached.last_used_frame = frame_id;
                            }
                            None
                        };

                        let shaped_ref = transient_marked_line
                            .as_ref()
                            .or_else(|| state.shaped_lines.get(&line_idx).map(|c| &c.line));

                        let Some(shaped) = shaped_ref else {
                            continue;
                        };

                        // 3a. Selection rectangle for this line (single or multi-line)
                        if !selection.is_empty()
                            && selection.start < line_full_end
                            && selection.end > line_start
                        {
                            let sel_local_start =
                                selection.start.saturating_sub(line_start).min(content_len);
                            let sel_local_end = selection
                                .end
                                .min(line_content_end)
                                .saturating_sub(line_start);
                            let spans_eol = selection.end > line_content_end;

                            let x0: f32 =
                                text_origin_x + f32::from(shaped.x_for_index(sel_local_start));
                            let mut x1: f32 =
                                text_origin_x + f32::from(shaped.x_for_index(sel_local_end));
                            if spans_eol {
                                x1 += char_w * 0.75;
                            }
                            if x1 > x0 {
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(x0), px(line_y)),
                                        size: size(px(x1 - x0), px(lh)),
                                    },
                                    selection_bg,
                                ));
                            }
                        }

                        // 3b. Paint syntax-highlighted line
                        if !shaped.text.is_empty() {
                            let _ = shaped.paint(
                                point(px(text_origin_x), px(line_y + text_y_offset)),
                                px(lh),
                                window,
                                cx,
                            );
                        }

                        // 3c. Caret + screen position anchor for autocomplete popup
                        if line_idx == cursor_line {
                            let local_cursor = cursor_byte
                                .saturating_sub(line_start)
                                .min(shaped.text.len());
                            let caret_x =
                                text_origin_x + f32::from(shaped.x_for_index(local_cursor));

                            // Anchor right below the caret line so popups sit cleanly underneath.
                            state.cursor_screen_position =
                                Some(point(px(caret_x), px(line_y + lh)));

                            if is_focused {
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(caret_x), px(line_y + 2.0)),
                                        size: size(px(2.0), px((lh - 4.0).max(8.0))),
                                    },
                                    tokens.accent_hover,
                                ));
                            }
                        }
                    }
                });

                // 4. Custom draggable vertical scrollbar
                if let (Some(track), Some(thumb)) = (track_rect, thumb_rect) {
                    window.paint_quad(fill(track, tokens.scrollbar_track()));
                    let thumb_color = if state.drag_thumb.is_some() {
                        let base = tokens.scrollbar_thumb();
                        hsla(base.h, base.s, (base.l + 0.12).min(1.0), 0.95)
                    } else {
                        tokens.scrollbar_thumb()
                    };
                    let mut thumb_quad = fill(thumb, thumb_color);
                    thumb_quad.corner_radii = Corners::all(px(3.0));
                    window.paint_quad(thumb_quad);
                }
            });

            state.evict_caches_if_needed();
        });

        // -------------------------------------------------------------------
        // Mouse & Keyboard event wiring
        // -------------------------------------------------------------------
        let hitbox = prepaint.hitbox.clone();

        // Scroll wheel (vertical + horizontal / Shift+wheel)
        {
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                state.update(cx, |state, cx| {
                    let lh = state.line_height_safe();
                    let (mut dx, mut dy): (f32, f32) = match ev.delta {
                        ScrollDelta::Lines(lines) => (lines.x * lh * 3.0, lines.y * lh * 3.0),
                        ScrollDelta::Pixels(p) => (p.x.into(), p.y.into()),
                    };
                    if ev.modifiers.shift && dx.abs() <= f32::EPSILON {
                        dx = dy;
                        dy = 0.0;
                    }
                    let prev_y = state.scroll_y;
                    let prev_x = state.scroll_x;
                    state.scroll_by_xy(-dx, -dy);
                    if (state.scroll_y - prev_y).abs() > f32::EPSILON
                        || (state.scroll_x - prev_x).abs() > f32::EPSILON
                    {
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }

        // Mouse down (left): focus, scrollbar drag/jump, or click/double/triple-click selection
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || ev.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let pos = ev.position;
                let px_y: f32 = pos.y.into();
                let click_count = ev.click_count;
                let extend = ev.modifiers.shift;

                let (focus_to_set, action) = state.update(cx, |state, cx| {
                    let fh = state.focus_handle().cloned();

                    if let Some(thumb) = state.thumb_rect()
                        && thumb.contains(&pos)
                    {
                        state.drag_thumb = Some((px_y, state.scroll_y));
                        cx.notify();
                        window.refresh();
                        return (fh, None);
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
                        return (fh, None);
                    }

                    let byte = state.hit_test_byte_offset(pos);
                    if click_count >= 3 {
                        state.select_line_at(byte);
                        state.dragging_selection = false;
                    } else if click_count == 2 {
                        state.select_word_at(byte);
                        state.dragging_selection = false;
                    } else {
                        state.set_cursor_byte(byte, extend);
                        state.dragging_selection = true;
                    }
                    state.ensure_cursor_visible();
                    cx.notify();
                    window.refresh();
                    (fh, Some(SqlEditorAction::CursorMoved))
                });

                if let Some(fh) = focus_to_set {
                    window.focus(&fh);
                    // The app root is a tracked-focus div whose own mouse-down handler re-focuses it in the
                    // bubble phase unless the event was claimed here; without this the editor lost focus
                    // the instant it received it and every key press went to the root.
                    window.prevent_default();
                }
                if let Some(action) = action {
                    (on_action)(action, window, cx);
                }
            });
        }

        // Mouse move: drag scrollbar thumb or drag text selection
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let pos = ev.position;
                let action = state.update(cx, |state, cx| {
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
                        return None;
                    }

                    if state.dragging_selection {
                        let byte = state.hit_test_byte_offset(pos);
                        if byte != state.cursor_byte() {
                            state.set_cursor_byte(byte, true);
                            state.ensure_cursor_visible();
                            cx.notify();
                            window.refresh();
                            return Some(SqlEditorAction::CursorMoved);
                        }
                    }

                    None
                });

                if let Some(action) = action {
                    (on_action)(action, window, cx);
                }
            });
        }

        // Mouse up: end scrollbar / selection drags
        {
            let state = self.state.clone();
            window.on_mouse_event(move |_ev: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                state.update(cx, |state, cx| {
                    if state.drag_thumb.is_some() || state.dragging_selection {
                        state.drag_thumb = None;
                        state.dragging_selection = false;
                        cx.notify();
                        window.refresh();
                    }
                });
            });
        }

        // Keyboard handling when focused
        {
            let state = self.state.clone();
            let on_action = self.on_action.clone();
            let on_completion_key = self.on_completion_key.clone();
            window.on_key_event(move |ev: &KeyDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let is_focused = state
                    .read(cx)
                    .focus_handle()
                    .is_some_and(|fh| fh.is_focused(window));
                if !is_focused {
                    return;
                }

                let key = ev.keystroke.key.as_str();
                let mods = &ev.keystroke.modifiers;
                let primary = mods.control || mods.platform;
                let shift = mods.shift;
                let alt = mods.alt;

                // 0. An open completion popup gets the unmodified navigation keys first.
                if !primary
                    && !alt
                    && !shift
                    && let Some(handler) = &on_completion_key
                {
                    let completion_key = match key {
                        "up" => Some(CompletionKey::Previous),
                        "down" => Some(CompletionKey::Next),
                        "enter" => Some(CompletionKey::Enter),
                        "tab" => Some(CompletionKey::Tab),
                        "escape" => Some(CompletionKey::Escape),
                        _ => None,
                    };
                    if let Some(completion_key) = completion_key
                        && handler(completion_key, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                }

                // 1. Semantic editor shortcuts
                if primary && !alt && key == "enter" {
                    cx.stop_propagation();
                    (on_action)(SqlEditorAction::RunAtCursor, window, cx);
                    return;
                }
                if mods.control && !alt && !shift && key == "space" {
                    cx.stop_propagation();
                    (on_action)(SqlEditorAction::TriggerAutocomplete, window, cx);
                    return;
                }
                if primary && shift && !alt && key.eq_ignore_ascii_case("f") {
                    cx.stop_propagation();
                    (on_action)(SqlEditorAction::FormatDocument, window, cx);
                    return;
                }
                if primary && !shift && !alt && key.eq_ignore_ascii_case("s") {
                    cx.stop_propagation();
                    (on_action)(SqlEditorAction::SaveFile, window, cx);
                    return;
                }

                // 2. Undo / Redo
                if primary && !alt && key.eq_ignore_ascii_case("z") {
                    cx.stop_propagation();
                    let changed = state.update(cx, |state, cx| {
                        let ok = if shift { state.redo() } else { state.undo() };
                        if ok {
                            state.ensure_cursor_visible();
                            cx.notify();
                            window.refresh();
                        }
                        ok
                    });
                    if changed {
                        (on_action)(SqlEditorAction::TextChanged, window, cx);
                    }
                    return;
                }
                if primary && !shift && !alt && key.eq_ignore_ascii_case("y") {
                    cx.stop_propagation();
                    let changed = state.update(cx, |state, cx| {
                        let ok = state.redo();
                        if ok {
                            state.ensure_cursor_visible();
                            cx.notify();
                            window.refresh();
                        }
                        ok
                    });
                    if changed {
                        (on_action)(SqlEditorAction::TextChanged, window, cx);
                    }
                    return;
                }

                // 3. Select All / Clipboard (Copy / Cut / Paste)
                if primary && !shift && !alt && key.eq_ignore_ascii_case("a") {
                    cx.stop_propagation();
                    state.update(cx, |state, cx| {
                        state.select_all();
                        cx.notify();
                        window.refresh();
                    });
                    (on_action)(SqlEditorAction::CursorMoved, window, cx);
                    return;
                }
                if primary && !shift && !alt && key.eq_ignore_ascii_case("c") {
                    cx.stop_propagation();
                    if let Some(selected) = state.read(cx).selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                    }
                    return;
                }
                if primary && !shift && !alt && key.eq_ignore_ascii_case("x") {
                    cx.stop_propagation();
                    if let Some(selected) = state.read(cx).selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                        state.update(cx, |state, cx| {
                            state.insert_text("");
                            state.ensure_cursor_visible();
                            cx.notify();
                            window.refresh();
                        });
                        (on_action)(SqlEditorAction::TextChanged, window, cx);
                    }
                    return;
                }
                if primary && !shift && !alt && key.eq_ignore_ascii_case("v") {
                    cx.stop_propagation();
                    if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        state.update(cx, |state, cx| {
                            state.insert_text(&pasted);
                            state.ensure_cursor_visible();
                            cx.notify();
                            window.refresh();
                        });
                        (on_action)(SqlEditorAction::TextChanged, window, cx);
                    }
                    return;
                }

                // 4. Editing keys (Backspace, Delete, Enter, Tab)
                if !alt {
                    match key {
                        "backspace" => {
                            cx.stop_propagation();
                            let before_len = state.read(cx).len_bytes();
                            let before_cursor = state.read(cx).cursor_byte();
                            state.update(cx, |state, cx| {
                                if primary && state.selection_range().is_empty() {
                                    state.move_word_left(true);
                                }
                                state.backspace();
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            if state.read(cx).len_bytes() != before_len
                                || state.read(cx).cursor_byte() != before_cursor
                            {
                                (on_action)(SqlEditorAction::TextChanged, window, cx);
                            }
                            return;
                        }
                        "delete" => {
                            cx.stop_propagation();
                            let before_len = state.read(cx).len_bytes();
                            state.update(cx, |state, cx| {
                                if primary && state.selection_range().is_empty() {
                                    state.move_word_right(true);
                                }
                                state.delete_forward();
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            if state.read(cx).len_bytes() != before_len {
                                (on_action)(SqlEditorAction::TextChanged, window, cx);
                            }
                            return;
                        }
                        "enter" if !primary => {
                            cx.stop_propagation();
                            state.update(cx, |state, cx| {
                                state.insert_text("\n");
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            (on_action)(SqlEditorAction::TextChanged, window, cx);
                            return;
                        }
                        "tab" if !primary => {
                            cx.stop_propagation();
                            state.update(cx, |state, cx| {
                                state.insert_text("  ");
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            (on_action)(SqlEditorAction::TextChanged, window, cx);
                            return;
                        }
                        _ => {}
                    }
                }

                // 5. Navigation keys (with Shift selection & Ctrl/Cmd word/doc jumps)
                if !alt {
                    let navigated = match key {
                        "left" => {
                            state.update(cx, |state, cx| {
                                if primary {
                                    state.move_word_left(shift);
                                } else {
                                    state.move_left(shift);
                                }
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "right" => {
                            state.update(cx, |state, cx| {
                                if primary {
                                    state.move_word_right(shift);
                                } else {
                                    state.move_right(shift);
                                }
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "up" if !primary => {
                            state.update(cx, |state, cx| {
                                state.move_up(shift);
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "down" if !primary => {
                            state.update(cx, |state, cx| {
                                state.move_down(shift);
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "home" => {
                            state.update(cx, |state, cx| {
                                if primary {
                                    state.set_cursor_byte(0, shift);
                                } else {
                                    state.move_home(shift);
                                }
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "end" => {
                            state.update(cx, |state, cx| {
                                if primary {
                                    let len = state.len_bytes();
                                    state.set_cursor_byte(len, shift);
                                } else {
                                    state.move_end(shift);
                                }
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "pageup" => {
                            state.update(cx, |state, cx| {
                                state.move_page_up(shift);
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        "pagedown" => {
                            state.update(cx, |state, cx| {
                                state.move_page_down(shift);
                                state.ensure_cursor_visible();
                                cx.notify();
                                window.refresh();
                            });
                            true
                        }
                        _ => false,
                    };

                    if navigated {
                        cx.stop_propagation();
                        (on_action)(SqlEditorAction::CursorMoved, window, cx);
                    }
                }
            });
        }
    }
}
