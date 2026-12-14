//! Mouse-first GPUI modal for backup / restore.

use std::rc::Rc;

use db_core::backup::{BackupContent, BackupOutcome, LogLevel, LogStream, PgDumpFormat, ToolKind};
use db_core::driver::DbEngine;
use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, ScrollWheelEvent,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    BannerKind, ButtonVariant, Icon, IconName, PillTone, TextStyleExt, ThemeTokens, banner,
    button_base, button_compact, input_shell, overlay_card, pill, segmented_well, status_pill,
};

use super::state::{
    BackupDialogAction, BackupDialogState, BackupField, BackupMode, BackupToggle, DialogStage,
    ToolStatus, format_bytes,
};
use crate::export_ui::{engine_label, engine_short_badge};

const LOG_LINE_HEIGHT: f32 = 18.0;

type ActionCb = Rc<dyn Fn(BackupDialogAction, &mut Window, &mut App)>;

fn click(
    cb: &ActionCb,
    action: BackupDialogAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

fn section_label(text: &'static str, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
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
        .child(label.into())
        .into_any_element()
}

/// Segmented control row inside a [`segmented_well`].
fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    items: &[(T, &'static str)],
    selected: T,
    enabled: bool,
    make_action: fn(T) -> BackupDialogAction,
    cb: &ActionCb,
    tokens: &ThemeTokens,
) -> AnyElement {
    let mut row = segmented_well(tokens).id(id).w_full();
    let hover_bg = tokens.bg_hover;
    let hover_ink = tokens.ink;
    for (idx, (value, label)) in items.iter().enumerate() {
        let is_selected = *value == selected;
        let mut seg = div()
            .id((id, idx))
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .h(px(tokens.control_height_compact))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .text_style(&::tokens::TEXT_SMALL, tokens)
            .whitespace_nowrap()
            .child(*label);
        seg = if is_selected {
            seg.bg(tokens.bg_raised)
                .font_weight(FontWeight::MEDIUM)
                .text_color(if enabled {
                    tokens.ink
                } else {
                    tokens.ink_faint
                })
        } else if !enabled {
            seg.text_color(tokens.ink_faint)
        } else {
            seg.text_color(tokens.ink_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
                .on_click(click(cb, make_action(*value)))
        };
        row = row.child(seg);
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
            .flex_1()
            .min_w_0()
            .truncate()
            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
            .text_color(tokens.ink_faint)
            .child(field.placeholder())
    } else {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
            .text_color(if editable {
                tokens.ink
            } else {
                tokens.ink_muted
            })
            .child(SharedString::from(value.to_string()))
    };
    let mut input = input_shell(focused, tokens)
        .id(SharedString::from(format!("backup-field-{field:?}")))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .child(content);
    if focused {
        input = input.child(div().flex_none().w(px(1.5)).h(px(14.0)).bg(tokens.focus));
    }
    if editable {
        input = input
            .cursor_text()
            .on_click(click(cb, BackupDialogAction::Focus(field)));
    }
    div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_xs))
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
    let mut check = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .bg(if on {
            if enabled {
                tokens.accent
            } else {
                tokens.bg_raised
            }
        } else {
            tokens.bg_input
        })
        .border_color(if on && enabled {
            tokens.accent
        } else if enabled {
            tokens.line_control
        } else {
            tokens.line
        });
    if on {
        let icon_color = if enabled {
            tokens.on_accent
        } else {
            tokens.ink_faint
        };
        check = check.child(Icon::new(IconName::Check, icon_color).size(12.0));
    }
    let hover = tokens.bg_hover;
    let mut chip = div()
        .id(SharedString::from(format!("backup-toggle-{toggle:?}")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs + 2.0))
        .h(px(tokens.row_height))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_panel)
        .border_1()
        .border_color(tokens.line)
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .text_color(if enabled {
            tokens.ink
        } else {
            tokens.ink_faint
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
    let (pill_label, color, detail, warning) = match dialog.tool_status() {
        ToolStatus::Unknown => (
            format!("{name}: not checked"),
            tokens.ink_faint,
            None,
            None,
        ),
        ToolStatus::Detecting => (format!("{name}: detecting…"), tokens.accent, None, None),
        ToolStatus::Found(tool) => (
            match &tool.version {
                Some(v) => format!("{name} {}", v.display()),
                None => format!("{name} (version unknown)"),
            },
            if tool.warning.is_some() {
                tokens.warning
            } else {
                tokens.add_ink
            },
            Some(format!("{} · {}", tool.source.label(), tool.path.display())),
            tool.warning.clone(),
        ),
        ToolStatus::Missing(err) => (format!("{name} not found"), tokens.danger, Some(err), None),
    };
    let detect_btn = if dialog.stage == DialogStage::Editing {
        button_compact("backup-detect-tool", "Detect", ButtonVariant::Secondary, tokens)
            .on_click(click(cb, BackupDialogAction::DetectTool))
            .into_any_element()
    } else {
        disabled_button("backup-detect-tool-disabled", "Detect", tokens)
    };
    let mut col = div().flex().flex_col().gap(px(tokens.spacing_xs)).w_full().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(tokens.spacing_sm))
            .child(status_pill(pill_label, color, tokens))
            .child(detect_btn),
    );
    if let Some(detail) = detail {
        col = col.child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .overflow_hidden()
                .child(SharedString::from(detail)),
        );
    }
    if let Some(w) = warning {
        col = col.child(banner(BannerKind::Warning, w, tokens));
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
            .rounded(px(tokens.radius_sm))
            .bg(tokens.accent),
        // indeterminate: pulse-free static stripe (no animation dependency)
        None => div()
            .h_full()
            .w(px(bar_width * 0.25))
            .ml(px(bar_width
                * 0.75
                * ((p.elapsed.as_millis() % 2000) as f32 / 2000.0)))
            .rounded(px(tokens.radius_sm))
            .bg(tokens.accent),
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
        .gap(px(tokens.spacing_xs))
        .w_full()
        .child(
            div()
                .w_full()
                .h(px(6.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_app)
                .border_1()
                .border_color(tokens.line)
                .overflow_hidden()
                .child(fill),
        )
        .child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(SharedString::from(stats.join(" · "))),
        );
    if let Some(obj) = &p.current_object {
        block = block.child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink)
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
            LOG_LINE_HEIGHT * super::state::LOG_VISIBLE_LINES as f32 + 12.0
        ))
        .p(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
        .overflow_hidden()
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens);
    for line in dialog.visible_log() {
        let color = match (line.level, line.stream) {
            (LogLevel::Error, _) => tokens.danger,
            (LogLevel::ErrorDetail, _) => tokens.remove_ink,
            (LogLevel::Warning, _) => tokens.warning,
            (LogLevel::Info, LogStream::Info) => tokens.info,
            (LogLevel::Info, LogStream::Stdout) => tokens.ink,
            (LogLevel::Info, LogStream::Stderr) => tokens.ink_muted,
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
        BackupOutcome::Succeeded => ("Completed", tokens.add_ink),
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
    let mut block = div().flex().flex_col().gap(px(tokens.spacing_xs)).w_full().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(tokens.spacing_sm))
            .child(status_pill(label, color, tokens))
            .child(
                div()
                    .text_style(&::tokens::TEXT_SMALL, tokens)
                    .text_color(tokens.ink_muted)
                    .child(SharedString::from(summary)),
            ),
    );
    if let Some(path) = &r.output_path {
        block = block.child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink)
                .child(SharedString::from(format!("Saved to {}", path.display()))),
        );
    }
    for (i, err) in r.errors.iter().take(4).enumerate() {
        block = block.child(
            div()
                .id(("backup-error", i))
                .w_full()
                .px(px(tokens.spacing_sm))
                .py(px(tokens.spacing_xs))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.remove_bg)
                .border_1()
                .border_color(tokens.line)
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.remove_ink)
                .child(SharedString::from(
                    err.lines().take(3).collect::<Vec<_>>().join("  ⏎ "),
                )),
        );
    }
    if r.errors.len() > 4 {
        block = block.child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(SharedString::from(format!(
                    "… {} more error(s) in the log",
                    r.errors.len() - 4
                ))),
        );
    }
    Some(block.into_any_element())
}

