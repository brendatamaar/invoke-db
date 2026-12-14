//! GPUI rendering of the Sessions & Locks monitor.

use std::rc::Rc;

use db_core::driver::DbEngine;
use db_core::monitor::{SessionInfo, SessionState, format_duration_ms};
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    BannerKind, ButtonVariant, IconName, PillTone, TextStyleExt, ThemeTokens, banner,
    button_compact, button_compact_disabled, button_compact_with_icon, button_quiet_danger,
    divider_v, icon_button, input_shell, pill, segmented_well, status_pill, tooltip,
};

use super::{
    AutoRefresh, MonitorAction, MonitorRow, MonitorViewState, SortKey, query_preview, refreshed_ago,
};

/// Rows rendered at most (the snapshot itself is capped server-side).
const MAX_RENDERED_ROWS: usize = 1_000;
const QUERY_PREVIEW_CHARS: usize = 140;
const DETAIL_QUERY_CHARS: usize = 4_000;

const COL_ID: f32 = 84.0;
const COL_USER: f32 = 110.0;
const COL_DB: f32 = 110.0;
const COL_STATE: f32 = 140.0;
const COL_DURATION: f32 = 84.0;
const COL_WAIT: f32 = 170.0;
const COL_BLOCKED_BY: f32 = 120.0;

type ActionCb = Rc<dyn Fn(MonitorAction, &mut Window, &mut App)>;

fn click(
    cb: &ActionCb,
    action: MonitorAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

fn state_color(state: &SessionState, tokens: &ThemeTokens) -> Hsla {
    match state {
        SessionState::Active | SessionState::FastPathCall => tokens.add_ink,
        SessionState::Idle => tokens.ink_faint,
        SessionState::IdleInTransaction => tokens.warning,
        SessionState::IdleInTransactionAborted => tokens.danger,
        SessionState::Disabled | SessionState::Background => tokens.accent,
        SessionState::Unknown(_) => tokens.ink_faint,
    }
}

fn engine_label(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PG",
        DbEngine::MySql => "MySQL",
        DbEngine::Sqlite => "SQLite",
    }
}

fn body_text(text: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .text_style(&::tokens::TEXT_BODY, tokens)
        .text_color(color)
        .child(text.into())
}

fn small_text(text: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .text_color(color)
        .child(text.into())
}

fn mono(text: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
        .text_color(color)
        .child(text.into())
}

fn disabled_button(
    id: impl Into<gpui::ElementId>,
    text: &'static str,
    tokens: &ThemeTokens,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(tokens.control_height_compact))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_raised)
        .border_1()
        .border_color(tokens.line)
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .font_weight(FontWeight::MEDIUM)
        .text_color(tokens.ink_faint)
        .cursor_default()
        .child(text)
        .into_any_element()
}

