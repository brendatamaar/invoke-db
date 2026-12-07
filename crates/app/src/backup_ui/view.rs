//! Mouse-first GPUI modal for backup / restore (Linear dark tokens).

use std::rc::Rc;

use db_core::backup::{BackupContent, BackupOutcome, LogLevel, LogStream, PgDumpFormat, ToolKind};
use db_core::driver::DbEngine;
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

use super::state::{
    BackupDialogAction, BackupDialogState, BackupField, BackupMode, BackupToggle, DialogStage,
    ToolStatus, format_bytes,
};
use crate::export_ui::{engine_label, engine_short_badge};

const LOG_LINE_HEIGHT: f32 = 16.0;

type ActionCb = Rc<dyn Fn(BackupDialogAction, &mut Window, &mut App)>;

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn click(
    cb: &ActionCb,
    action: BackupDialogAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

fn section_label(text: &'static str, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(text)
}

fn disabled_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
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
        .child(label.into())
        .into_any_element()
}

/// Segmented control row.
fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    items: &[(T, &'static str)],
    selected: T,
    enabled: bool,
    make_action: fn(T) -> BackupDialogAction,
    cb: &ActionCb,
    tokens: &ThemeTokens,
) -> AnyElement {
    let mut row = div()
        .id(id)
        .flex()
        .flex_row()
        .w_full()
        .gap(px(tokens.spacing_xs));
    for (idx, (value, label)) in items.iter().enumerate() {
        let btn = if !enabled {
            disabled_button((id, idx), *label, tokens)
        } else {
            let variant = if *value == selected {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            };
            button_base((id, idx), *label, variant, tokens)
                .on_click(click(cb, make_action(*value)))
                .into_any_element()
        };
        row = row.child(div().flex_1().child(btn));
    }
    row.into_any_element()
}

fn text_field(
    dialog: &BackupDialogState,
    field: BackupField,
    cb: &ActionCb,
    tokens: &ThemeTokens,
) -> AnyElement {
    let focused = dialog.focused == Some(field);
    let value = dialog.field_text(field);
    let editable = dialog.stage == DialogStage::Editing;
    let content = if value.is_empty() {
        div()
            .text_color(tokens.text_muted)
            .child(field.placeholder())
    } else {
        div()
            .text_color(if editable {
                tokens.text_primary
            } else {
                tokens.text_secondary
            })
            .child(SharedString::from(value.to_string()))
    };
    let mut input = div()
        .id(SharedString::from(format!("backup-field-{field:?}")))
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .h(px(28.0))
        .px(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(if focused {
            tokens.border_focus
        } else {
            tokens.border_default
        })
        .overflow_hidden()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_sm))
        .child(content);
    if focused {
        input = input.child(div().w(px(1.0)).h(px(14.0)).bg(tokens.accent));
    }
    if editable {
        input = input
            .cursor_text()
            .on_click(click(cb, BackupDialogAction::Focus(field)));
    }
    div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .w_full()
        .child(section_label(field.label(), tokens))
        .child(input)
        .into_any_element()
}

fn toggle_chip(
    dialog: &BackupDialogState,
    toggle: BackupToggle,
    cb: &ActionCb,
    tokens: &ThemeTokens,
) -> AnyElement {
    let on = dialog.toggle_value(toggle);
    let enabled = dialog.toggle_enabled(toggle);
    let check = div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(14.0))
        .h(px(14.0))
        .rounded(px(3.0))
        .border_1()
        .bg(if on { tokens.accent } else { tokens.bg_input })
        .border_color(if on {
            tokens.accent_hover
        } else {
            tokens.border_default
        })
        .text_size(px(9.0))
        .font_weight(FontWeight::BOLD)
        .text_color(tokens.text_primary)
        .child(if on { "✓" } else { "" });
    let hover = tokens.bg_hover;
    let mut chip = div()
        .id(SharedString::from(format!("backup-toggle-{toggle:?}")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs + 2.0))
        .px(px(tokens.spacing_sm))
        .py(px(4.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_surface)
        .border_1()
        .border_color(tokens.border_subtle)
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .text_color(if enabled {
            tokens.text_primary
        } else {
            tokens.text_disabled
        })
        .child(check)
        .child(toggle.label());
    if enabled {
        chip = chip
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(click(cb, BackupDialogAction::Toggle(toggle)));
    }
    chip.into_any_element()
}