/// Render the backup / restore modal card (host wraps it in [`ui_kit::modal_scrim`]).
/// All interaction is reported through `on_action`; the coordinator applies it with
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
                .child(Icon::new(IconName::Backup, tokens.ink_muted))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_TITLE, tokens)
                        .text_color(tokens.ink)
                        .child(dialog.title()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(tokens.spacing_xs))
                .child(pill(
                    SharedString::from(format!(
                        "{} · {}",
                        dialog.profile_name, dialog.profile_database
                    )),
                    PillTone::Accent,
                    tokens,
                ))
                .child(pill(
                    format!(
                        "{} {}",
                        engine_short_badge(dialog.engine),
                        engine_label(dialog.engine)
                    ),
                    PillTone::Neutral,
                    tokens,
                )),
        );

    let mode_bar = div()
        .px(px(tokens.spacing_xl))
        .pt(px(tokens.spacing_lg))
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
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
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
                .gap(px(tokens.spacing_xs))
                .w_full()
                .child(section_label("LOG", tokens))
                .child(log_panel(dialog, &cb, tokens)),
        );
    }
    if let Some(err) = &dialog.error {
        body = body.child(banner(BannerKind::Danger, err.clone(), tokens));
    }

    let mut card = overlay_card(tokens)
        .id("backup-modal-card")
        .w(px(640.0))
        .max_h_full()
        .child(header)
        .child(mode_bar)
        .child(body);

    // --- destructive confirmation ------------------------------------------
    if dialog.stage == DialogStage::ConfirmRestore {
        card = card.child(
            div()
                .id("backup-confirm-restore")
                .px(px(tokens.spacing_xl))
                .pb(px(tokens.spacing_md))
                .child(banner(
                    BannerKind::Danger,
                    format!(
                        "Destructive operation: {}",
                        dialog.restore_confirmation_text()
                    ),
                    tokens,
                )),
        );
    }

    // --- footer ------------------------------------------------------------
    let mut footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .border_t_1()
        .border_color(tokens.line);
    match dialog.stage {
        DialogStage::Editing => {
            let tool_ready = matches!(dialog.tool_status(), ToolStatus::Found(_));
            let start_label = match dialog.mode {
                BackupMode::Backup => "Start backup",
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
                button_base("backup-btn-cancel", "Cancel", ButtonVariant::Secondary, tokens)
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
    card.child(footer).into_any_element()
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
