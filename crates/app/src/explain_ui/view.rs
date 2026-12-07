//! GPUI rendering of the EXPLAIN viewer (mouse-first, Linear-dark tokens).

use std::rc::Rc;

use db_core::explain::{ExplainMode, WeightBasis, engine_label};
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px, transparent_black,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

use super::state::{
    ExplainViewAction, ExplainViewState, Heat, PlanRowView, fmt_cost, fmt_ms, node_detail_fields,
};

/// Text shown whenever Analyze is selected.
pub const ANALYZE_WARNING: &str = "Analyze really executes the statement, inside a transaction \
that is always rolled back. Data changes are undone, but the statement takes locks and time like \
a normal run, and side effects outside the transaction (sequences, non-transactional tables, \
external calls) are not undone.";

const INDENT_PX: f32 = 14.0;
const COL_COST: f32 = 92.0;
const COL_ROWS: f32 = 64.0;
const COL_ACTUAL: f32 = 128.0;
const COL_LOOPS: f32 = 48.0;
const COL_SELF: f32 = 76.0;
const COL_BAR: f32 = 84.0;
const DETAIL_WIDTH: f32 = 320.0;
const RAW_MAX_LINES: usize = 5_000;

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

type ActionCb = Rc<dyn Fn(ExplainViewAction, &mut Window, &mut App)>;

fn click(
    cb: &ActionCb,
    action: ExplainViewAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

/// Which numeric columns the tree shows for the current plan.
#[derive(Debug, Clone, Copy)]
struct Columns {
    cost: bool,
    actual: bool,
    bar: bool,
}

/// Full EXPLAIN panel: toolbar, Analyze warning, plan tree with proportional
/// bars + detail panel (or raw output), errors and plan notes.
pub fn render_explain_view(
    state: &ExplainViewState,
    tokens: &ThemeTokens,
    on_action: impl Fn(ExplainViewAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: ActionCb = Rc::new(on_action);

    let mut root = div()
        .id("explain-view")
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .bg(tokens.bg_app)
        .font_family(tokens.font_sans.clone())
        .child(render_toolbar(state, tokens, &cb));

    if state.mode == ExplainMode::Analyze || state.plan_mode == Some(ExplainMode::Analyze) {
        root = root.child(banner(
            "ANALYZE",
            ANALYZE_WARNING.to_string(),
            tokens.warning,
            tokens,
        ));
    }
    for w in &state.warnings {
        root = root.child(banner("CAUTION", w.clone(), tokens.warning, tokens));
    }
    if let Some(err) = &state.error {
        root = root.child(banner("ERROR", err.clone(), tokens.danger, tokens));
    }
    if let Some(plan) = &state.plan {
        for note in &plan.notes {
            root = root.child(banner("NOTE", note.clone(), tokens.info, tokens));
        }
    }

    let body: AnyElement = if state.is_loading() {
        centered(
            if state.mode == ExplainMode::Analyze {
                "Running EXPLAIN ANALYZE (rolled back afterwards)…"
            } else {
                "Running EXPLAIN…"
            },
            tokens,
        )
    } else if state.show_raw {
        render_raw(state.raw.as_deref().unwrap_or(""), tokens)
    } else if let Some(plan) = &state.plan {
        if plan.is_empty() {
            centered("The server returned an empty plan.", tokens)
        } else {
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(render_tree(state, tokens, &cb))
                .child(render_detail(state, tokens))
                .into_any_element()
        }
    } else {
        centered(
            "Pick Estimate or Analyze and press Run to explain the statement at the cursor.",
            tokens,
        )
    };

    root.child(div().flex().flex_col().flex_1().min_h_0().child(body))
        .into_any_element()
}

fn render_toolbar(state: &ExplainViewState, tokens: &ThemeTokens, cb: &ActionCb) -> Div {
    let loading = state.is_loading();
    let mut seg = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle);
    for (i, mode) in [ExplainMode::Estimate, ExplainMode::Analyze]
        .into_iter()
        .enumerate()
    {
        let selected = state.mode == mode;
        let enabled = !loading && (mode == ExplainMode::Estimate || state.analyze_available());
        let variant = if selected {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Ghost
        };
        let mut btn = button_base(("explain-mode", i), mode.label(), variant, tokens).h(px(22.0));
        if enabled {
            btn = btn.on_click(click(cb, ExplainViewAction::SetMode(mode)));
        } else {
            btn = btn.text_color(tokens.text_disabled).cursor_default();
        }
        seg = seg.child(btn);
    }

    let mut run = button_base(
        "explain-run",
        if loading { "Running…" } else { "Run" },
        if state.mode == ExplainMode::Analyze {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        },
        tokens,
    );
    if !loading {
        run = run.on_click(click(cb, ExplainViewAction::Run));
    }

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .gap(px(tokens.spacing_sm))
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .flex_none()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.accent, 0.16))
                .border_1()
                .border_color(with_alpha(tokens.accent, 0.40))
                .font_family(tokens.font_mono.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.accent)
                .child("EXPLAIN"),
        )
        .child(status_pill(engine_label(state.engine), tokens.badge_db, tokens).flex_none())
        .child(seg.flex_none())
        .child(run.flex_none());

    // Summary pills.
    if let Some(plan) = &state.plan {
        if let Some(ms) = plan.planning_ms {
            left = left.child(summary("planning", fmt_ms(ms), tokens));
        }
        if let Some(ms) = plan.execution_ms.or(state.metrics.total_ms) {
            left = left.child(summary("execution", fmt_ms(ms), tokens));
        }
        if let Some(c) = state.metrics.total_cost {
            left = left.child(summary("cost", fmt_cost(c), tokens));
        }
        left = left.child(summary("nodes", plan.nodes.len().to_string(), tokens));
    }
    if let Some(ms) = state.elapsed_ms {
        left = left.child(summary("round-trip", fmt_ms(ms), tokens));
    }

    let mut right = div()
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs));
    if state.plan.is_some() && !state.show_raw {
        right = right
            .child(
                button_base("explain-expand", "Expand all", ButtonVariant::Ghost, tokens)
                    .on_click(click(cb, ExplainViewAction::ExpandAll)),
            )
            .child(
                button_base("explain-collapse", "Collapse", ButtonVariant::Ghost, tokens)
                    .on_click(click(cb, ExplainViewAction::CollapseAll)),
            );
    }
    if state.raw.is_some() {
        right = right.child(
            button_base(
                "explain-raw",
                if state.show_raw { "Plan" } else { "Raw" },
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, ExplainViewAction::ToggleRaw)),
        );
    }
    right = right.child(
        button_base("explain-close", "✕", ButtonVariant::Ghost, tokens)
            .on_click(click(cb, ExplainViewAction::Close)),
    );

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(tokens.header_height + 4.0))
        .px(px(tokens.spacing_md))
        .gap(px(tokens.spacing_sm))
        .bg(tokens.bg_surface)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(left)
        .child(right)
}

