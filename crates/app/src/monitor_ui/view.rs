//! GPUI rendering of the Sessions & Locks monitor.

use std::rc::Rc;

use db_core::driver::DbEngine;
use db_core::monitor::{SessionInfo, SessionState, format_duration_ms};
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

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

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn click(
    cb: &ActionCb,
    action: MonitorAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

fn state_color(state: &SessionState, tokens: &ThemeTokens) -> Hsla {
    match state {
        SessionState::Active | SessionState::FastPathCall => tokens.success,
        SessionState::Idle => tokens.text_muted,
        SessionState::IdleInTransaction => tokens.warning,
        SessionState::IdleInTransactionAborted => tokens.danger,
        SessionState::Disabled | SessionState::Background => tokens.info,
        SessionState::Unknown(_) => tokens.text_disabled,
    }
}

fn engine_label(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PG",
        DbEngine::MySql => "MySQL",
        DbEngine::Sqlite => "SQLite",
    }
}

fn label(text: impl Into<SharedString>, color: Hsla, size: f32, tokens: &ThemeTokens) -> Div {
    div()
        .font_family(tokens.font_sans.clone())
        .text_size(px(size))
        .text_color(color)
        .child(text.into())
}

fn mono(text: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_sm))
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
        .items_center()
        .justify_center()
        .h(px(26.0))
        .px(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_surface)
        .border_1()
        .border_color(tokens.border_subtle)
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_sm))
        .font_weight(FontWeight::MEDIUM)
        .text_color(tokens.text_disabled)
        .child(text)
        .into_any_element()
}

