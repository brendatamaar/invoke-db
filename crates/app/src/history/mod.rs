//! Phase 3 Query History (searchable per connection, parameter-value toggle default OFF)
//! and `Q1` Close-Tab Guard (prompt commit/rollback when an explicit transaction is open).

pub mod close_guard;
pub mod store;

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, empty_state, panel_header, status_pill};

pub use close_guard::{
    CloseTabOutcome, CloseTabPromptState, cancel_close_prompt, confirm_close_with_commit,
    confirm_close_with_rollback, has_active_query_in_tx, render_close_tab_prompt_modal,
    request_close_tab,
};
pub use store::{
    MAX_HISTORY_ENTRIES, QueryHistory, QueryHistoryEntry, QueryHistoryStore, QueryHistoryStoreError,
};

const MAX_SQL_PREVIEW_CHARS: usize = 140;
const MAX_ERROR_PREVIEW_CHARS: usize = 120;

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

/// Collapse newlines/runs of whitespace into a clean single-line preview truncated at `max_chars`.
fn compact_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_ws = false;

    for ch in text.trim().chars() {
        let is_ws = ch.is_whitespace();
        if is_ws {
            if prev_ws {
                continue;
            }
            prev_ws = true;
            if count >= max_chars {
                out.push('…');
                break;
            }
            out.push(' ');
            count += 1;
        } else {
            prev_ws = false;
            if count >= max_chars {
                out.push('…');
                break;
            }
            out.push(ch);
            count += 1;
        }
    }

    out
}