fn summary(label: &str, value: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .text_size(px(tokens.text_xs))
        .child(
            div()
                .text_color(tokens.text_muted)
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_color(tokens.text_secondary)
                .child(value),
        )
}

fn banner(tag: &'static str, text: String, tone: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(tokens.spacing_sm))
        .mx(px(tokens.spacing_md))
        .mt(px(tokens.spacing_sm))
        .px(px(tokens.spacing_sm + 2.0))
        .py(px(6.0))
        .rounded(px(tokens.radius_sm))
        .bg(with_alpha(tone, 0.10))
        .border_1()
        .border_color(with_alpha(tone, 0.35))
        .child(
            div()
                .flex_none()
                .font_family(tokens.font_mono.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::BOLD)
                .text_color(tone)
                .child(tag),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_primary)
                .child(text),
        )
}

fn centered(text: &'static str, tokens: &ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size_full()
        .p(px(tokens.spacing_lg))
        .text_size(px(tokens.text_sm))
        .text_color(tokens.text_muted)
        .child(text)
        .into_any_element()
}

fn render_raw(raw: &str, tokens: &ThemeTokens) -> AnyElement {
    let mut col = div()
        .id("explain-raw-scroll")
        .flex()
        .flex_col()
        .size_full()
        .overflow_y_scroll()
        .p(px(tokens.spacing_md))
        .bg(tokens.bg_input)
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_secondary);
    let total = raw.lines().count();
    for line in raw.lines().take(RAW_MAX_LINES) {
        // Keep indentation visible (leading spaces collapse otherwise).
        let indent = line.len() - line.trim_start().len();
        col = col.child(
            div()
                .flex()
                .flex_row()
                .child(div().flex_none().w(px(indent as f32 * 6.5)))
                .child(line.trim_start().to_string()),
        );
    }
    if total > RAW_MAX_LINES {
        col = col.child(
            div()
                .text_color(tokens.text_muted)
                .child(format!("… {} more lines", total - RAW_MAX_LINES)),
        );
    }
    col.into_any_element()
}

