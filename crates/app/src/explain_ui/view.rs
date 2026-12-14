//! GPUI rendering of the EXPLAIN viewer.

use std::rc::Rc;

use db_core::explain::{ExplainMode, WeightBasis, engine_label};
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    BannerKind, ButtonVariant, ICON_SIZE_SM, Icon, IconName, PillTone, TextStyleExt, ThemeTokens,
    banner, button_compact, icon_button, pill, segmented_well, tooltip,
};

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
        .bg(tokens.bg_panel)
        .text_style(&::tokens::TEXT_BODY, tokens)
        .child(render_toolbar(state, tokens, &cb));

    let mut banners = Vec::new();
    if state.mode == ExplainMode::Analyze || state.plan_mode == Some(ExplainMode::Analyze) {
        banners.push(banner(BannerKind::Warning, ANALYZE_WARNING, tokens));
    }
    for w in &state.warnings {
        banners.push(banner(BannerKind::Warning, w.clone(), tokens));
    }
    if let Some(err) = &state.error {
        banners.push(banner(BannerKind::Danger, err.clone(), tokens));
    }
    if let Some(plan) = &state.plan {
        for note in &plan.notes {
            banners.push(banner(BannerKind::Info, note.clone(), tokens));
        }
    }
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
    let hover_bg = tokens.bg_hover;
    let hover_ink = tokens.ink;
    let mut seg = segmented_well(tokens);
    for (i, mode) in [ExplainMode::Estimate, ExplainMode::Analyze]
        .into_iter()
        .enumerate()
    {
        let selected = state.mode == mode;
        let enabled = !loading && (mode == ExplainMode::Estimate || state.analyze_available());
        let mut btn = div()
            .id(("explain-mode", i))
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(tokens.control_height_compact))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .text_style(&::tokens::TEXT_SMALL, tokens)
            .child(mode.label());
        btn = if selected {
            btn.bg(tokens.bg_raised)
                .font_weight(FontWeight::MEDIUM)
                .text_color(if enabled {
                    tokens.ink
                } else {
                    tokens.ink_faint
                })
        } else if enabled {
            btn.text_color(tokens.ink_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
        } else {
            btn.text_color(tokens.ink_faint).cursor_default()
        };
        if enabled {
            btn = btn.on_click(click(cb, ExplainViewAction::SetMode(mode)));
        }
        seg = seg.child(btn);
    }

    let mut run = button_compact(
        "explain-run",
        if loading { "Running…" } else { "Run" },
        ButtonVariant::Primary,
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
        .child(pill("EXPLAIN", PillTone::Accent, tokens))
        .child(pill(engine_label(state.engine), PillTone::Neutral, tokens))
        .child(seg.flex_none())
        .child(run.flex_none());

    // Summary metrics.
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
                button_compact("explain-expand", "Expand all", ButtonVariant::Ghost, tokens)
                    .on_click(click(cb, ExplainViewAction::ExpandAll)),
            )
            .child(
                button_compact("explain-collapse", "Collapse", ButtonVariant::Ghost, tokens)
                    .on_click(click(cb, ExplainViewAction::CollapseAll)),
            );
    }
    if state.raw.is_some() {
        right = right.child(
            button_compact(
                "explain-raw",
                if state.show_raw { "Plan" } else { "Raw" },
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, ExplainViewAction::ToggleRaw)),
        );
    }
    right = right.child(
        icon_button("explain-close", IconName::Close, ButtonVariant::Ghost, tokens)
            .tooltip(tooltip("Close plan"))
            .on_click(click(cb, ExplainViewAction::Close)),
    );

    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(tokens.toolbar_height))
        .px(px(tokens.spacing_md))
        .gap(px(tokens.spacing_sm))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(left)
        .child(right)
}

fn summary(label: &str, value: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(SharedString::from(label.to_string())),
        )
        .child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink)
                .child(value),
        )
}

