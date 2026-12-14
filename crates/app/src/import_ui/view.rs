//! GPUI rendering of the Import Data modal.

use std::rc::Rc;

use db_core::import::{
    DateOrder, ErrorPolicy, FormatChoice, ImportFailure, ImportOutcome, ImportPhase, IssueLevel,
    MappingIssue, ResolvedFormat, TextEncoding, delimiter_label,
};
use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    BannerKind, ButtonVariant, Icon, IconName, PillTone, TextStyleExt, ThemeTokens, banner,
    button_base, input_shell, overlay_card, pill,
};

use super::{
    BATCH_PRESETS, DELIMITER_CHOICES, ImportDialogAction as A, ImportDialogState, ImportField,
    MappingRow, PolicyKind, RunState, SourceChoice,
};

type Cb = Rc<dyn Fn(A, &mut Window, &mut App)>;

const PREVIEW_SHOWN_ROWS: usize = 6;
const PREVIEW_SHOWN_COLS: usize = 8;
const CELL_CHARS: usize = 18;
const REPORT_ERRORS_SHOWN: usize = 20;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn label(text: impl Into<SharedString>, tokens: &ThemeTokens) -> Div {
    div()
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
        .child(text.into())
}

fn small(text: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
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

/// Selectable chip; clickable unless `disabled`.
fn chip(
    id: (&'static str, usize),
    text: impl Into<SharedString>,
    selected: bool,
    disabled: bool,
    action: A,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let mut el = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(px(tokens.control_height_compact))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .font_weight(FontWeight::MEDIUM)
        .bg(if selected {
            tokens.accent_soft
        } else {
            tokens.bg_raised
        })
        .border_color(if selected {
            tokens.accent
        } else {
            tokens.line
        })
        .text_color(if disabled {
            tokens.ink_faint
        } else if selected {
            tokens.accent
        } else {
            tokens.ink_muted
        })
        .child(text.into());
    if !disabled {
        let hover = tokens.bg_hover;
        let hover_ink = tokens.ink;
        let cb = Rc::clone(cb);
        el = el
            .cursor_pointer()
            .hover(move |s| {
                if selected {
                    s
                } else {
                    s.bg(hover).text_color(hover_ink)
                }
            })
            .on_click(move |_, w, cx| cb(action, w, cx));
    }
    el
}

#[allow(clippy::too_many_arguments)]
fn checkbox(
    id: (&'static str, usize),
    text: &str,
    checked: bool,
    disabled: bool,
    danger: bool,
    action: A,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let on_bg = if danger { tokens.danger } else { tokens.accent };
    let on_fg = if danger {
        tokens.on_danger
    } else {
        tokens.on_accent
    };
    let mut box_el = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .bg(if checked { on_bg } else { tokens.bg_input })
        .border_color(if checked {
            on_bg
        } else {
            tokens.line_control
        });
    if checked {
        box_el = box_el.child(Icon::new(IconName::Check, on_fg).size(12.0));
    }
    let mut el = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs + 2.0))
        .child(box_el)
        .child(small(
            text.to_string(),
            if disabled {
                tokens.ink_faint
            } else if danger && checked {
                tokens.danger
            } else {
                tokens.ink
            },
            tokens,
        ));
    if !disabled {
        let cb = Rc::clone(cb);
        el = el
            .cursor_pointer()
            .on_click(move |_, w, cx| cb(action, w, cx));
    }
    el
}

#[allow(clippy::too_many_arguments)]
fn input(
    id: (&'static str, usize),
    text: &str,
    placeholder: &str,
    focused: bool,
    disabled: bool,
    action: A,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let shown = if focused && !disabled {
        format!("{text}▏")
    } else {
        text.to_string()
    };
    let content = if text.is_empty() && !focused {
        mono(placeholder.to_string(), tokens.ink_faint, tokens)
            .flex_1()
            .min_w_0()
            .truncate()
    } else {
        mono(
            shown,
            if disabled {
                tokens.ink_faint
            } else {
                tokens.ink
            },
            tokens,
        )
        .flex_1()
        .min_w_0()
        .truncate()
    };
    let mut el = input_shell(focused, tokens)
        .id(id)
        .min_w_0()
        .overflow_hidden()
        .child(content);
    if !disabled {
        let cb = Rc::clone(cb);
        el = el.cursor_text().on_click(move |_, w, cx| cb(action, w, cx));
    }
    el
}

fn section(title: &str, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .child(label(title.to_string(), tokens))
}

fn issue_color(level: IssueLevel, tokens: &ThemeTokens) -> Hsla {
    match level {
        IssueLevel::Error => tokens.danger,
        IssueLevel::Warning => tokens.warning,
    }
}

/// Render the Import Data modal card (host wraps it in [`ui_kit::modal_scrim`]).
/// Clicks are reported through `on_action`; apply them with [`ImportDialogState::apply`].
pub fn render_import_modal(
    dialog: &ImportDialogState,
    tokens: &ThemeTokens,
    on_action: impl Fn(A, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: Cb = Rc::new(on_action);
    let running = dialog.is_running();
    let issues = dialog.issues();

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .border_b_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(Icon::new(IconName::Import, tokens.ink_muted))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_TITLE, tokens)
                        .text_color(tokens.ink)
                        .child(format!("Import into {}", dialog.target.display_name())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(tokens.spacing_xs))
                .child(pill(dialog.profile_label.clone(), PillTone::Accent, tokens))
                .child(pill(
                    crate::export_ui::engine_short_badge(dialog.target.engine),
                    PillTone::Neutral,
                    tokens,
                )),
        );

    let body = div()
        .id("import-modal-body")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_lg))
        .max_h(px(560.0))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .overflow_y_scroll()
        .child(source_section(dialog, running, &cb, tokens))
        .child(preview_section(dialog, tokens))
        .child(mapping_section(dialog, &issues, running, &cb, tokens))
        .child(options_section(dialog, running, &cb, tokens));

    let status = status_area(dialog, tokens);
    let mut card = overlay_card(tokens)
        .id("import-modal-card")
        .w(px(780.0))
        .child(header)
        .child(body);
    if let Some(status) = status {
        card = card.child(
            div()
                .px(px(tokens.spacing_xl))
                .pb(px(tokens.spacing_md))
                .child(status),
        );
    }
    card.child(footer(dialog, &issues, &cb, tokens))
        .into_any_element()
}