/// Mouse-first Sessions & Locks view.
///
/// * `now_ms` – caller clock, same base as passed to
///   `MonitorViewState::on_tool_query_result` (for "updated Ns ago").
/// * `filter_input` – the coordinator's text input bound to
///   `MonitorViewState::set_filter`; when `None` the current filter is shown
///   read-only.
pub fn render_monitor_view(
    state: &MonitorViewState,
    now_ms: u64,
    filter_input: Option<AnyElement>,
    tokens: &ThemeTokens,
    on_action: impl Fn(MonitorAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: ActionCb = Rc::new(on_action);

    let mut root = div()
        .id("monitor-view")
        .flex()
        .flex_col()
        .size_full()
        .min_h_0()
        .bg(tokens.bg_panel)
        .child(render_toolbar(state, now_ms, filter_input, tokens, &cb));

    if let Some(reason) = &state.unsupported {
        return root
            .child(
                div()
                    .p(px(tokens.spacing_lg))
                    .child(banner(
                        BannerKind::Info,
                        format!(
                            "Session & lock monitoring is not available for this connection: {reason}"
                        ),
                        tokens,
                    )),
            )
            .into_any_element();
    }

    let banners = render_banners(state, tokens, &cb);
    if !banners.is_empty() {
        root = root.child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap(px(tokens.spacing_xs))
                .px(px(tokens.spacing_md))
                .py(px(tokens.spacing_sm))
                .border_b_1()
                .border_color(tokens.line)
                .children(banners),
        );
    }

    if state.snapshot.is_none() {
        let msg = if state.is_refreshing() {
            "Loading sessions…"
        } else {
            "No data yet — press Refresh."
        };
        return root
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(body_text(msg, tokens.ink_muted, tokens)),
            )
            .into_any_element();
    }

    let rows = state.rows();
    let total_rows = rows.len();
    let mut body = div()
        .id("monitor-table-body")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .bg(tokens.bg_panel)
        .overflow_y_scroll();
    for row in rows.iter().take(MAX_RENDERED_ROWS) {
        body = body.child(render_row(row, state, tokens, &cb));
    }
    if total_rows == 0 {
        body = body.child(div().p(px(tokens.spacing_lg)).child(body_text(
            if state.filter.trim().is_empty() {
                "No sessions to show (idle sessions are hidden)."
            } else {
                "No session matches the filter."
            },
            tokens.ink_muted,
            tokens,
        )));
    } else if total_rows > MAX_RENDERED_ROWS {
        body = body.child(div().p(px(tokens.spacing_sm)).child(small_text(
            format!(
                "… {} more sessions (refine the filter)",
                total_rows - MAX_RENDERED_ROWS
            ),
            tokens.ink_muted,
            tokens,
        )));
    }

    let table = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .bg(tokens.bg_panel)
        .overflow_hidden()
        .child(render_header(state, tokens, &cb))
        .child(body);

    root = root.child(table);
    if let Some(selected) = state.selected_session() {
        root = root.child(render_detail(selected, state, tokens, &cb));
    }
    root.into_any_element()
}

fn render_toolbar(
    state: &MonitorViewState,
    now_ms: u64,
    filter_input: Option<AnyElement>,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let (sessions, blocked, roots) = state.counts();
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .child(
            div()
                .text_style(&::tokens::TEXT_TITLE, tokens)
                .text_color(tokens.ink)
                .child("Sessions & Locks"),
        )
        .child(pill(engine_label(state.engine), PillTone::Accent, tokens));

    if state.is_supported() && state.snapshot.is_some() {
        left = left
            .child(pill(
                format!("{sessions} sessions"),
                PillTone::Neutral,
                tokens,
            ))
            .child(pill(
                format!("{blocked} blocked"),
                if blocked > 0 {
                    PillTone::Warning
                } else {
                    PillTone::Neutral
                },
                tokens,
            ));
        if roots > 0 {
            left = left.child(pill(
                format!("{roots} root blocker(s)"),
                PillTone::Danger,
                tokens,
            ));
        }
    }

    let mut right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm));

    if state.is_supported() {
        // Filter slot.
        let filter = match filter_input {
            Some(el) => div().w(px(220.0)).child(el),
            None => input_shell(false, tokens)
                .w(px(220.0))
                .child(body_text(
                    if state.filter.is_empty() {
                        "Filter sessions…".to_string()
                    } else {
                        state.filter.clone()
                    },
                    if state.filter.is_empty() {
                        tokens.ink_faint
                    } else {
                        tokens.ink
                    },
                    tokens,
                )),
        };
        right = right.child(filter);
        if !state.filter.is_empty() {
            right = right.child(
                icon_button(
                    "monitor-clear-filter",
                    IconName::Close,
                    ButtonVariant::Ghost,
                    tokens,
                )
                .tooltip(tooltip("Clear filter"))
                .on_click(click(cb, MonitorAction::ClearFilter)),
            );
        }

        let hover_bg = tokens.bg_hover;
        let hover_ink = tokens.ink;
        let hide_idle_btn = {
            let base = div()
                .id("monitor-hide-idle")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .border_1()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .child("Hide idle")
                .on_click(click(cb, MonitorAction::ToggleHideIdle));
            if state.hide_idle {
                base.bg(tokens.accent_soft)
                    .border_color(tokens.accent)
                    .text_color(tokens.accent)
            } else {
                base.bg(tokens.bg_raised)
                    .border_color(tokens.line)
                    .text_color(tokens.ink_muted)
                    .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
            }
        };
        right = right.child(hide_idle_btn);

        // Auto-refresh segmented well.
        let mut well = segmented_well(tokens);
        for (i, choice) in AutoRefresh::CHOICES.iter().copied().enumerate() {
            let active = state.auto_refresh == choice;
            let mut seg = div()
                .id(("monitor-auto", i))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .cursor_pointer()
                .child(choice.label())
                .on_click(click(cb, MonitorAction::SetAutoRefresh(choice)));
            seg = if active {
                seg.bg(tokens.bg_raised)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tokens.ink)
            } else {
                seg.text_color(tokens.ink_muted)
                    .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
            };
            well = well.child(seg);
        }
        right = right.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_xs))
                .child(small_text("Auto", tokens.ink_muted, tokens))
                .child(well),
        );

        let mut ago = refreshed_ago(state.last_refresh_ms, now_ms);
        if let Some(ms) = state.last_elapsed_ms {
            ago.push_str(&format!(" · {ms:.0} ms"));
        }
        right = right
            .child(divider_v(tokens))
            .child(small_text(ago, tokens.ink_muted, tokens));

        right = right.child(if state.pending.is_some() {
            button_compact_disabled(
                "monitor-refresh-busy",
                IconName::Refresh,
                "Refreshing…",
                tokens,
            )
            .into_any_element()
        } else {
            button_compact_with_icon(
                "monitor-refresh",
                IconName::Refresh,
                "Refresh",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, MonitorAction::Refresh))
            .into_any_element()
        });
    }

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .min_h(px(tokens.toolbar_height))
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_xs))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(left)
        .child(right)
        .into_any_element()
}