fn tool_row(dialog: &BackupDialogState, cb: &ActionCb, tokens: &ThemeTokens) -> AnyElement {
    let kind = dialog.required_tool();
    let name = kind.map_or("tool", ToolKind::program_name);
    let (pill, color, detail, warning) = match dialog.tool_status() {
        ToolStatus::Unknown => (
            format!("{name}: not checked"),
            tokens.text_muted,
            None,
            None,
        ),
        ToolStatus::Detecting => (format!("{name}: detecting…"), tokens.info, None, None),
        ToolStatus::Found(tool) => (
            match &tool.version {
                Some(v) => format!("{name} {}", v.display()),
                None => format!("{name} (version unknown)"),
            },
            if tool.warning.is_some() {
                tokens.warning
            } else {
                tokens.success
            },
            Some(format!("{} · {}", tool.source.label(), tool.path.display())),
            tool.warning.clone(),
        ),
        ToolStatus::Missing(err) => (format!("{name} not found"), tokens.danger, Some(err), None),
    };
    let detect_btn = if dialog.stage == DialogStage::Editing {
        button_base("backup-detect-tool", "Detect", ButtonVariant::Ghost, tokens)
            .on_click(click(cb, BackupDialogAction::DetectTool))
            .into_any_element()
    } else {
        disabled_button("backup-detect-tool-disabled", "Detect", tokens)
    };
    let mut col = div().flex().flex_col().gap(px(3.0)).w_full().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(tokens.spacing_sm))
            .child(status_pill(pill, color, tokens))
            .child(detect_btn),
    );
    if let Some(detail) = detail {
        col = col.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .overflow_hidden()
                .child(SharedString::from(detail)),
        );
    }
    if let Some(w) = warning {
        col = col.child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.warning)
                .child(SharedString::from(format!("⚠ {w}"))),
        );
    }
    col.into_any_element()
}

fn progress_block(dialog: &BackupDialogState, tokens: &ThemeTokens) -> Option<AnyElement> {
    let p = dialog.progress.as_ref()?;
    if dialog.stage != DialogStage::Running {
        return None;
    }
    let fraction = p.fraction();
    let bar_width = 592.0;
    let fill = match fraction {
        Some(f) => div()
            .h_full()
            .w(px(bar_width * f))
            .rounded(px(2.0))
            .bg(tokens.accent),
        // indeterminate: pulse-free static stripe (no animation dependency)
        None => div()
            .h_full()
            .w(px(bar_width * 0.25))
            .ml(px(bar_width
                * 0.75
                * ((p.elapsed.as_millis() % 2000) as f32 / 2000.0)))
            .rounded(px(2.0))
            .bg(with_alpha(tokens.accent, 0.7)),
    };
    let mut stats = vec![p.phase.label().to_string()];
    match p.objects_total {
        Some(total) => stats.push(format!("object {} of {total}", p.objects_done)),
        None if p.objects_done > 0 => stats.push(format!("{} objects", p.objects_done)),
        None => {}
    }
    stats.push(match p.bytes_total {
        Some(total) => format!("{} / {}", format_bytes(p.bytes_done), format_bytes(total)),
        None => format_bytes(p.bytes_done),
    });
    stats.push(format!("{:.1}s", p.elapsed.as_secs_f64()));
    let mut block = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .w_full()
        .child(
            div()
                .w_full()
                .h(px(6.0))
                .rounded(px(3.0))
                .bg(tokens.bg_input)
                .overflow_hidden()
                .child(fill),
        )
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_secondary)
                .child(SharedString::from(stats.join(" · "))),
        );
    if let Some(obj) = &p.current_object {
        block = block.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_primary)
                .overflow_hidden()
                .child(SharedString::from(obj.clone())),
        );
    }
    Some(block.into_any_element())
}