fn source_section(dialog: &ImportDialogState, running: bool, cb: &Cb, tokens: &ThemeTokens) -> Div {
    let path_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .child(
            input(
                ("import-path", 0),
                &dialog.path,
                "C:\\data\\orders.csv",
                dialog.focused == Some(ImportField::Path),
                running,
                A::Focus(ImportField::Path),
                cb,
                tokens,
            )
            .flex_1(),
        )
        .child(if running || dialog.preview_loading {
            div()
                .id("import-load-disabled")
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .h(px(tokens.control_height))
                .px(px(tokens.spacing_md))
                .rounded(px(tokens.radius_md))
                .bg(tokens.bg_raised)
                .border_1()
                .border_color(tokens.line)
                .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
                .text_color(tokens.ink_faint)
                .cursor_default()
                .child("Load preview")
                .into_any_element()
        } else {
            let cb = Rc::clone(cb);
            button_base(
                "import-load",
                "Load preview",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(move |_, w, cx| cb(A::LoadPreview, w, cx))
            .into_any_element()
        });

    let mut format_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(tokens.spacing_xs));
    for (i, (f, text)) in [
        (FormatChoice::Auto, "Auto"),
        (FormatChoice::Csv, "CSV"),
        (FormatChoice::Json, "JSON / JSONL"),
    ]
    .into_iter()
    .enumerate()
    {
        format_row = format_row.child(chip(
            ("import-fmt", i),
            text,
            dialog.source.format == f,
            running,
            A::SetFormat(f),
            cb,
            tokens,
        ));
    }

    let is_csv = !matches!(
        dialog.preview.as_ref().map(|p| p.format),
        Some(ResolvedFormat::JsonArray | ResolvedFormat::JsonLines)
    ) && dialog.source.format != FormatChoice::Json;

    let mut sec = section("SOURCE FILE", tokens)
        .child(path_row)
        .child(format_row);
    if is_csv {
        let mut delim_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(tokens.spacing_xs))
            .child(small("Delimiter", tokens.ink_muted, tokens));
        for (i, d) in DELIMITER_CHOICES.into_iter().enumerate() {
            let text = match d {
                None => match dialog.preview.as_ref().map(|p| p.format) {
                    Some(ResolvedFormat::Csv { delimiter })
                        if dialog.source.csv.delimiter.is_none() =>
                    {
                        format!("Auto ({})", delimiter_label(delimiter))
                    }
                    _ => "Auto".into(),
                },
                Some(b) => delimiter_label(b),
            };
            delim_row = delim_row.child(chip(
                ("import-delim", i),
                text,
                dialog.source.csv.delimiter == d,
                running,
                A::SetDelimiter(d),
                cb,
                tokens,
            ));
        }
        delim_row = delim_row
            .child(div().w(px(tokens.spacing_sm)))
            .child(checkbox(
                ("import-header", 0),
                "First row is header",
                dialog.source.csv.has_header,
                running,
                false,
                A::ToggleHeader,
                cb,
                tokens,
            ))
            .child(div().w(px(tokens.spacing_sm)))
            .child(checkbox(
                ("import-enc", 0),
                "Windows-1252",
                dialog.source.csv.encoding == TextEncoding::Windows1252,
                running,
                false,
                A::ToggleEncoding,
                cb,
                tokens,
            ));
        sec = sec.child(delim_row);
    }
    if let Some(err) = &dialog.preview_error {
        sec = sec.child(banner(BannerKind::Danger, err.clone(), tokens));
    } else if dialog.preview_loading {
        sec = sec.child(small("Reading preview…", tokens.ink_muted, tokens));
    }
    sec
}