fn header_cell(label: &'static str, width: f32, tokens: &ThemeTokens) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .flex()
        .justify_end()
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(label)
}

fn num_cell(text: Option<String>, width: f32, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .flex()
        .justify_end()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(color)
        .child(text.unwrap_or_else(|| "—".into()))
}

fn heat_color(heat: Heat, tokens: &ThemeTokens) -> Hsla {
    match heat {
        Heat::Hot => tokens.danger,
        Heat::Warm => tokens.warning,
        Heat::Cool => tokens.accent,
    }
}

fn render_tree(state: &ExplainViewState, tokens: &ThemeTokens, cb: &ActionCb) -> AnyElement {
    let analyzed = state.plan.as_ref().is_some_and(|p| p.analyzed());
    let cols = Columns {
        cost: state.metrics.basis != WeightBasis::None,
        actual: analyzed,
        bar: state.metrics.basis != WeightBasis::None,
    };

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .h(px(26.0))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_sidebar)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(tokens.text_xs))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.text_muted)
                .child("OPERATION"),
        );
    if cols.cost {
        header = header
            .child(header_cell("COST", COL_COST, tokens))
            .child(header_cell("EST ROWS", COL_ROWS, tokens));
    }
    if cols.actual {
        header = header
            .child(header_cell("ACTUAL ROWS", COL_ACTUAL, tokens))
            .child(header_cell("LOOPS", COL_LOOPS, tokens));
    }
    if cols.bar {
        header = header
            .child(header_cell(
                if state.metrics.basis == WeightBasis::Time {
                    "SELF TIME"
                } else {
                    "SELF COST"
                },
                COL_SELF,
                tokens,
            ))
            .child(header_cell("SHARE", COL_BAR, tokens));
    }

    let mut list = div()
        .id("explain-tree-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll();
    for row in state.rows() {
        let selected = state.selected == Some(row.id);
        list = list.child(render_row(&row, selected, cols, tokens, cb));
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .child(header)
        .child(list)
        .into_any_element()
}

fn render_row(
    row: &PlanRowView,
    selected: bool,
    cols: Columns,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let hover_bg = tokens.bg_hover;
    let chevron: AnyElement = if row.has_children {
        let hover_fg = tokens.text_primary;
        div()
            .id(("explain-chevron", row.id))
            .flex_none()
            .w(px(14.0))
            .flex()
            .justify_center()
            .text_size(px(10.0))
            .text_color(tokens.text_muted)
            .cursor_pointer()
            .hover(move |s| s.text_color(hover_fg))
            .child(if row.collapsed { "▸" } else { "▾" })
            .on_click(click(cb, ExplainViewAction::ToggleNode(row.id)))
            .into_any_element()
    } else {
        div().flex_none().w(px(14.0)).into_any_element()
    };

    let op_color = if row.never_executed {
        tokens.text_disabled
    } else {
        tokens.text_primary
    };
    let mut label = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .child(div().flex_none().w(px(row.depth as f32 * INDENT_PX)))
        .child(chevron)
        .child(
            div()
                .flex_none()
                .text_size(px(tokens.text_sm))
                .font_weight(if row.is_hottest {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(op_color)
                .child(row.operation.clone()),
        );
    if let Some(t) = &row.target {
        label = label.child(
            div()
                .min_w_0()
                .truncate()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(t.clone()),
        );
    }
    if row.is_hottest {
        label = label.child(status_pill("hottest", tokens.danger, tokens).flex_none());
    }

    let mut line = div()
        .id(("explain-row", row.id))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .h(px(tokens.row_height + 2.0))
        .px(px(tokens.spacing_md))
        .border_b_1()
        .border_color(tokens.border_subtle)
        .cursor_pointer()
        .bg(if selected {
            tokens.bg_selected
        } else {
            transparent_black()
        })
        .on_click(click(cb, ExplainViewAction::SelectNode(row.id)))
        .child(label);
    if !selected {
        line = line.hover(move |s| s.bg(hover_bg));
    }

    if cols.cost {
        line = line
            .child(num_cell(
                row.cost.clone(),
                COL_COST,
                tokens.text_secondary,
                tokens,
            ))
            .child(num_cell(
                row.est_rows.clone(),
                COL_ROWS,
                tokens.text_secondary,
                tokens,
            ));
    }
    if cols.actual {
        let mut actual = div()
            .flex_none()
            .w(px(COL_ACTUAL))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(4.0));
        if let Some(mis) = &row.misestimate {
            actual = actual.child(
                div()
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .bg(with_alpha(tokens.warning, 0.16))
                    .border_1()
                    .border_color(with_alpha(tokens.warning, 0.40))
                    .font_family(tokens.font_mono.clone())
                    .text_size(px(10.0))
                    .text_color(tokens.warning)
                    .child(mis.clone()),
            );
        }
        actual = actual.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(if row.never_executed {
                    tokens.text_disabled
                } else {
                    tokens.text_primary
                })
                .child(row.actual_rows.clone().unwrap_or_else(|| "—".into())),
        );
        line = line.child(actual).child(num_cell(
            row.loops.clone(),
            COL_LOOPS,
            tokens.text_secondary,
            tokens,
        ));
    }
    if cols.bar {
        let color = heat_color(row.heat, tokens);
        let self_color = if row.heat == Heat::Cool {
            tokens.text_secondary
        } else {
            color
        };
        let fill = (COL_BAR - 2.0) * row.weight.clamp(0.0, 1.0) as f32;
        line = line
            .child(num_cell(
                row.self_weight.clone(),
                COL_SELF,
                self_color,
                tokens,
            ))
            .child(
                div()
                    .flex_none()
                    .w(px(COL_BAR))
                    .h(px(8.0))
                    .p(px(1.0))
                    .rounded(px(2.0))
                    .bg(tokens.bg_input)
                    .border_1()
                    .border_color(tokens.border_subtle)
                    .child(
                        div()
                            .h_full()
                            .w(px(fill.max(if row.weight > 0.0 { 1.0 } else { 0.0 })))
                            .rounded(px(1.0))
                            .bg(color),
                    ),
            );
    }
    line.into_any_element()
}

fn render_detail(state: &ExplainViewState, tokens: &ThemeTokens) -> AnyElement {
    let mut panel = div()
        .id("explain-detail-scroll")
        .flex()
        .flex_col()
        .flex_none()
        .w(px(DETAIL_WIDTH))
        .h_full()
        .overflow_y_scroll()
        .gap(px(tokens.spacing_sm))
        .p(px(tokens.spacing_md))
        .bg(tokens.bg_sidebar)
        .border_l_1()
        .border_color(tokens.border_subtle);

    let (Some(plan), Some(id)) = (state.plan.as_ref(), state.selected) else {
        return panel
            .child(
                div()
                    .text_size(px(tokens.text_xs))
                    .text_color(tokens.text_muted)
                    .child("Select a node to see its details."),
            )
            .into_any_element();
    };
    let Some(node) = plan.node(id) else {
        return panel.into_any_element();
    };

    panel = panel.child(
        div()
            .text_size(px(tokens.text_md))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(tokens.text_primary)
            .child(node.label()),
    );
    let mut grid = div().flex().flex_col().gap(px(3.0));
    for (k, v) in node_detail_fields(plan, &state.metrics, id) {
        grid = grid.child(kv_row(k, v, tokens));
    }
    panel = panel.child(grid);

    if let Some(detail) = &node.detail {
        let mut block = div()
            .flex()
            .flex_col()
            .p(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .bg(tokens.bg_input)
            .border_1()
            .border_color(tokens.border_subtle)
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_xs))
            .text_color(tokens.text_secondary);
        for line in detail.lines() {
            block = block.child(line.to_string());
        }
        panel = panel.child(section_label("DETAIL", tokens)).child(block);
    }
    if !node.extra.is_empty() {
        let mut extra = div().flex().flex_col().gap(px(3.0));
        for (k, v) in &node.extra {
            extra = extra.child(kv_row(k.clone(), v.clone(), tokens));
        }
        panel = panel
            .child(section_label("PROPERTIES", tokens))
            .child(extra);
    }
    panel.into_any_element()
}

fn section_label(text: &'static str, tokens: &ThemeTokens) -> Div {
    div()
        .mt(px(tokens.spacing_xs))
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(text)
}

fn kv_row(k: String, v: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .text_size(px(tokens.text_xs))
        .child(
            div()
                .flex_none()
                .w(px(116.0))
                .text_color(tokens.text_muted)
                .child(k),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(tokens.font_mono.clone())
                .text_color(tokens.text_primary)
                .child(v),
        )
}
