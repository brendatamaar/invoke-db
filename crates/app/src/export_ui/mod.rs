//! Phase 4 Export UI modal & multi-engine profile switcher helpers.

pub mod engine_switcher;
pub mod xlsx;

use std::rc::Rc;

use db_core::driver::DbEngine;
use db_core::export::{ExportFormat, ExportOptions, ExportSource, ExportStats};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px, transparent_black,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

pub use engine_switcher::{
    SUPPORTED_ENGINES, default_database_for_engine, default_port_for_engine,
    default_username_for_engine, engine_label, engine_short_badge, render_engine_switcher,
};

/// Known export file extensions automatically swapped when switching formats.
const KNOWN_EXPORT_EXTENSIONS: [&str; 5] = [".csv", ".json", ".sql", ".md", ".xlsx"];

/// UI state for the Phase 4 streaming export modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportDialogState {
    pub source: ExportSource,
    pub format: ExportFormat,
    pub include_bom: bool,
    pub output_path: String,
    pub engine: DbEngine,
    pub schema_name: Option<String>,
    pub table_name: Option<String>,
    pub exporting: bool,
    pub progress_rows: usize,
    pub error: Option<String>,
    pub last_stats: Option<ExportStats>,
    /// Options shown when [`ExportFormat::Xlsx`] is selected.
    pub xlsx: xlsx::XlsxDialogState,
}

impl ExportDialogState {
    /// Open an export dialog targeting the currently active query result grid.
    pub fn for_query_result(engine: DbEngine, table_hint: Option<(String, String)>) -> Self {
        let (schema_name, table_name, base_name) = match table_hint {
            Some((schema, table)) if !table.trim().is_empty() => {
                let clean_schema = (!schema.trim().is_empty()).then_some(schema);
                let stem = sanitize_filename_stem(&table, "query_result");
                (clean_schema, Some(table), stem)
            }
            _ => (None, None, "query_result".to_string()),
        };

        let format = ExportFormat::Csv;
        Self {
            source: ExportSource::QueryResult,
            format,
            include_bom: true,
            output_path: format!("{base_name}.{}", format.extension()),
            engine,
            schema_name,
            table_name,
            exporting: false,
            progress_rows: 0,
            error: None,
            last_stats: None,
            xlsx: xlsx::XlsxDialogState::default(),
        }
    }

    /// Open an export dialog targeting a full table selected in the Schema Browser.
    pub fn for_schema_table(
        engine: DbEngine,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        let schema = schema.into();
        let table = table.into();
        let stem = sanitize_filename_stem(&table, "table_export");
        let format = ExportFormat::Csv;

        Self {
            source: ExportSource::Table {
                schema: schema.clone(),
                table: table.clone(),
            },
            format,
            include_bom: true,
            output_path: format!("{stem}.{}", format.extension()),
            engine,
            schema_name: (!schema.trim().is_empty()).then_some(schema),
            table_name: (!table.trim().is_empty()).then_some(table),
            exporting: false,
            progress_rows: 0,
            error: None,
            last_stats: None,
            xlsx: xlsx::XlsxDialogState::default(),
        }
    }

    /// Convert current dialog selections into [`ExportOptions`] for `db_core::export::StreamingExporter`.
    pub fn to_export_options(&self) -> ExportOptions {
        let mut opts = ExportOptions::for_format(self.format, self.engine);
        opts.include_bom = self.include_bom && self.format == ExportFormat::Csv;
        opts.schema_name = self.schema_name.clone();
        opts.table_name = self.table_name.clone();
        if self.format == ExportFormat::Xlsx {
            self.xlsx.apply_to_export_options(&mut opts);
            // An invalid sheet name blocks the Export button, so this is the
            // validated value; fall back to defaults defensively.
            opts.xlsx = self.xlsx.to_xlsx_options().unwrap_or_default();
        }
        opts
    }