fn preview_section(dialog: &ImportDialogState, tokens: &ThemeTokens) -> Div {
    let Some(p) = &dialog.preview else {
        return div();
    };
    let cols = p.columns.len().min(PREVIEW_SHOWN_COLS);
    let cell = |text: String, color: Hsla, bold: bool| {
        div()
            .w(px(88.0))
            .flex_none()
            .overflow_hidden()
            .truncate()
            .px(px(tokens.spacing_xs))
            .py(px(2.0))
            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
            .font_weight(if bold {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(color)
            .child(text)
    };
    let mut head = div()
        .flex()
        .flex_row()
        .bg(tokens.bg_raised)
        .border_b_1()
        .border_color(tokens.line);
    for c in p.columns.iter().take(cols) {
        head = head.child(cell(clip(c, CELL_CHARS), tokens.ink, true));
    }
    let mut grid = div()
        .flex()
        .flex_col()
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
        .overflow_hidden()
        .child(head);
    for r in p.rows.iter().take(PREVIEW_SHOWN_ROWS) {
        let mut line = div()
            .flex()
            .flex_row()
            .border_b_1()
            .border_color(tokens.line);
        for c in r.cells.iter().take(cols) {
            line = line.child(match c {
                Some(v) => cell(
                    clip(&v.replace(['\n', '\r'], "↵"), CELL_CHARS),
                    tokens.ink,
                    false,
                ),
                None => cell("NULL".into(), tokens.ink_faint, false),
            });
        }
        grid = grid.child(line);
    }
    let mut meta = format!(
        "{} · {} columns · showing {} of {}{} rows",
        p.format.label(),
        p.columns.len(),
        p.rows.len().min(PREVIEW_SHOWN_ROWS),
        p.rows.len(),
        if p.truncated { "+" } else { "" }
    );
    if p.columns.len() > cols {
        meta.push_str(&format!(" · +{} more columns", p.columns.len() - cols));
    }
    let mut sec = section("PREVIEW", tokens)
        .child(grid)
        .child(small(meta, tokens.ink_muted, tokens));
    for prob in p.problems.iter().take(3) {
        let text = match prob.row {
            Some(r) => format!("row {r}: {}", prob.message),
            None => prob.message.clone(),
        };
        sec = sec.child(small(text, tokens.warning, tokens));
    }
    sec
}

fn mapping_row_el(
    dialog: &ImportDialogState,
    idx: usize,
    row: &MappingRow,
    row_issues: &[MappingIssue],
    running: bool,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Div {
    let mut name = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w(px(220.0))
        .flex_none()
        .overflow_hidden()
        .child(mono(clip(&row.target, 24), tokens.ink, tokens));
    if row.is_primary_key {
        name = name.child(pill("PK", PillTone::Warning, tokens));
    }
    if row.required() {
        name = name.child(small("required", tokens.danger, tokens));
    }

    let choice_color = match row.choice {
        SourceChoice::Column(_) => tokens.ink,
        SourceChoice::Constant => tokens.accent,
        _ => tokens.ink_muted,
    };
    let open = dialog.picker_row == Some(idx);
    let mut source_btn = input_shell(open, tokens)
        .id(("import-map-src", idx))
        .justify_between()
        .w(px(200.0))
        .flex_none()
        .child(
            mono(clip(&dialog.choice_label(row), 22), choice_color, tokens)
                .min_w_0()
                .truncate(),
        )
        .child(Icon::new(IconName::ChevronDown, tokens.ink_muted).small());
    if !running {
        let cb = Rc::clone(cb);
        source_btn = source_btn
            .cursor_pointer()
            .on_click(move |_, w, cx| cb(A::TogglePicker(idx), w, cx));
    }

    let mut line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .child(name)
        .child(
            div()
                .w(px(110.0))
                .flex_none()
                .overflow_hidden()
                .truncate()
                .child(small(clip(&row.type_label, 16), tokens.ink_muted, tokens)),
        )
        .child(small("←", tokens.ink_faint, tokens))
        .child(source_btn);
    if row.choice == SourceChoice::Constant {
        line = line.child(
            input(
                ("import-const", idx),
                &row.constant,
                "value",
                dialog.focused == Some(ImportField::Constant(idx)),
                running,
                A::Focus(ImportField::Constant(idx)),
                cb,
                tokens,
            )
            .flex_1(),
        );
    }

    let mut wrap = div().flex().flex_col().gap(px(tokens.spacing_xs)).child(line);
    for issue in row_issues {
        wrap = wrap.child(div().pl(px(228.0)).child(small(
            issue.message.clone(),
            issue_color(issue.level, tokens),
            tokens,
        )));
    }
    if open {
        let mut picker = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens.spacing_xs))
            .ml(px(228.0))
            .p(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_md))
            .bg(tokens.bg_app)
            .border_1()
            .border_color(tokens.line);
        let base = idx * 10_000;
        let fixed = [
            (
                SourceChoice::Default,
                if row.has_default {
                    "(default)"
                } else {
                    "(skip)"
                },
            ),
            (SourceChoice::Null, "NULL"),
            (SourceChoice::Constant, "Constant…"),
        ];
        for (k, (choice, text)) in fixed.into_iter().enumerate() {
            picker = picker.child(chip(
                ("import-pick-fixed", base + k),
                text,
                row.choice == choice,
                false,
                A::ChooseSource { row: idx, choice },
                cb,
                tokens,
            ));
        }
        for (k, c) in dialog.source_columns().iter().enumerate() {
            picker = picker.child(chip(
                ("import-pick-col", base + k),
                clip(c, 24),
                row.choice == SourceChoice::Column(k),
                false,
                A::ChooseSource {
                    row: idx,
                    choice: SourceChoice::Column(k),
                },
                cb,
                tokens,
            ));
        }
        wrap = wrap.child(picker);
    }
    wrap
}