fn banner(color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(with_alpha(color, 0.10))
        .border_1()
        .border_color(with_alpha(color, 0.35))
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
        .gap(px(tokens.spacing_sm))
        .p(px(tokens.spacing_md))
        .bg(tokens.bg_app)
        .child(render_toolbar(state, now_ms, filter_input, tokens, &cb));

    if let Some(reason) = &state.unsupported {
        return root
            .child(
                banner(tokens.info, tokens)
                    .flex_col()
                    .items_start()
                    .child(label(
                        "Session & lock monitoring is not available for this connection",
                        tokens.text_primary,
                        tokens.text_md,
                        tokens,
                    ))
                    .child(label(
                        reason.clone(),
                        tokens.text_secondary,
                        tokens.text_sm,
                        tokens,
                    )),
            )
            .into_any_element();
    }

    root = root.children(render_banners(state, tokens, &cb));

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
                    .child(label(msg, tokens.text_muted, tokens.text_md, tokens)),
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
        .overflow_y_scroll();
    for row in rows.iter().take(MAX_RENDERED_ROWS) {
        body = body.child(render_row(row, state, tokens, &cb));
    }
    if total_rows == 0 {
        body = body.child(div().p(px(tokens.spacing_md)).child(label(
            if state.filter.trim().is_empty() {
                "No sessions to show (idle sessions are hidden)."
            } else {
                "No session matches the filter."
            },
            tokens.text_muted,
            tokens.text_sm,
            tokens,
        )));
    } else if total_rows > MAX_RENDERED_ROWS {
        body = body.child(div().p(px(tokens.spacing_sm)).child(label(
            format!(
                "… {} more sessions (refine the filter)",
                total_rows - MAX_RENDERED_ROWS
            ),
            tokens.text_muted,
            tokens.text_xs,
            tokens,
        )));
    }

    let table = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .rounded(px(tokens.radius_md))
        .border_1()
        .border_color(tokens.border_default)
        .bg(tokens.bg_surface)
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
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_md))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.text_primary)
                .child("Sessions & Locks"),
        )
        .child(status_pill(
            engine_label(state.engine),
            tokens.accent,
            tokens,
        ));

    if state.is_supported() && state.snapshot.is_some() {
        left = left
            .child(status_pill(
                format!("{sessions} sessions"),
                tokens.text_secondary,
                tokens,
            ))
            .child(status_pill(
                format!("{blocked} blocked"),
                if blocked > 0 {
                    tokens.warning
                } else {
                    tokens.text_muted
                },
                tokens,
            ));
        if roots > 0 {
            left = left.child(status_pill(
                format!("{roots} root blocker(s)"),
                tokens.danger,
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
            None => div()
                .w(px(220.0))
                .h(px(26.0))
                .px(px(tokens.spacing_sm))
                .flex()
                .items_center()
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_input)
                .border_1()
                .border_color(tokens.border_default)
                .child(label(
                    if state.filter.is_empty() {
                        "Filter sessions…".to_string()
                    } else {
                        state.filter.clone()
                    },
                    if state.filter.is_empty() {
                        tokens.text_disabled
                    } else {
                        tokens.text_primary
                    },
                    tokens.text_sm,
                    tokens,
                )),
        };
        right = right.child(filter);
        if !state.filter.is_empty() {
            right = right.child(
                button_base("monitor-clear-filter", "✕", ButtonVariant::Ghost, tokens)
                    .on_click(click(cb, MonitorAction::ClearFilter)),
            );
        }

        right = right.child(
            button_base(
                "monitor-hide-idle",
                if state.hide_idle {
                    "☑ Hide idle"
                } else {
                    "☐ Hide idle"
                },
                if state.hide_idle {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Ghost
                },
                tokens,
            )
            .on_click(click(cb, MonitorAction::ToggleHideIdle)),
        );

        // Auto-refresh chips.
        let mut chips = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(label("Auto", tokens.text_muted, tokens.text_xs, tokens));
        for (i, choice) in AutoRefresh::CHOICES.iter().copied().enumerate() {
            let variant = if state.auto_refresh == choice {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Ghost
            };
            chips = chips.child(
                button_base(("monitor-auto", i), choice.label(), variant, tokens)
                    .on_click(click(cb, MonitorAction::SetAutoRefresh(choice))),
            );
        }
        right = right.child(chips);

        let mut ago = refreshed_ago(state.last_refresh_ms, now_ms);
        if let Some(ms) = state.last_elapsed_ms {
            ago.push_str(&format!(" · {ms:.0} ms"));
        }
        right = right.child(label(ago, tokens.text_muted, tokens.text_xs, tokens));

        right = right.child(if state.pending.is_some() {
            disabled_button("monitor-refresh-busy", "Refreshing…", tokens)
        } else {
            button_base(
                "monitor-refresh",
                "⟳ Refresh",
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
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .w_full()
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
            banner(tokens.danger, tokens)
                .justify_between()
                .child(label(
                    format!(
                        "Terminate session {target} ({who})? The connection is closed and its open \
                         transaction is rolled back."
                    ),
                    tokens.text_primary,
                    tokens.text_sm,
                    tokens,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(tokens.spacing_xs))
                        .child(
                            button_base(
                                "monitor-confirm-terminate",
                                "Terminate",
                                ButtonVariant::Danger,
                                tokens,
                            )
                            .on_click(click(cb, MonitorAction::ConfirmTerminate)),
                        )
                        .child(
                            button_base(
                                "monitor-dismiss-terminate",
                                "Keep session",
                                ButtonVariant::Secondary,
                                tokens,
                            )
                            .on_click(click(cb, MonitorAction::DismissConfirm)),
                        ),
                )
                .into_any_element(),
        );
    }

    if let Some(err) = &state.error {
        out.push(
            banner(tokens.danger, tokens)
                .justify_between()
                .child(label(
                    err.clone(),
                    tokens.text_primary,
                    tokens.text_sm,
                    tokens,
                ))
                .child(
                    button_base(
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
        let color = if notice.is_error {
            tokens.danger
        } else {
            tokens.success
        };
        out.push(
            banner(color, tokens)
                .justify_between()
                .child(label(
                    notice.text.clone(),
                    tokens.text_primary,
                    tokens.text_sm,
                    tokens,
                ))
                .child(
                    button_base(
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
                banner(tokens.danger, tokens)
                    .child(label(
                        format!(
                            "Deadlock cycle: {} — the server will abort one of them.",
                            path.join(" → ")
                        ),
                        tokens.text_primary,
                        tokens.text_sm,
                        tokens,
                    ))
                    .into_any_element(),
            );
        }
        for warning in &snap.warnings {
            out.push(
                banner(tokens.warning, tokens)
                    .child(label(
                        warning.clone(),
                        tokens.text_secondary,
                        tokens.text_xs,
                        tokens,
                    ))
                    .into_any_element(),
            );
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
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if active {
            tokens.text_primary
        } else {
            tokens.text_muted
        })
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
        .items_center()
        .w_full()
        .h(px(tokens.row_height + 4.0))
        .bg(tokens.bg_surface_elevated)
        .border_b_1()
        .border_color(tokens.border_default)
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
                .child(
                    label("WAIT", tokens.text_muted, tokens.text_xs, tokens)
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            div()
                .w(px(COL_BLOCKED_BY))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .child(
                    label("BLOCKED BY", tokens.text_muted, tokens.text_xs, tokens)
                        .font_weight(FontWeight::SEMIBOLD),
                ),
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
        tokens.bg_selected
    } else if row.is_root_blocker || row.in_cycle {
        with_alpha(tokens.danger, 0.10)
    } else if row.is_blocked {
        with_alpha(tokens.warning, 0.08)
    } else if row.related_to_selection {
        with_alpha(tokens.accent, 0.08)
    } else {
        tokens.bg_surface
    };
    let hover = tokens.bg_hover;

    // Blocking marker column.
    let marker: AnyElement = if row.in_cycle {
        mono("⟲", tokens.danger, tokens).into_any_element()
    } else if row.is_root_blocker {
        mono("⚑", tokens.danger, tokens).into_any_element()
    } else if row.is_blocked {
        mono("⧗", tokens.warning, tokens).into_any_element()
    } else {
        div().into_any_element()
    };

    let mut id_cell = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .w(px(COL_ID))
        .flex_shrink_0()
        .px(px(tokens.spacing_sm))
        .child(mono(s.id.to_string(), tokens.text_primary, tokens));
    if s.is_self {
        id_cell = id_cell.child(label("you", tokens.accent, tokens.text_xs, tokens));
    }

    let mut state_cell = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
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
        state_cell = state_cell.child(label(
            format!("+{}", row.waiter_count),
            tokens.danger,
            tokens.text_xs,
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
        .gap(px(2.0))
        .w(px(COL_BLOCKED_BY))
        .flex_shrink_0()
        .px(px(tokens.spacing_sm))
        .overflow_hidden();
    for (i, blocker) in s.blocked_by.iter().take(3).enumerate() {
        let warn = tokens.warning;
        blocked_by = blocked_by.child(
            div()
                .id((
                    "monitor-blocker-link",
                    (id_num as usize).wrapping_mul(8).wrapping_add(i),
                ))
                .px(px(4.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(warn, 0.14))
                .cursor_pointer()
                .hover(move |st| st.bg(with_alpha(warn, 0.30)))
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(warn)
                .child(format!("→{blocker}"))
                .on_click(click(cb, MonitorAction::Select(*blocker))),
        );
    }
    if s.blocked_by.len() > 3 {
        blocked_by = blocked_by.child(label(
            format!("+{}", s.blocked_by.len() - 3),
            tokens.text_muted,
            tokens.text_xs,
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
        .h(px(tokens.row_height + 2.0))
        .flex_shrink_0()
        .bg(base_bg)
        .border_b_1()
        .border_color(tokens.border_subtle)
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
                .child(label(
                    s.user.clone().unwrap_or_default(),
                    tokens.text_secondary,
                    tokens.text_sm,
                    tokens,
                )),
        )
        .child(
            div()
                .w(px(COL_DB))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(label(
                    s.database.clone().unwrap_or_default(),
                    tokens.text_secondary,
                    tokens.text_sm,
                    tokens,
                )),
        )
        .child(state_cell)
        .child(
            div()
                .w(px(COL_DURATION))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .child(mono(duration, tokens.text_secondary, tokens)),
        )
        .child(
            div()
                .w(px(COL_WAIT))
                .flex_shrink_0()
                .px(px(tokens.spacing_sm))
                .truncate()
                .child(label(
                    s.wait.clone().unwrap_or_default(),
                    if row.is_blocked {
                        tokens.warning
                    } else {
                        tokens.text_muted
                    },
                    tokens.text_xs,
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
                .child(mono(query, tokens.text_primary, tokens)),
        )
        .into_any_element()
}

fn detail_line(key: &'static str, value: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .child(div().w(px(110.0)).flex_shrink_0().child(label(
            key,
            tokens.text_muted,
            tokens.text_xs,
            tokens,
        )))
        .child(div().flex_1().min_w_0().child(label(
            value,
            tokens.text_secondary,
            tokens.text_sm,
            tokens,
        )))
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
        .gap(px(2.0))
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
    let mut actions = div().flex().flex_row().gap(px(tokens.spacing_xs));
    if analysis.is_some_and(|a| a.is_blocked(s.id)) {
        actions = actions.child(
            button_base(
                "monitor-jump-blocker",
                "Go to blocker",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, MonitorAction::JumpToBlocker(s.id))),
        );
    }
    if s.is_self {
        actions = actions.child(label(
            "This is the monitor's own connection",
            tokens.text_muted,
            tokens.text_xs,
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
                button_base(
                    "monitor-cancel",
                    "Cancel query",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(click(cb, MonitorAction::Cancel(s.id))),
            )
            .child(
                button_base(
                    "monitor-terminate",
                    "Terminate…",
                    ButtonVariant::Danger,
                    tokens,
                )
                .on_click(click(cb, MonitorAction::Terminate(s.id))),
            );
    }

    div()
        .id("monitor-detail")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .max_h(px(280.0))
        .overflow_y_scroll()
        .p(px(tokens.spacing_md))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_surface_elevated)
        .border_1()
        .border_color(tokens.border_strong)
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
                            mono(format!("Session {}", s.id), tokens.text_primary, tokens)
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(status_pill(
                            s.state.label().to_string(),
                            state_color(&s.state, tokens),
                            tokens,
                        ))
                        .child(label(
                            format!(
                                "{}@{}",
                                s.user.as_deref().unwrap_or("?"),
                                s.database.as_deref().unwrap_or("?")
                            ),
                            tokens.text_secondary,
                            tokens.text_sm,
                            tokens,
                        )),
                )
                .child(actions),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(tokens.spacing_md))
                .child(info)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .p(px(tokens.spacing_sm))
                        .rounded(px(tokens.radius_sm))
                        .bg(tokens.bg_input)
                        .border_1()
                        .border_color(tokens.border_subtle)
                        .child(mono(query_text, tokens.text_primary, tokens)),
                ),
        )
        .into_any_element()
}