fn format_elapsed(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// Mouse-first GPUI searchable Query History drawer scoped to the active connection profile.
#[allow(clippy::too_many_arguments)]
pub fn render_history_panel(
    history: &QueryHistory,
    profile_id: Option<&str>,
    search_query: &str,
    search_focused: bool,
    tokens: &ThemeTokens,
    on_focus_search: impl Fn(&mut Window, &mut App) + 'static,
    on_toggle_save_params: impl Fn(&mut Window, &mut App) + 'static,
    on_select_sql: impl Fn(String, &mut Window, &mut App) + 'static,
    on_clear: impl Fn(&mut Window, &mut App) + 'static,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let matches: Vec<&QueryHistoryEntry> = profile_id
        .map(|pid| history.search(pid, search_query))
        .unwrap_or_default();
    let total_for_profile = profile_id
        .map(|pid| history.count_for_profile(pid))
        .unwrap_or(0);
    let save_params_enabled = profile_id.is_some_and(|pid| history.should_save_params(pid));

    let subtitle = profile_id.map(|_| {
        if search_query.trim().is_empty() {
            SharedString::from(format!("{total_for_profile} queries"))
        } else {
            SharedString::from(format!("{} / {total_for_profile}", matches.len()))
        }
    });

    let mut header_actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs));

    if profile_id.is_some() && total_for_profile > 0 {
        header_actions = header_actions.child(
            button_base(
                "btn-history-clear",
                "Clear",
                ButtonVariant::Danger,
                tokens,
            )
            .on_click(move |_ev, window, cx| on_clear(window, cx)),
        );
    }

    header_actions = header_actions.child(
        button_base("btn-history-close", "Close", ButtonVariant::Ghost, tokens)
            .on_click(move |_ev, window, cx| on_close(window, cx)),
    );

    let header = panel_header("Query History", subtitle, tokens).child(header_actions);

    let search_border = if search_focused {
        tokens.border_focus
    } else {
        tokens.border_default
    };
    let search_text = if search_query.is_empty() {
        SharedString::from("Search SQL or errors…")
    } else {
        SharedString::from(search_query.to_string())
    };
    let search_text_color = if search_query.is_empty() {
        tokens.text_muted
    } else {
        tokens.text_primary
    };

    let search_box = div()
        .id("history-search-input")
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .h(px(28.0))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(search_border)
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(search_text_color)
        .cursor_text()
        .child(search_text)
        .on_click(move |_ev, window, cx| on_focus_search(window, cx));

    let params_toggle_label = if save_params_enabled {
        "Save Params: ON"
    } else {
        "Save Params: OFF"
    };
    let params_toggle_color = if save_params_enabled {
        tokens.warning
    } else {
        tokens.text_muted
    };

    let params_toggle: AnyElement = if profile_id.is_some() {
        let hover_bg = tokens.bg_hover;
        div()
            .id("btn-history-toggle-save-params")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(tokens.spacing_xs))
            .h(px(28.0))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .bg(if save_params_enabled {
                with_alpha(tokens.warning, 0.14)
            } else {
                tokens.bg_surface_elevated
            })
            .border_1()
            .border_color(if save_params_enabled {
                with_alpha(tokens.warning, 0.40)
            } else {
                tokens.border_default
            })
            .font_family(tokens.font_sans.clone())
            .text_size(px(tokens.text_xs))
            .font_weight(FontWeight::MEDIUM)
            .text_color(params_toggle_color)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(params_toggle_label)
            .on_click(move |_ev, window, cx| on_toggle_save_params(window, cx))
            .into_any_element()
    } else {
        div()
            .id("btn-history-toggle-save-params-disabled")
            .flex()
            .flex_row()
            .items_center()
            .h(px(28.0))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .bg(tokens.bg_surface)
            .border_1()
            .border_color(tokens.border_subtle)
            .font_family(tokens.font_sans.clone())
            .text_size(px(tokens.text_xs))
            .text_color(tokens.text_disabled)
            .child("Save Params: OFF")
            .into_any_element()
    };

    let controls_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .bg(tokens.bg_sidebar)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(search_box)
        .child(params_toggle);

    let body: AnyElement = if profile_id.is_none() {
        empty_state(
            "No Connection Selected",
            "Select or connect a database profile to browse its query history.",
            tokens,
        )
        .into_any_element()
    } else if matches.is_empty() {
        if search_query.trim().is_empty() {
            empty_state(
                "No Query History Yet",
                "Executed SQL statements for this connection will appear here.",
                tokens,
            )
            .into_any_element()
        } else {
            empty_state(
                "No Matching Queries",
                format!("No recorded queries match \"{}\".", search_query.trim()),
                tokens,
            )
            .into_any_element()
        }
    } else {
        let on_select = Rc::new(on_select_sql);
        let mut list = div()
            .id("history-entries-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(tokens.spacing_xs))
            .p(px(tokens.spacing_sm))
            .overflow_y_scroll();

        for entry in matches {
            let sql_full = entry.sql.clone();
            let sql_preview = compact_preview(&entry.sql, MAX_SQL_PREVIEW_CHARS);
            let on_select = Rc::clone(&on_select);
            let hover_bg = tokens.bg_hover;
            let border_strong = tokens.border_strong;

            let mut meta_row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(if entry.error.is_some() {
                    status_pill("Error", tokens.danger, tokens)
                } else {
                    status_pill("OK", tokens.success, tokens)
                });

            if let Some(rows) = entry.row_count {
                meta_row = meta_row.child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(format!("{rows} rows")),
                );
            } else if let Some(affected) = entry.affected_rows {
                meta_row = meta_row.child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(format!("{affected} affected")),
                );
            }

            if let Some(ms) = entry.elapsed_ms {
                meta_row = meta_row.child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(format_elapsed(ms)),
                );
            }

            if let Some(params) = &entry.parameter_values {
                meta_row = meta_row.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(tokens.radius_sm))
                        .bg(with_alpha(tokens.info, 0.14))
                        .border_1()
                        .border_color(with_alpha(tokens.info, 0.30))
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(10.0))
                        .text_color(tokens.info)
                        .child(format!("{} params", params.len())),
                );
            }

            let mut row = div()
                .id(("history-entry-row", entry.id))
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs))
                .w_full()
                .p(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_surface)
                .border_1()
                .border_color(tokens.border_subtle)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).border_color(border_strong))
                .child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_primary)
                        .child(SharedString::from(sql_preview)),
                )
                .child(meta_row);

            if let Some(err) = &entry.error {
                let err_preview = compact_preview(err, MAX_ERROR_PREVIEW_CHARS);
                row = row.child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.danger)
                        .child(SharedString::from(err_preview)),
                );
            }

            row = row.on_click(move |_ev, window, cx| on_select(sql_full.clone(), window, cx));
            list = list.child(row);
        }

        list.into_any_element()
    };

    div()
        .id("query-history-drawer")
        .flex()
        .flex_col()
        .w(px(420.0))
        .h_full()
        .bg(tokens.bg_sidebar)
        .border_l_1()
        .border_color(tokens.border_default)
        .child(header)
        .child(controls_bar)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ui_kit::theme;

    use super::*;

    #[test]
    fn history_panel_renders_headlessly_across_empty_search_and_populated_states() {
        let t = theme();
        let mut history = QueryHistory::new();

        // No profile selected.
        let _no_profile = render_history_panel(
            &history,
            None,
            "",
            false,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _, _| {},
            |_, _| {},
            |_, _| {},
        );

        // Connected profile with empty history.
        let _empty = render_history_panel(
            &history,
            Some("pg-1"),
            "",
            false,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _, _| {},
            |_, _| {},
            |_, _| {},
        );

        // Populated history with both success (saved params) and error entries.
        history.set_save_params("pg-1", true);
        history.record(
            "pg-1",
            "SELECT id, name\nFROM   customers\nWHERE  id = :id",
            Some(BTreeMap::from([("id".into(), Some("99".into()))])),
            Some(18.4),
            Some(1),
            None,
            None,
        );
        history.record(
            "pg-1",
            "UPDATE orders SET status = 'closed' WHERE id = 7",
            None,
            Some(1240.0),
            None,
            Some(1),
            Some("permission denied for relation orders".into()),
        );

        let _populated = render_history_panel(
            &history,
            Some("pg-1"),
            "",
            true,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _, _| {},
            |_, _| {},
            |_, _| {},
        );

        let _no_match = render_history_panel(
            &history,
            Some("pg-1"),
            "nonexistent_table",
            true,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _, _| {},
            |_, _| {},
            |_, _| {},
        );
    }

    #[test]
    fn compact_preview_collapses_whitespace_and_truncates_long_sql() {
        assert_eq!(
            compact_preview("  SELECT *\n   FROM   users\tWHERE id = 1  ", 80),
            "SELECT * FROM users WHERE id = 1"
        );
        let long = "a".repeat(200);
        let preview = compact_preview(&long, 20);
        assert_eq!(preview.chars().count(), 21);
        assert!(preview.ends_with('…'));
    }
}