fn mapping_section(
    dialog: &ImportDialogState,
    issues: &[MappingIssue],
    running: bool,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Div {
    let title = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(label("COLUMN MAPPING (TARGET ← SOURCE)", tokens))
        .child(chip(
            ("import-automap", 0),
            "Auto-map",
            false,
            running || dialog.preview.is_none(),
            A::AutoMap,
            cb,
            tokens,
        ));
    let mut sec = div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .child(title);
    for (i, row) in dialog.rows.iter().enumerate() {
        let row_issues = dialog.row_issues(issues, i);
        sec = sec.child(mapping_row_el(
            dialog,
            i,
            row,
            &row_issues,
            running,
            cb,
            tokens,
        ));
    }
    for issue in issues.iter().filter(|i| i.column.is_none()) {
        sec = sec.child(small(
            issue.message.clone(),
            issue_color(issue.level, tokens),
            tokens,
        ));
    }
    let skipped = dialog.unmapped_source_columns();
    if !skipped.is_empty() {
        sec = sec.child(small(
            format!("Skipped source columns: {}", clip(&skipped.join(", "), 120)),
            tokens.ink_muted,
            tokens,
        ));
    }
    sec
}

fn options_section(
    dialog: &ImportDialogState,
    running: bool,
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Div {
    let o = &dialog.options;
    let row = || {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(tokens.spacing_xs))
    };

    let nulls = row()
        .child(checkbox(
            ("import-empty-null", 0),
            "Empty string → NULL",
            o.coerce.empty_as_null,
            running,
            false,
            A::ToggleEmptyAsNull,
            cb,
            tokens,
        ))
        .child(div().w(px(tokens.spacing_md)))
        .child(small("NULL marker", tokens.ink_muted, tokens))
        .child(
            input(
                ("import-null-marker", 0),
                &dialog.null_marker,
                "e.g. NULL or \\N",
                dialog.focused == Some(ImportField::NullMarker),
                running,
                A::Focus(ImportField::NullMarker),
                cb,
                tokens,
            )
            .w(px(120.0)),
        );

    let mut dates = row().child(small("Dates", tokens.ink_muted, tokens));
    for (i, (d, text)) in [
        (DateOrder::YearFirst, "YYYY-MM-DD only"),
        (DateOrder::DayFirst, "DD/MM/YYYY"),
        (DateOrder::MonthFirst, "MM/DD/YYYY"),
    ]
    .into_iter()
    .enumerate()
    {
        dates = dates.child(chip(
            ("import-date", i),
            text,
            o.coerce.date_order == d,
            running,
            A::SetDateOrder(d),
            cb,
            tokens,
        ));
    }

    let skip = matches!(o.error_policy, ErrorPolicy::SkipInvalid { .. });
    let mut policy = row()
        .child(small("Invalid rows", tokens.ink_muted, tokens))
        .child(chip(
            ("import-policy", 0),
            "Abort & roll back",
            !skip,
            running,
            A::SetErrorPolicy(PolicyKind::Abort),
            cb,
            tokens,
        ))
        .child(chip(
            ("import-policy", 1),
            "Skip & report",
            skip,
            running,
            A::SetErrorPolicy(PolicyKind::Skip),
            cb,
            tokens,
        ))
        .child(div().w(px(tokens.spacing_md)))
        .child(small("Batch", tokens.ink_muted, tokens));
    for (i, b) in BATCH_PRESETS.into_iter().enumerate() {
        let text = b.map_or("Auto".to_string(), |n| n.to_string());
        policy = policy.child(chip(
            ("import-batch", i),
            text,
            o.batch_rows == b,
            running,
            A::SetBatchRows(b),
            cb,
            tokens,
        ));
    }

    let delete = row().child(checkbox(
        ("import-delete", 0),
        "Delete all existing rows first (same transaction)",
        o.delete_existing,
        running,
        true,
        A::ToggleDeleteExisting,
        cb,
        tokens,
    ));

    section("OPTIONS", tokens)
        .child(nulls)
        .child(dates)
        .child(policy)
        .child(delete)
        .child(small(
            "Everything runs in one transaction: an error or Cancel leaves the table unchanged.",
            tokens.ink_muted,
            tokens,
        ))
}

fn progress_bar(fraction: Option<f32>, tokens: &ThemeTokens) -> Div {
    let f = fraction.unwrap_or(0.0).clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(6.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(f))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.accent),
        )
}