    /// Switch the export format and automatically swap the trailing file extension
    /// if `output_path` ends with `.csv`, `.json`, `.sql`, or `.md` (case-insensitive).
    pub fn set_format(&mut self, format: ExportFormat) {
        self.format = format;
        self.error = None;
        let lower = self.output_path.to_ascii_lowercase();
        for ext in KNOWN_EXPORT_EXTENSIONS {
            if lower.ends_with(ext) {
                let prefix_len = self.output_path.len() - ext.len();
                self.output_path.truncate(prefix_len);
                self.output_path.push('.');
                self.output_path.push_str(format.extension());
                break;
            }
        }
    }

    /// Toggle the UTF-8 BOM option for Excel-compatible CSV exports.
    pub fn toggle_bom(&mut self) {
        self.include_bom = !self.include_bom;
    }

    /// Human-readable source badge label (`Query Result` or `Table: schema.table`).
    pub fn source_label(&self) -> String {
        match &self.source {
            ExportSource::QueryResult => "Query Result".to_string(),
            ExportSource::Table { schema, table } => {
                if schema.is_empty() {
                    format!("Table: {table}")
                } else {
                    format!("Table: {schema}.{table}")
                }
            }
        }
    }
}

/// Mouse-first actions emitted by [`render_export_modal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportDialogAction {
    SetFormat(ExportFormat),
    ToggleBom,
    FocusPath,
    ConfirmExport,
    Cancel,
    /// XLSX options section (only shown for [`ExportFormat::Xlsx`]).
    Xlsx(xlsx::XlsxOptionsAction),
}

fn sanitize_filename_stem(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn format_byte_count(bytes: usize) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn disabled_modal_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    tokens: &ThemeTokens,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_row()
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
        .cursor_default()
        .child(label.into())
        .into_any_element()
}