fn render_banners(
    state: &MonitorViewState,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> Vec<AnyElement> {
    let mut out = Vec::new();

    if let Some(target) = state.confirm_terminate {
        let who = state
            .snapshot
            .as_ref()
            .and_then(|s| s.session(target))
            .map(|s| {
                format!(
                    "{}@{}",
                    s.user.as_deref().unwrap_or("?"),
                    s.database.as_deref().unwrap_or("?")
                )
            })
            .unwrap_or_default();
        out.push(
            banner(
                BannerKind::Danger,
                format!(
                    "Terminate session {target} ({who})? The connection is closed and its open \
                     transaction is rolled back."
                ),
                tokens,
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .gap(px(tokens.spacing_xs))
                    .child(
                        button_compact(
                            "monitor-dismiss-terminate",
                            "Keep session",
                            ButtonVariant::Secondary,
                            tokens,
                        )
                        .on_click(click(cb, MonitorAction::DismissConfirm)),
                    )
                    .child(
                        button_compact(
                            "monitor-confirm-terminate",
                            "Terminate",
                            ButtonVariant::Danger,
                            tokens,
                        )
                        .on_click(click(cb, MonitorAction::ConfirmTerminate)),
                    ),
            )
            .into_any_element(),
        );
    }

    if let Some(err) = &state.error {
        out.push(
            banner(BannerKind::Danger, err.clone(), tokens)
                .child(
                    button_compact(
                        "monitor-dismiss-error",
                        "Dismiss",
                        ButtonVariant::Ghost,
                        tokens,
                    )
                    .on_click(click(cb, MonitorAction::DismissNotice)),
                )
                .into_any_element(),
        );
    }

    if let Some(notice) = &state.notice {
        let kind = if notice.is_error {
            BannerKind::Danger
        } else {
            BannerKind::Success
        };
        out.push(
            banner(kind, notice.text.clone(), tokens)
                .child(
                    button_compact(
                        "monitor-dismiss-notice",
                        "Dismiss",
                        ButtonVariant::Ghost,
                        tokens,
                    )
                    .on_click(click(cb, MonitorAction::DismissNotice)),
                )
                .into_any_element(),
        );
    }

    if let Some(snap) = &state.snapshot {
        for cycle in snap.analysis.cycles() {
            let mut path: Vec<String> = cycle.iter().map(|id| id.to_string()).collect();
            if let Some(first) = path.first().cloned() {
                path.push(first);
            }
            out.push(
                banner(
                    BannerKind::Danger,
                    format!(
                        "Deadlock cycle: {} — the server will abort one of them.",
                        path.join(" → ")
                    ),
                    tokens,
                )
                .into_any_element(),
            );
        }
        for warning in &snap.warnings {
            out.push(banner(BannerKind::Warning, warning.clone(), tokens).into_any_element());
        }
    }
    out
}

fn header_cell(
    id: &'static str,
    text: &'static str,
    key: SortKey,
    width: Option<f32>,
    state: &MonitorViewState,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let active = state.sort.key == key;
    let arrow = match (active, state.sort.descending) {
        (true, true) => " ↓",
        (true, false) => " ↑",
        _ => "",
    };
    let hover = tokens.bg_hover;
    let mut cell = div()
        .id(id)
        .flex()
        .items_center()
        .h_full()
        .px(px(tokens.spacing_sm))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(if active { tokens.ink } else { tokens.ink_muted })
        .child(format!("{text}{arrow}"))
        .on_click(click(cb, MonitorAction::Sort(key)));
    cell = match width {
        Some(w) => cell.w(px(w)).flex_shrink_0(),
        None => cell.flex_1().min_w_0(),
    };
    cell.into_any_element()
}

fn render_header(state: &MonitorViewState, tokens: &ThemeTokens, cb: &ActionCb) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .w_full()
        .h(px(tokens.row_height))
        .bg(tokens.bg_raised)
        .border_b_1()
        .border_color(tokens.line)
        .child(header_cell(
            "monitor-h-blocking",
            "⚑",
            SortKey::Blocking,
            Some(28.0),
            state,
            tokens,
            cb,
        ))
        .child(header_cell(
            "monitor-h-id",
            "ID",
            SortKey::Id,
            Some(COL_ID),
            state,
            tokens,
            cb,
        ))
        .child(header_cell(
            "monitor-h-user",
            "USER",
            SortKey::User,
            Some(COL_USER),
            state,
            tokens,
            cb,
        ))
        .child(header_cell(
            "monitor-h-db",
            "DATABASE",
            SortKey::Database,
            Some(COL_DB),
            state,
            tokens,
            cb,
        ))
        .child(header_cell(
            "monitor-h-state",
            "STATE",
            SortKey::State,
            Some(COL_STATE),
            state,
            tokens,
            cb,
        ))
        .child(header_cell(
            "monitor-h-duration",
            "DURATION",
            SortKey::Duration,
            Some(COL_DURATION),
            state,
            tokens,
            cb,
        ))
        .child(
            div()
                .w(px(COL_WAIT))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .text_style(&::tokens::TEXT_LABEL, tokens)
                .text_color(tokens.ink_muted)
                .child("WAIT"),
        )
        .child(
            div()
                .w(px(COL_BLOCKED_BY))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .text_style(&::tokens::TEXT_LABEL, tokens)
                .text_color(tokens.ink_muted)
                .child("BLOCKED BY"),
        )
        .child(header_cell(
            "monitor-h-query",
            "QUERY",
            SortKey::Query,
            None,
            state,
            tokens,
            cb,
        ))
        .into_any_element()
}