fn log_panel(dialog: &BackupDialogState, cb: &ActionCb, tokens: &ThemeTokens) -> AnyElement {
    let mut panel = div()
        .id("backup-log")
        .flex()
        .flex_col()
        .w_full()
        .h(px(
            LOG_LINE_HEIGHT * super::state::LOG_VISIBLE_LINES as f32 + 10.0
        ))
        .p(px(5.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.border_subtle)
        .overflow_hidden()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs));
    for line in dialog.visible_log() {
        let color = match (line.level, line.stream) {
            (LogLevel::Error, _) => tokens.danger,
            (LogLevel::ErrorDetail, _) => with_alpha(tokens.danger, 0.75),
            (LogLevel::Warning, _) => tokens.warning,
            (LogLevel::Info, LogStream::Info) => tokens.info,
            (LogLevel::Info, LogStream::Stdout) => tokens.text_secondary,
            (LogLevel::Info, LogStream::Stderr) => tokens.text_muted,
        };
        panel = panel.child(
            div()
                .h(px(LOG_LINE_HEIGHT))
                .flex_none()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(color)
                .child(SharedString::from(line.text.clone())),
        );
    }
    let cb = Rc::clone(cb);
    panel
        .on_scroll_wheel(move |ev: &ScrollWheelEvent, window, cx| {
            let dy = f32::from(ev.delta.pixel_delta(px(LOG_LINE_HEIGHT)).y);
            let lines = (dy / LOG_LINE_HEIGHT).round() as i32;
            if lines != 0 {
                cb(BackupDialogAction::ScrollLog(lines), window, cx);
            }
        })
        .into_any_element()
}

fn result_block(dialog: &BackupDialogState, tokens: &ThemeTokens) -> Option<AnyElement> {
    if dialog.stage != DialogStage::Finished {
        return None;
    }
    let r = dialog.result.as_ref()?;
    let (label, color) = match r.outcome {
        BackupOutcome::Succeeded => ("Completed", tokens.success),
        BackupOutcome::SucceededWithErrors => ("Completed with errors", tokens.warning),
        BackupOutcome::Failed { .. } => ("Failed", tokens.danger),
        BackupOutcome::Cancelled => ("Cancelled", tokens.warning),
    };
    let mut summary = format!(
        "{} · {} · {:.1}s",
        format_bytes(r.bytes),
        if r.objects_done == 1 {
            "1 object".to_string()
        } else {
            format!("{} objects", r.objects_done)
        },
        r.duration.as_secs_f64()
    );
    if let BackupOutcome::Failed {
        exit_code: Some(code),
    } = r.outcome
    {
        summary.push_str(&format!(" · exit code {code}"));
    }
    let mut block = div().flex().flex_col().gap(px(4.0)).w_full().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(tokens.spacing_sm))
            .child(status_pill(label, color, tokens))
            .child(
                div()
                    .font_family(tokens.font_sans.clone())
                    .text_size(px(tokens.text_xs))
                    .text_color(tokens.text_secondary)
                    .child(SharedString::from(summary)),
            ),
    );
    if let Some(path) = &r.output_path {
        block = block.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_primary)
                .child(SharedString::from(format!("Saved to {}", path.display()))),
        );
    }
    for (i, err) in r.errors.iter().take(4).enumerate() {
        block = block.child(
            div()
                .id(("backup-error", i))
                .w_full()
                .px(px(tokens.spacing_sm))
                .py(px(3.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.danger, 0.12))
                .border_1()
                .border_color(with_alpha(tokens.danger, 0.3))
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.danger)
                .child(SharedString::from(
                    err.lines().take(3).collect::<Vec<_>>().join("  ⏎ "),
                )),
        );
    }
    if r.errors.len() > 4 {
        block = block.child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(SharedString::from(format!(
                    "… {} more error(s) in the log",
                    r.errors.len() - 4
                ))),
        );
    }
    Some(block.into_any_element())
}