fn status_area(dialog: &ImportDialogState, tokens: &ThemeTokens) -> Option<Div> {
    match &dialog.run {
        RunState::Running {
            progress,
            cancel_requested,
            ..
        } => {
            let text = match progress {
                _ if *cancel_requested => "Cancelling… rolling back".to_string(),
                Some(p) => {
                    let phase = match p.phase {
                        ImportPhase::Starting => "Starting",
                        ImportPhase::DeletingExisting => "Deleting existing rows",
                        ImportPhase::Inserting => "Inserting",
                        ImportPhase::Committing => "Committing",
                        ImportPhase::RollingBack => "Rolling back",
                    };
                    let mut s = format!(
                        "{phase} · {} read · {} inserted",
                        p.rows_read, p.rows_inserted
                    );
                    if p.rows_skipped > 0 {
                        s.push_str(&format!(" · {} skipped", p.rows_skipped));
                    }
                    if let Some(f) = p.fraction() {
                        s.push_str(&format!(" · {:.0}%", f * 100.0));
                    }
                    s
                }
                None => "Starting…".into(),
            };
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(tokens.spacing_xs))
                    .child(progress_bar(
                        progress.as_ref().and_then(|p| p.fraction()),
                        tokens,
                    ))
                    .child(small(text, tokens.ink_muted, tokens)),
            )
        }
        RunState::Finished(report) => {
            let (fill, ink) = match &report.outcome {
                ImportOutcome::Committed => (tokens.add_bg, tokens.add_ink),
                ImportOutcome::Cancelled => (tokens.warning_soft, tokens.warning),
                ImportOutcome::Failed(_) => (tokens.remove_bg, tokens.danger),
            };
            let mut el = div()
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs))
                .p(px(tokens.spacing_md))
                .rounded(px(tokens.radius_md))
                .bg(fill)
                .border_1()
                .border_color(tokens.line)
                .child(
                    div()
                        .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
                        .text_color(ink)
                        .child(report.summary()),
                )
                .child(small(
                    format!(
                        "{} rows read · {} batches · {} ms",
                        report.rows_read, report.batches, report.elapsed_ms
                    ),
                    tokens.ink_muted,
                    tokens,
                ));
            if let ImportOutcome::Failed(ImportFailure::InvalidRow(e)) = &report.outcome
                && report.errors.is_empty()
            {
                el = el.child(mono(e.to_string(), tokens.remove_ink, tokens));
            }
            for e in report.errors.iter().take(REPORT_ERRORS_SHOWN) {
                el = el.child(mono(clip(&e.to_string(), 140), tokens.ink, tokens));
            }
            let hidden = report
                .errors_total
                .saturating_sub(REPORT_ERRORS_SHOWN.min(report.errors.len()) as u64);
            if hidden > 0 {
                el = el.child(small(
                    format!("… and {hidden} more row errors"),
                    tokens.ink_muted,
                    tokens,
                ));
            }
            if let Some(rb) = &report.rollback_error {
                el = el.child(small(
                    format!("Rollback failed: {rb}"),
                    tokens.danger,
                    tokens,
                ));
            }
            Some(el)
        }
        RunState::Idle => dialog
            .error
            .as_ref()
            .map(|e| banner(BannerKind::Danger, e.clone(), tokens)),
    }
}