fn centered(text: &'static str, tokens: &ThemeTokens) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size_full()
        .p(px(tokens.spacing_2xl))
        .text_style(&::tokens::TEXT_BODY, tokens)
        .text_color(tokens.ink_muted)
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
        .p(px(tokens.spacing_lg))
        .bg(tokens.bg_app)
        .text_style(&::tokens::TEXT_CODE, tokens)
        .text_color(tokens.ink);
    let total = raw.lines().count();
    for line in raw.lines().take(RAW_MAX_LINES) {
        // Keep indentation visible (leading spaces collapse otherwise).
        let indent = line.len() - line.trim_start().len();
        col = col.child(
            div()
                .flex()
                .flex_row()
                .child(div().flex_none().w(px(indent as f32 * 7.5)))
                .child(line.trim_start().to_string()),
        );
    }
    if total > RAW_MAX_LINES {
        col = col.child(
            div()
                .text_color(tokens.ink_faint)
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
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
        .child(label)
}

fn num_cell(text: Option<String>, width: f32, color: Hsla, tokens: &ThemeTokens) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .flex()
        .justify_end()
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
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
        .flex_none()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .h(px(tokens.row_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_raised)
        .border_b_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_style(&::tokens::TEXT_LABEL, tokens)
                .text_color(tokens.ink_muted)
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
        .bg(tokens.bg_panel)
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
        div()
            .id(("explain-chevron", row.id))
            .flex_none()
            .size(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(tokens.radius_sm))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(
                Icon::new(
                    if row.collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    },
                    tokens.ink_muted,
                )
                .size(ICON_SIZE_SM),
            )
            .on_click(click(cb, ExplainViewAction::ToggleNode(row.id)))
            .into_any_element()
    } else {
        div().flex_none().w(px(16.0)).into_any_element()
    };

    let op_color = if row.never_executed {
        tokens.ink_faint
    } else {
        tokens.ink
    };
    let mut label = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs + 2.0))
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .child(div().flex_none().w(px(row.depth as f32 * INDENT_PX)))
        .child(chevron)
        .child(
            div()
                .flex_none()
                .text_style(&::tokens::TEXT_BODY, tokens)
                .font_weight(if row.is_hottest {
                    FontWeight::SEMIBOLD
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
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(t.clone()),
        );
    }
    if row.is_hottest {
        label = label.child(pill("hottest", PillTone::Danger, tokens));
    }

    let mut line = div()
        .id(("explain-row", row.id))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .h(px(tokens.row_height))
        .px(px(tokens.spacing_md))
        .border_b_1()
        .border_color(tokens.line)
        .cursor_pointer()
        .bg(if selected {
            tokens.bg_raised
        } else {
            tokens.bg_panel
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
                tokens.ink_muted,
                tokens,
            ))
            .child(num_cell(
                row.est_rows.clone(),
                COL_ROWS,
                tokens.ink_muted,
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
            .gap(px(tokens.spacing_xs));
        if let Some(mis) = &row.misestimate {
            actual = actual.child(pill(mis.clone(), PillTone::Warning, tokens));
        }
        actual = actual.child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(if row.never_executed {
                    tokens.ink_faint
                } else {
                    tokens.ink
                })
                .child(row.actual_rows.clone().unwrap_or_else(|| "—".into())),
        );
        line = line.child(actual).child(num_cell(
            row.loops.clone(),
            COL_LOOPS,
            tokens.ink_muted,
            tokens,
        ));
    }
    if cols.bar {
        let color = heat_color(row.heat, tokens);
        let self_color = if row.heat == Heat::Cool {
            tokens.ink_muted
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
                    .rounded(px(tokens.radius_sm))
                    .bg(tokens.bg_app)
                    .border_1()
                    .border_color(tokens.line)
                    .child(
                        div()
                            .h_full()
                            .w(px(fill.max(if row.weight > 0.0 { 1.0 } else { 0.0 })))
                            .rounded(px(2.0))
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
        .p(px(tokens.spacing_lg))
        .bg(tokens.bg_panel)
        .border_l_1()
        .border_color(tokens.line);

    let (Some(plan), Some(id)) = (state.plan.as_ref(), state.selected) else {
        return panel
            .child(
                div()
                    .text_style(&::tokens::TEXT_SMALL, tokens)
                    .text_color(tokens.ink_muted)
                    .child("Select a node to see its details."),
            )
            .into_any_element();
    };
    let Some(node) = plan.node(id) else {
        return panel.into_any_element();
    };

    panel = panel.child(
        div()
            .text_style(&::tokens::TEXT_TITLE, tokens)
            .text_color(tokens.ink)
            .child(node.label()),
    );
    let mut grid = div().flex().flex_col().gap(px(tokens.spacing_xs));
    for (k, v) in node_detail_fields(plan, &state.metrics, id) {
        grid = grid.child(kv_row(k, v, tokens));
    }
    panel = panel.child(grid);

    if let Some(detail) = &node.detail {
        let mut block = div()
            .flex()
            .flex_col()
            .p(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_md))
            .bg(tokens.bg_app)
            .border_1()
            .border_color(tokens.line)
            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
            .text_color(tokens.ink);
        for line in detail.lines() {
            block = block.child(line.to_string());
        }
        panel = panel.child(section_label("DETAIL", tokens)).child(block);
    }
    if !node.extra.is_empty() {
        let mut extra = div().flex().flex_col().gap(px(tokens.spacing_xs));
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
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
        .child(text)
}

fn kv_row(k: String, v: String, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .child(
            div()
                .flex_none()
                .w(px(116.0))
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(k),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink)
                .child(v),
        )
}