fn render_row(
    row: &MonitorRow<'_>,
    state: &MonitorViewState,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let s = row.session;
    let id_num = s.id.get();
    let base_bg = if row.selected {
        tokens.bg_raised
    } else if row.is_root_blocker || row.in_cycle {
        tokens.remove_bg
    } else if row.is_blocked {
        tokens.warning_soft
    } else if row.related_to_selection {
        tokens.accent_soft
    } else {
        tokens.bg_panel
    };
    let hover = tokens.bg_hover;

    // Blocking marker column.
    let marker: AnyElement = if row.in_cycle {
        mono("⟲", tokens.remove_ink, tokens).into_any_element()
    } else if row.is_root_blocker {
        mono("⚑", tokens.remove_ink, tokens).into_any_element()
    } else if row.is_blocked {
        mono("⧗", tokens.warning, tokens).into_any_element()
    } else {
        div().into_any_element()
    };

    let mut id_cell = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w(px(COL_ID))
        .flex_shrink_0()
        .px(px(tokens.spacing_sm))
        .child(mono(s.id.to_string(), tokens.ink, tokens));
    if s.is_self {
        id_cell = id_cell.child(small_text("you", tokens.accent, tokens));
    }

    let mut state_cell = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w(px(COL_STATE))
        .flex_shrink_0()
        .px(px(tokens.spacing_sm))
        .overflow_hidden()
        .child(status_pill(
            s.state.label().to_string(),
            state_color(&s.state, tokens),
            tokens,
        ));
    if row.is_root_blocker && row.waiter_count > 0 {
        state_cell = state_cell.child(small_text(
            format!("+{}", row.waiter_count),
            tokens.remove_ink,
            tokens,
        ));
    }

    let duration = s
        .display_duration_ms()
        .map(format_duration_ms)
        .unwrap_or_default();

    // Blocked-by chips link to their blocker.
    let mut blocked_by = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w(px(COL_BLOCKED_BY))
        .flex_shrink_0()
        .px(px(tokens.spacing_sm))
        .overflow_hidden();
    for (i, blocker) in s.blocked_by.iter().take(3).enumerate() {
        let warn = tokens.warning;
        let hover_bg = tokens.bg_hover;
        blocked_by = blocked_by.child(
            div()
                .id((
                    "monitor-blocker-link",
                    (id_num as usize).wrapping_mul(8).wrapping_add(i),
                ))
                .px(px(tokens.spacing_xs))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.warning_soft)
                .cursor_pointer()
                .hover(move |st| st.bg(hover_bg))
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(warn)
                .child(format!("→{blocker}"))
                .on_click(click(cb, MonitorAction::Select(*blocker))),
        );
    }
    if s.blocked_by.len() > 3 {
        blocked_by = blocked_by.child(small_text(
            format!("+{}", s.blocked_by.len() - 3),
            tokens.ink_muted,
            tokens,
        ));
    }

    let query = s
        .query
        .as_deref()
        .map(|q| query_preview(q, QUERY_PREVIEW_CHARS))
        .unwrap_or_else(|| "—".into());
    let _ = state;

    div()
        .id(("monitor-row", id_num as usize))
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .h(px(tokens.row_height))
        .flex_shrink_0()
        .bg(base_bg)
        .border_b_1()
        .border_color(tokens.line)
        .cursor_pointer()
        .hover(move |st| st.bg(hover))
        .on_click(click(cb, MonitorAction::Select(s.id)))
        .child(
            div()
                .w(px(28.0))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .child(marker),
        )
        .child(id_cell)
        .child(
            div()
                .w(px(COL_USER))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(body_text(
                    s.user.clone().unwrap_or_default(),
                    tokens.ink_muted,
                    tokens,
                )),
        )
        .child(
            div()
                .w(px(COL_DB))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(body_text(
                    s.database.clone().unwrap_or_default(),
                    tokens.ink_muted,
                    tokens,
                )),
        )
        .child(state_cell)
        .child(
            div()
                .w(px(COL_DURATION))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .child(mono(duration, tokens.ink_muted, tokens)),
        )
        .child(
            div()
                .w(px(COL_WAIT))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(small_text(
                    s.wait.clone().unwrap_or_default(),
                    if row.is_blocked {
                        tokens.warning
                    } else {
                        tokens.ink_muted
                    },
                    tokens,
                )),
        )
        .child(blocked_by)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(mono(query, tokens.ink, tokens)),
        )
        .into_any_element()
}