fn footer(
    dialog: &ImportDialogState,
    issues: &[MappingIssue],
    cb: &Cb,
    tokens: &ThemeTokens,
) -> Div {
    let running = dialog.is_running();
    let can_start = !running
        && dialog.preview.is_some()
        && !dialog.preview_loading
        && !issues.iter().any(|i| i.level == IssueLevel::Error);
    let start_label = if dialog.confirm_delete {
        "Confirm: delete rows & import"
    } else if dialog.report().is_some() {
        "Import again"
    } else {
        "Import"
    };
    let start = if can_start {
        let cb = Rc::clone(cb);
        let variant = if dialog.confirm_delete {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        };
        button_base("import-start", start_label, variant, tokens)
            .on_click(move |_, w, cx| cb(A::Start, w, cx))
            .into_any_element()
    } else {
        div()
            .id("import-start-disabled")
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(tokens.control_height))
            .px(px(tokens.spacing_md))
            .rounded(px(tokens.radius_md))
            .bg(tokens.bg_raised)
            .border_1()
            .border_color(tokens.line)
            .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
            .text_color(tokens.ink_faint)
            .cursor_default()
            .child(start_label)
            .into_any_element()
    };
    let secondary = if running {
        let cb = Rc::clone(cb);
        let cancelling = matches!(
            dialog.run,
            RunState::Running {
                cancel_requested: true,
                ..
            }
        );
        button_base(
            "import-cancel-run",
            if cancelling {
                "Cancelling…"
            } else {
                "Cancel import"
            },
            ButtonVariant::Secondary,
            tokens,
        )
        .on_click(move |_, w, cx| cb(A::CancelRun, w, cx))
        .into_any_element()
    } else {
        let cb = Rc::clone(cb);
        button_base("import-close", "Close", ButtonVariant::Secondary, tokens)
            .on_click(move |_, w, cx| cb(A::Close, w, cx))
            .into_any_element()
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .border_t_1()
        .border_color(tokens.line)
        .child(secondary)
        .child(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_truncates_on_char_boundary() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("héllo wörld", 6), "héllo…");
    }
}