/// Render the backup / restore modal. All interaction is reported through
/// `on_action`; the coordinator applies it with
/// [`BackupDialogState::handle_action`] and runs the returned effect.
pub fn render_backup_modal(
    dialog: &BackupDialogState,
    tokens: &ThemeTokens,
    on_action: impl Fn(BackupDialogAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: ActionCb = Rc::new(on_action);
    let editing = dialog.stage == DialogStage::Editing;

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(tokens.radius_sm))
                        .bg(with_alpha(tokens.accent, 0.16))
                        .border_1()
                        .border_color(with_alpha(tokens.accent, 0.4))
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.accent)
                        .child(match dialog.mode {
                            BackupMode::Backup => "BACKUP",
                            BackupMode::Restore => "RESTORE",
                        }),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_md))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.text_primary)
                        .child(dialog.title()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(tokens.spacing_xs))
                .child(status_pill(
                    SharedString::from(format!(
                        "{} · {}",
                        dialog.profile_name, dialog.profile_database
                    )),
                    tokens.info,
                    tokens,
                ))
                .child(status_pill(
                    format!(
                        "{} {}",
                        engine_short_badge(dialog.engine),
                        engine_label(dialog.engine)
                    ),
                    tokens.badge_db,
                    tokens,
                )),
        );

    let mut card = div()
        .id("backup-modal-card")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w(px(640.0))
        .max_h_full()
        .p(px(tokens.spacing_lg))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_surface_elevated)
        .border_1()
        .border_color(tokens.border_strong)
        .child(header)
        .child(segmented(
            "backup-mode",
            &[
                (BackupMode::Backup, "Backup"),
                (BackupMode::Restore, "Restore"),
            ],
            dialog.mode,
            editing,
            BackupDialogAction::SetMode,
            &cb,
            tokens,
        ));

    // Only the middle scrolls: the header and the buttons stay on screen however
    // long the options and the log get.
    let mut body = div()
        .id("backup-modal-body")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .child(tool_row(dialog, &cb, tokens));

    // --- options ---------------------------------------------------------
    if matches!(
        dialog.stage,
        DialogStage::Editing | DialogStage::ConfirmRestore
    ) {
        let mut options = div().flex().flex_col().gap(px(tokens.spacing_sm)).w_full();
        match dialog.mode {
            BackupMode::Backup => {
                options = options.child(segmented(
                    "backup-content",
                    &[
                        (
                            BackupContent::SchemaAndData,
                            BackupContent::SchemaAndData.label(),
                        ),
                        (BackupContent::SchemaOnly, BackupContent::SchemaOnly.label()),
                        (BackupContent::DataOnly, BackupContent::DataOnly.label()),
                    ],
                    dialog.backup.content,
                    editing,
                    BackupDialogAction::SetContent,
                    &cb,
                    tokens,
                ));
                if dialog.engine == DbEngine::Postgres {
                    options = options.child(segmented(
                        "backup-format",
                        &[
                            (PgDumpFormat::Plain, PgDumpFormat::Plain.label()),
                            (PgDumpFormat::Custom, PgDumpFormat::Custom.label()),
                        ],
                        dialog.backup.pg_format,
                        editing,
                        BackupDialogAction::SetBackupFormat,
                        &cb,
                        tokens,
                    ));
                }
            }
            BackupMode::Restore => {
                if dialog.engine == DbEngine::Postgres {
                    options = options.child(segmented(
                        "restore-format",
                        &[
                            (PgDumpFormat::Plain, "Plain SQL (psql)"),
                            (PgDumpFormat::Custom, "Custom archive (pg_restore)"),
                        ],
                        dialog.restore.pg_format,
                        editing,
                        BackupDialogAction::SetRestoreFormat,
                        &cb,
                        tokens,
                    ));
                }
            }
        }
        let mut toggles = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens.spacing_xs));
        for t in dialog.visible_toggles() {
            toggles = toggles.child(toggle_chip(dialog, t, &cb, tokens));
        }
        options = options.child(toggles);

        // Fields: filters side by side in pairs, then the rest full width.
        let fields = dialog.visible_fields();
        let mut i = 0;
        while i < fields.len() {
            let f = fields[i];
            let paired = matches!(f, BackupField::IncludeSchemas | BackupField::IncludeTables)
                && i + 1 < fields.len();
            if paired {
                options = options.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(tokens.spacing_sm))
                        .w_full()
                        .child(div().flex_1().child(text_field(dialog, f, &cb, tokens)))
                        .child(div().flex_1().child(text_field(
                            dialog,
                            fields[i + 1],
                            &cb,
                            tokens,
                        ))),
                );
                i += 2;
            } else {
                options = options.child(text_field(dialog, f, &cb, tokens));
                i += 1;
            }
        }
        body = body.child(options);
    }

    if let Some(progress) = progress_block(dialog, tokens) {
        body = body.child(progress);
    }
    if let Some(result) = result_block(dialog, tokens) {
        body = body.child(result);
    }
    if !dialog.log.is_empty() {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .w_full()
                .child(section_label("LOG", tokens))
                .child(log_panel(dialog, &cb, tokens)),
        );
    }
    if let Some(err) = &dialog.error {
        body = body.child(
            div()
                .w_full()
                .px(px(tokens.spacing_sm + 2.0))
                .py(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.danger, 0.14))
                .border_1()
                .border_color(with_alpha(tokens.danger, 0.35))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.danger)
                .child(SharedString::from(err.clone())),
        );
    }

    card = card.child(body);

    // --- destructive confirmation ------------------------------------------
    if dialog.stage == DialogStage::ConfirmRestore {
        card = card.child(
            div()
                .id("backup-confirm-restore")
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .p(px(tokens.spacing_sm + 2.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.danger, 0.14))
                .border_1()
                .border_color(with_alpha(tokens.danger, 0.45))
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_sm))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.danger)
                        .child("Destructive operation"),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_primary)
                        .child(SharedString::from(dialog.restore_confirmation_text())),
                ),
        );
    }

    // --- footer ------------------------------------------------------------
    let mut footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(tokens.spacing_sm))
        .pt(px(tokens.spacing_xs));
    match dialog.stage {
        DialogStage::Editing => {
            let tool_ready = matches!(dialog.tool_status(), ToolStatus::Found(_));
            let start_label = match dialog.mode {
                BackupMode::Backup => "Start Backup",
                BackupMode::Restore => "Restore…",
            };
            footer = footer.child(
                button_base(
                    "backup-btn-close",
                    "Close",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(click(&cb, BackupDialogAction::Close)),
            );
            footer = footer.child(if tool_ready {
                button_base(
                    "backup-btn-start",
                    start_label,
                    ButtonVariant::Primary,
                    tokens,
                )
                .on_click(click(&cb, BackupDialogAction::Start))
                .into_any_element()
            } else {
                disabled_button("backup-btn-start-disabled", start_label, tokens)
            });
        }
        DialogStage::ConfirmRestore => {
            footer = footer
                .child(
                    button_base("backup-btn-back", "Back", ButtonVariant::Secondary, tokens)
                        .on_click(click(&cb, BackupDialogAction::BackToEdit)),
                )
                .child(
                    button_base(
                        "backup-btn-confirm-restore",
                        "Restore (overwrite)",
                        ButtonVariant::Danger,
                        tokens,
                    )
                    .on_click(click(&cb, BackupDialogAction::ConfirmRestore)),
                );
        }
        DialogStage::Running => {
            footer = footer.child(if dialog.cancel_requested {
                disabled_button("backup-btn-cancelling", "Cancelling…", tokens)
            } else {
                button_base("backup-btn-cancel", "Cancel", ButtonVariant::Danger, tokens)
                    .on_click(click(&cb, BackupDialogAction::Cancel))
                    .into_any_element()
            });
        }
        DialogStage::Finished => {
            footer = footer
                .child(
                    button_base("backup-btn-again", "Back", ButtonVariant::Secondary, tokens)
                        .on_click(click(&cb, BackupDialogAction::BackToEdit)),
                )
                .child(
                    button_base("backup-btn-done", "Close", ButtonVariant::Primary, tokens)
                        .on_click(click(&cb, BackupDialogAction::Close)),
                );
        }
    }
    card = card.child(footer);

    div()
        .id("backup-modal-backdrop")
        .absolute()
        .inset_0()
        // Clicks and scrolling must not reach the editor or grid behind.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0.0, 0.0, 0.0, 0.58))
        .p(px(tokens.spacing_lg))
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::backup_ui::state::{BackupResultSummary, DetectedTool};
    use db_core::backup::{BackupEvent, BackupPhase, BackupProgress, LogLine, ToolSource};
    use db_core::driver::{ConnectionConfig, Credentials, Endpoint, SslMode};
    use ui_kit::theme;

    fn cfg(engine: DbEngine) -> ConnectionConfig {
        ConnectionConfig {
            engine,
            endpoint: Some(Endpoint::new("localhost", 5432)),
            file_path: None,
            database: "app".into(),
            username: "u".into(),
            ssl_mode: SslMode::Disable,
            connect_timeout_ms: 1000,
            read_only: false,
        }
    }

    #[test]
    fn backup_ui_headless_render_every_stage() {
        let tokens = theme();
        for engine in [DbEngine::Postgres, DbEngine::MySql] {
            for mode in [BackupMode::Backup, BackupMode::Restore] {
                let mut d = BackupDialogState::new(
                    "Local",
                    &cfg(engine),
                    mode,
                    std::time::SystemTime::now(),
                );
                let _unknown = render_backup_modal(&d, &tokens, |_, _, _| {});
                let kind = d.required_tool().unwrap();
                d.initial_effect();
                let _detecting = render_backup_modal(&d, &tokens, |_, _, _| {});
                d.apply_tool_detected(kind, Err("not found on PATH".into()));
                let _missing = render_backup_modal(&d, &tokens, |_, _, _| {});
                d.apply_tool_detected(
                    kind,
                    Ok(DetectedTool {
                        kind,
                        path: PathBuf::from("/usr/bin/x"),
                        source: ToolSource::Path,
                        version: None,
                        warning: Some("older than server".into()),
                    }),
                );
                d.focused = Some(BackupField::ToolPath);
                d.error = Some("boom".into());
                let _editing = render_backup_modal(&d, &tokens, |_, _, _| {});

                d.stage = DialogStage::ConfirmRestore;
                let _confirm = render_backup_modal(&d, &tokens, |_, _, _| {});

                d.prepare_run(&cfg(engine), &Credentials::default()).ok();
                d.stage = DialogStage::Running;
                d.progress = Some(BackupProgress::default());
                let _running_indeterminate = render_backup_modal(&d, &tokens, |_, _, _| {});
                d.apply_event(BackupEvent::Progress(BackupProgress {
                    phase: BackupPhase::DumpingData,
                    current_object: Some("public.orders".into()),
                    objects_done: 2,
                    objects_total: Some(5),
                    bytes_done: 2048,
                    bytes_total: Some(4096),
                    elapsed: Duration::from_millis(1500),
                }));
                for level in [
                    LogLevel::Info,
                    LogLevel::Warning,
                    LogLevel::Error,
                    LogLevel::ErrorDetail,
                ] {
                    d.apply_event(BackupEvent::Log(LogLine {
                        stream: LogStream::Stderr,
                        level,
                        text: format!("{level:?} line"),
                    }));
                }
                d.cancel_requested = true;
                let _running = render_backup_modal(&d, &tokens, |_, _, _| {});

                d.stage = DialogStage::Finished;
                for outcome in [
                    BackupOutcome::Succeeded,
                    BackupOutcome::SucceededWithErrors,
                    BackupOutcome::Failed { exit_code: Some(1) },
                    BackupOutcome::Cancelled,
                ] {
                    d.result = Some(BackupResultSummary {
                        outcome,
                        exit_code: Some(1),
                        duration: Duration::from_secs(3),
                        bytes: 1_000_000,
                        objects_done: 7,
                        output_path: Some(PathBuf::from("/tmp/app.sql")),
                        errors: (0..6).map(|i| format!("ERROR {i}\nLINE 1: x")).collect(),
                    });
                    let _finished = render_backup_modal(&d, &tokens, |_, _, _| {});
                }
            }
        }
    }
}