fn detail_line(key: &'static str, value: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .child(
            div()
                .w(px(110.0))
                .flex_shrink_0()
                .child(small_text(key, tokens.ink_muted, tokens)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(small_text(value, tokens.ink, tokens)),
        )
}

fn render_detail(
    s: &SessionInfo,
    state: &MonitorViewState,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let analysis = state.snapshot.as_ref().map(|snap| &snap.analysis);
    let ms = |v: Option<u64>| v.map(format_duration_ms).unwrap_or_else(|| "—".into());

    let mut info = div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_xs))
        .flex_1()
        .min_w_0()
        .child(detail_line(
            "Client",
            format!(
                "{}  ·  {}",
                s.client_addr.as_deref().unwrap_or("—"),
                s.application.as_deref().unwrap_or("—")
            ),
            tokens,
        ))
        .child(detail_line(
            "Durations",
            format!(
                "query {}  ·  transaction {}  ·  state {}  ·  connected {}",
                ms(s.query_ms),
                ms(s.xact_ms),
                ms(s.state_ms),
                ms(s.backend_ms)
            ),
            tokens,
        ));
    if let Some(wait) = &s.wait {
        info = info.child(detail_line("Wait", wait.clone(), tokens));
    }
    if let Some(a) = analysis {
        if a.is_blocked(s.id) {
            let chain: Vec<String> = a.chain(s.id).iter().map(|id| id.to_string()).collect();
            let roots: Vec<String> = a.roots_of(s.id).iter().map(|id| id.to_string()).collect();
            info = info.child(detail_line(
                "Blocking chain",
                format!(
                    "{}{}",
                    chain.join(" → "),
                    if roots.is_empty() {
                        "  (deadlock cycle)".to_string()
                    } else {
                        format!("  ·  root blocker(s): {}", roots.join(", "))
                    }
                ),
                tokens,
            ));
        }
        if a.is_blocking(s.id) {
            let waiters = a.transitive_waiters(s.id);
            let direct: Vec<String> = a
                .direct_waiters(s.id)
                .iter()
                .map(|id| id.to_string())
                .collect();
            info = info.child(detail_line(
                "Blocks",
                format!(
                    "{} session(s) directly ({}) · {} in total",
                    direct.len(),
                    direct.join(", "),
                    waiters.len()
                ),
                tokens,
            ));
        }
    }
    for lock in s.locks.iter().take(8) {
        info = info.child(detail_line("Lock", lock.describe(), tokens));
    }

    let query_text = s
        .query
        .as_deref()
        .map(|q| {
            if q.chars().count() > DETAIL_QUERY_CHARS {
                let cut: String = q.chars().take(DETAIL_QUERY_CHARS).collect();
                format!("{cut}…")
            } else {
                q.to_string()
            }
        })
        .unwrap_or_else(|| "(no query text available)".into());

    // Actions.
    let busy = state.action_in_flight();
    let mut actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs));
    if analysis.is_some_and(|a| a.is_blocked(s.id)) {
        actions = actions.child(
            button_compact(
                "monitor-jump-blocker",
                "Go to blocker",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, MonitorAction::JumpToBlocker(s.id))),
        );
    }
    if s.is_self {
        actions = actions.child(small_text(
            "This is the monitor's own connection",
            tokens.ink_muted,
            tokens,
        ));
    } else if busy {
        actions = actions
            .child(disabled_button(
                "monitor-cancel-busy",
                "Cancel query",
                tokens,
            ))
            .child(disabled_button(
                "monitor-terminate-busy",
                "Terminate…",
                tokens,
            ));
    } else {
        actions = actions
            .child(
                button_compact(
                    "monitor-cancel",
                    "Cancel query",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(click(cb, MonitorAction::Cancel(s.id))),
            )
            .child(
                button_quiet_danger(
                    "monitor-terminate",
                    IconName::Stop,
                    "Terminate…",
                    tokens,
                )
                .on_click(click(cb, MonitorAction::Terminate(s.id))),
            );
    }

    div()
        .id("monitor-detail")
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .max_h(px(280.0))
        .overflow_y_scroll()
        .p(px(tokens.spacing_lg))
        .bg(tokens.bg_panel)
        .border_t_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens.spacing_sm))
                        .child(
                            div()
                                .text_style(&::tokens::TEXT_TITLE, tokens)
                                .text_color(tokens.ink)
                                .child(format!("Session {}", s.id)),
                        )
                        .child(status_pill(
                            s.state.label().to_string(),
                            state_color(&s.state, tokens),
                            tokens,
                        ))
                        .child(small_text(
                            format!(
                                "{}@{}",
                                s.user.as_deref().unwrap_or("?"),
                                s.database.as_deref().unwrap_or("?")
                            ),
                            tokens.ink_muted,
                            tokens,
                        )),
                )
                .child(actions),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(tokens.spacing_lg))
                .child(info)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .p(px(tokens.spacing_sm))
                        .rounded(px(tokens.radius_md))
                        .bg(tokens.bg_app)
                        .border_1()
                        .border_color(tokens.line)
                        .text_style(&::tokens::TEXT_CODE, tokens)
                        .text_color(tokens.ink)
                        .child(query_text),
                ),
        )
        .into_any_element()
}