/// Mouse-first Linear-dark GPUI modal for configuring and triggering streaming exports
/// (`CSV`, `JSON`, `SQL INSERT`, `Markdown`) from query results or Schema Browser tables.
pub fn render_export_modal(
    dialog: &ExportDialogState,
    path_focused: bool,
    sheet_name_focused: bool,
    tokens: &ThemeTokens,
    on_action: impl Fn(ExportDialogAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let make_cb = |action: ExportDialogAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| cb(action, window, cx)
    };

    let source_pill_color = match dialog.source {
        ExportSource::QueryResult => tokens.info,
        ExportSource::Table { .. } => tokens.badge_table,
    };
    let engine_color = engine_switcher::engine_badge_color(dialog.engine, tokens);

    // Format selector row (CSV / JSON / SQL INSERT / Markdown)
    let mut format_row = div()
        .id("export-format-selector")
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .gap(px(tokens.spacing_xs));

    for (idx, fmt) in ExportFormat::all().into_iter().enumerate() {
        let is_selected = dialog.format == fmt;
        let variant = if is_selected {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        };
        let btn = if dialog.exporting {
            disabled_modal_button(("export-fmt-disabled", idx), fmt.label(), tokens)
        } else {
            button_base(("export-fmt", idx), fmt.label(), variant, tokens)
                .flex_1()
                .on_click(make_cb(ExportDialogAction::SetFormat(fmt)))
                .into_any_element()
        };
        format_row = format_row.child(div().flex_1().child(btn));
    }

    // Main modal body
    let mut card = div()
        .id("export-modal-card")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w(px(540.0))
        .p(px(tokens.spacing_lg))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_surface_elevated)
        .border_1()
        .border_color(tokens.border_strong)
        .child(
            // Header
            div()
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
                                .border_color(with_alpha(tokens.accent, 0.40))
                                .font_family(tokens.font_mono.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.accent)
                                .child("EXPORT"),
                        )
                        .child(
                            div()
                                .font_family(tokens.font_sans.clone())
                                .text_size(px(tokens.text_md))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child("Export Data"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens.spacing_xs))
                        .child(status_pill(dialog.source_label(), source_pill_color, tokens))
                        .child(status_pill(
                            engine_short_badge(dialog.engine),
                            engine_color,
                            tokens,
                        )),
                ),
        )
        .child(
            // Format group
            div()
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs))
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.text_muted)
                        .child("FORMAT"),
                )
                .child(format_row),
        );

    // Format-specific options
    if dialog.format == ExportFormat::Csv {
        let hover_bg = tokens.bg_hover;
        let check_box = div()
            .flex()
            .items_center()
            .justify_center()
            .w(px(16.0))
            .h(px(16.0))
            .rounded(px(3.0))
            .border_1()
            .bg(if dialog.include_bom {
                tokens.accent
            } else {
                tokens.bg_input
            })
            .border_color(if dialog.include_bom {
                tokens.accent_hover
            } else {
                tokens.border_default
            })
            .font_family(tokens.font_mono.clone())
            .text_size(px(10.0))
            .font_weight(FontWeight::BOLD)
            .text_color(tokens.text_primary)
            .child(if dialog.include_bom { "✓" } else { "" });

        let mut bom_toggle = div()
            .id("export-toggle-bom")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .px(px(tokens.spacing_sm + 2.0))
            .py(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .bg(tokens.bg_surface)
            .border_1()
            .border_color(tokens.border_subtle)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .child(check_box)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .font_family(tokens.font_sans.clone())
                                    .text_size(px(tokens.text_sm))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(tokens.text_primary)
                                    .child("UTF-8 BOM (Excel)"),
                            )
                            .child(
                                div()
                                    .font_family(tokens.font_sans.clone())
                                    .text_size(px(tokens.text_xs))
                                    .text_color(tokens.text_muted)
                                    .child("Prepend EF BB BF so Microsoft Excel opens UTF-8 cleanly"),
                            ),
                    ),
            );

        if !dialog.exporting {
            bom_toggle = bom_toggle
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(make_cb(ExportDialogAction::ToggleBom));
        }
        card = card.child(bom_toggle);
    } else if dialog.format == ExportFormat::Xlsx {
        let cb = Rc::clone(&on_action);
        card = card.child(xlsx::render_xlsx_options(
            &dialog.xlsx,
            dialog.table_name.as_deref(),
            sheet_name_focused,
            dialog.exporting,
            tokens,
            move |action, window, cx| cb(ExportDialogAction::Xlsx(action), window, cx),
        ));
    } else if dialog.format == ExportFormat::SqlInsert {
        let target_table = match (&dialog.schema_name, &dialog.table_name) {
            (Some(s), Some(t)) if !s.is_empty() => format!("{s}.{t}"),
            (_, Some(t)) => t.clone(),
            _ => "exported_rows".to_string(),
        };
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(tokens.spacing_sm + 2.0))
                .py(px(tokens.spacing_xs + 2.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_surface)
                .border_1()
                .border_color(tokens.border_subtle)
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(format!(
                            "Dialect: {} · Target: {target_table}",
                            engine_label(dialog.engine)
                        )),
                ),
        );
    }

    // Output file path input
    let path_border = if path_focused {
        tokens.border_focus
    } else {
        tokens.border_default
    };
    let path_display = if dialog.output_path.is_empty() {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_sm))
            .text_color(tokens.text_muted)
            .child(format!("export.{}", dialog.format.extension()))
    } else {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_sm))
            .text_color(tokens.text_primary)
            .child(SharedString::from(dialog.output_path.clone()))
    };

    let mut path_box = div()
        .id("export-output-path-input")
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .h(px(32.0))
        .px(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(path_border)
        .child(path_display);

    if !dialog.exporting {
        path_box = path_box
            .cursor_text()
            .on_click(make_cb(ExportDialogAction::FocusPath));
    }

    card = card.child(
        div()
            .flex()
            .flex_col()
            .gap(px(tokens.spacing_xs))
            .child(
                div()
                    .font_family(tokens.font_sans.clone())
                    .text_size(px(tokens.text_xs))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.text_muted)
                    .child("OUTPUT FILE PATH"),
            )
            .child(path_box),
    );

    // Feedback area (progress / error / stats)
    if dialog.exporting {
        card = card.child(
            div().flex().flex_row().items_center().child(status_pill(
                format!("Streaming export… {} rows written", dialog.progress_rows),
                tokens.accent,
                tokens,
            )),
        );
    } else if let Some(ref err) = dialog.error {
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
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
    } else if let Some(stats) = dialog.last_stats {
        card = card.child(
            div().flex().flex_row().items_center().child(status_pill(
                format!(
                    "Exported {} rows ({})",
                    stats.rows_written,
                    format_byte_count(stats.bytes_written)
                ),
                tokens.success,
                tokens,
            )),
        );
    }

    // Footer buttons
    let can_export = !dialog.exporting
        && !dialog.output_path.trim().is_empty()
        && (dialog.format != ExportFormat::Xlsx || dialog.xlsx.is_valid());
    let export_btn = if can_export {
        button_base("export-btn-confirm", "Export", ButtonVariant::Primary, tokens)
            .on_click(make_cb(ExportDialogAction::ConfirmExport))
            .into_any_element()
    } else {
        disabled_modal_button("export-btn-confirm-disabled", "Export", tokens)
    };

    let cancel_btn = button_base("export-btn-cancel", "Cancel", ButtonVariant::Secondary, tokens)
        .on_click(make_cb(ExportDialogAction::Cancel));

    card = card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(tokens.spacing_sm))
            .pt(px(tokens.spacing_xs))
            .border_t_1()
            .border_color(transparent_black())
            .child(cancel_btn)
            .child(export_btn),
    );

    div()
        .id("export-modal-backdrop")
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
    use super::*;
    use db_core::export::export_pages_to_string;
    use db_core::storage::{ColumnData, ColumnMeta, ResultPage};
    use ui_kit::theme;

    #[test]
    fn dialog_state_for_query_result_with_and_without_table_hint() {
        let plain = ExportDialogState::for_query_result(DbEngine::Postgres, None);
        assert_eq!(plain.source, ExportSource::QueryResult);
        assert_eq!(plain.format, ExportFormat::Csv);
        assert!(plain.include_bom);
        assert_eq!(plain.output_path, "query_result.csv");
        assert_eq!(plain.schema_name, None);
        assert_eq!(plain.table_name, None);
        assert_eq!(plain.source_label(), "Query Result");

        let hinted = ExportDialogState::for_query_result(
            DbEngine::MySql,
            Some(("analytics".to_string(), "daily_orders".to_string())),
        );
        assert_eq!(hinted.source, ExportSource::QueryResult);
        assert_eq!(hinted.output_path, "daily_orders.csv");
        assert_eq!(hinted.schema_name.as_deref(), Some("analytics"));
        assert_eq!(hinted.table_name.as_deref(), Some("daily_orders"));
    }

    #[test]
    fn dialog_state_for_schema_table_sets_source_and_target() {
        let dialog = ExportDialogState::for_schema_table(DbEngine::Postgres, "public", "invoices");
        assert_eq!(
            dialog.source,
            ExportSource::Table {
                schema: "public".to_string(),
                table: "invoices".to_string(),
            }
        );
        assert_eq!(dialog.output_path, "invoices.csv");
        assert_eq!(dialog.schema_name.as_deref(), Some("public"));
        assert_eq!(dialog.table_name.as_deref(), Some("invoices"));
        assert_eq!(dialog.source_label(), "Table: public.invoices");

        let sqlite_dialog = ExportDialogState::for_schema_table(DbEngine::Sqlite, "", "events");
        assert_eq!(sqlite_dialog.schema_name, None);
        assert_eq!(sqlite_dialog.source_label(), "Table: events");
    }

    #[test]
    fn format_switching_swaps_known_extensions_and_respects_custom_names() {
        let mut dialog = ExportDialogState::for_schema_table(DbEngine::Postgres, "public", "users");
        assert_eq!(dialog.output_path, "users.csv");

        dialog.set_format(ExportFormat::Json);
        assert_eq!(dialog.format, ExportFormat::Json);
        assert_eq!(dialog.output_path, "users.json");

        dialog.set_format(ExportFormat::SqlInsert);
        assert_eq!(dialog.output_path, "users.sql");

        dialog.set_format(ExportFormat::Markdown);
        assert_eq!(dialog.output_path, "users.md");

        // Case-insensitive extension swap
        dialog.output_path = "C:\\exports\\REPORT.JSON".to_string();
        dialog.set_format(ExportFormat::Csv);
        assert_eq!(dialog.output_path, "C:\\exports\\REPORT.csv");

        // Non-export custom extension is preserved
        dialog.output_path = "C:\\exports\\dump.txt".to_string();
        dialog.set_format(ExportFormat::Json);
        assert_eq!(dialog.output_path, "C:\\exports\\dump.txt");
    }

    #[test]
    fn bom_toggle_and_to_export_options_behavior() {
        let mut dialog = ExportDialogState::for_schema_table(DbEngine::MySql, "shop", "orders");
        assert!(dialog.include_bom);
        let opts_csv = dialog.to_export_options();
        assert_eq!(opts_csv.format, ExportFormat::Csv);
        assert!(opts_csv.include_bom);
        assert_eq!(opts_csv.engine, DbEngine::MySql);
        assert_eq!(opts_csv.schema_name.as_deref(), Some("shop"));
        assert_eq!(opts_csv.table_name.as_deref(), Some("orders"));

        dialog.toggle_bom();
        assert!(!dialog.include_bom);
        assert!(!dialog.to_export_options().include_bom);

        // Switching to JSON suppresses BOM even when include_bom is true
        dialog.include_bom = true;
        dialog.set_format(ExportFormat::Json);
        let opts_json = dialog.to_export_options();
        assert_eq!(opts_json.format, ExportFormat::Json);
        assert!(!opts_json.include_bom);
    }

    #[test]
    fn engine_metadata_helpers_cover_all_mvp_engines() {
        assert_eq!(engine_label(DbEngine::Postgres), "PostgreSQL");
        assert_eq!(engine_label(DbEngine::MySql), "MySQL");
        assert_eq!(engine_label(DbEngine::Sqlite), "SQLite");

        assert_eq!(engine_short_badge(DbEngine::Postgres), "PG");
        assert_eq!(engine_short_badge(DbEngine::MySql), "MY");
        assert_eq!(engine_short_badge(DbEngine::Sqlite), "SL");

        assert_eq!(default_port_for_engine(DbEngine::Postgres), Some(5432));
        assert_eq!(default_port_for_engine(DbEngine::MySql), Some(3306));
        assert_eq!(default_port_for_engine(DbEngine::Sqlite), None);

        assert_eq!(default_username_for_engine(DbEngine::Postgres), "postgres");
        assert_eq!(default_username_for_engine(DbEngine::MySql), "root");
        assert_eq!(default_username_for_engine(DbEngine::Sqlite), "");

        assert_eq!(default_database_for_engine(DbEngine::Postgres), "postgres");
        assert_eq!(default_database_for_engine(DbEngine::MySql), "");
        assert_eq!(default_database_for_engine(DbEngine::Sqlite), "main");
    }

    #[test]
    fn headless_construction_of_export_modal_and_engine_switcher() {
        let tokens = theme();

        for fmt in ExportFormat::all() {
            let mut dialog =
                ExportDialogState::for_schema_table(DbEngine::Postgres, "public", "users");
            dialog.set_format(fmt);
            let _el = render_export_modal(&dialog, true, false, &tokens, |_, _, _| {});

            dialog.exporting = true;
            dialog.progress_rows = 1_500;
            let _busy = render_export_modal(&dialog, false, false, &tokens, |_, _, _| {});

            dialog.exporting = false;
            dialog.error = Some("disk full".to_string());
            let _err = render_export_modal(&dialog, false, false, &tokens, |_, _, _| {});

            dialog.error = None;
            dialog.last_stats = Some(ExportStats {
                rows_written: 1_500,
                bytes_written: 94_208,
            });
            let _done = render_export_modal(&dialog, false, false, &tokens, |_, _, _| {});
        }

        for engine in SUPPORTED_ENGINES {
            let _switcher = render_engine_switcher(engine, &tokens, |_, _, _| {});
        }
    }

    #[test]
    fn streaming_json_export_round_trips_cleanly_through_serde_json() {
        let cols = vec![
            ColumnMeta {
                name: "id".to_string(),
                type_name: "int8".to_string(),
                type_oid: 20,
            },
            ColumnMeta {
                name: "active".to_string(),
                type_name: "bool".to_string(),
                type_oid: 16,
            },
            ColumnMeta {
                name: "score".to_string(),
                type_name: "float8".to_string(),
                type_oid: 701,
            },
            ColumnMeta {
                name: "label".to_string(),
                type_name: "text".to_string(),
                type_oid: 25,
            },
            ColumnMeta {
                name: "raw".to_string(),
                type_name: "bytea".to_string(),
                type_oid: 17,
            },
        ];

        let mut p1_id = ColumnData::new_int64(1);
        p1_id.push_i64(Some(42));
        let mut p1_active = ColumnData::new_bool(1);
        p1_active.push_bool(Some(true));
        let mut p1_score = ColumnData::new_float64(1);
        p1_score.push_f64(Some(3.5));
        let mut p1_label = ColumnData::new_text(1);
        p1_label.push_text(Some("hello \"world\"\nline2"));
        let mut p1_raw = ColumnData::new_bytes(1);
        p1_raw.push_bytes(Some(&[0xAB, 0xCD]));

        let mut p2_id = ColumnData::new_int64(1);
        p2_id.push_i64(None);
        let mut p2_active = ColumnData::new_bool(1);
        p2_active.push_bool(Some(false));
        let mut p2_score = ColumnData::new_float64(1);
        p2_score.push_f64(None);
        let mut p2_label = ColumnData::new_text(1);
        p2_label.push_text(None);
        let mut p2_raw = ColumnData::new_bytes(1);
        p2_raw.push_bytes(None);

        let pages = vec![
            ResultPage {
                row_count: 1,
                columns: vec![p1_id, p1_active, p1_score, p1_label, p1_raw],
            },
            ResultPage {
                row_count: 1,
                columns: vec![p2_id, p2_active, p2_score, p2_label, p2_raw],
            },
        ];

        let mut dialog = ExportDialogState::for_query_result(DbEngine::Postgres, None);
        dialog.set_format(ExportFormat::Json);
        let json_text = export_pages_to_string(&cols, &pages, dialog.to_export_options()).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&json_text).expect("exported JSON must parse cleanly");
        let rows = parsed.as_array().expect("root must be a JSON array");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], serde_json::json!(42));
        assert_eq!(rows[0]["active"], serde_json::json!(true));
        assert_eq!(rows[0]["score"], serde_json::json!(3.5));
        assert_eq!(rows[0]["label"], serde_json::json!("hello \"world\"\nline2"));
        assert_eq!(rows[0]["raw"], serde_json::json!("abcd"));
        assert!(rows[1]["id"].is_null());
        assert_eq!(rows[1]["active"], serde_json::json!(false));
        assert!(rows[1]["score"].is_null());
        assert!(rows[1]["label"].is_null());
        assert!(rows[1]["raw"].is_null());
    }
}

#[cfg(test)]
mod xlsx_wiring_tests {
    use super::*;

    #[test]
    fn xlsx_format_swaps_extension_and_carries_options() {
        let mut dialog = ExportDialogState::for_schema_table(DbEngine::Postgres, "public", "users");
        dialog.set_format(ExportFormat::Xlsx);
        assert_eq!(dialog.output_path, "users.xlsx");
        dialog.xlsx.sheet_name = "Users".into();
        dialog.xlsx.typed_dates = false;
        let opts = dialog.to_export_options();
        assert_eq!(opts.format, ExportFormat::Xlsx);
        assert_eq!(opts.xlsx.sheet_name, "Users");
        assert!(!opts.xlsx.typed_dates);
        assert_eq!(opts.null_text, "");
        dialog.set_format(ExportFormat::Csv);
        assert_eq!(dialog.output_path, "users.csv");
    }
}
