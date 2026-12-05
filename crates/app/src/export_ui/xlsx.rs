//! XLSX-specific options for the export dialog (Phase 8).
//!
//! Pure [`XlsxDialogState`] plus a [`render_xlsx_options`] section that the export modal
//! embeds when the XLSX format is selected. The state converts into
//! [`db_core::export::xlsx::XlsxOptions`] and patches the shared [`ExportOptions`]
//! (`include_headers`), leaving everything else to the existing dialog.

use std::rc::Rc;

use db_core::export::ExportOptions;
use db_core::export::xlsx::{
    EXCEL_MAX_SHEET_NAME_CHARS, SheetNameError, XlsxOptions, sanitize_sheet_name,
    validate_sheet_name,
};
use gpui::{
    AnyElement, App, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::ThemeTokens;

/// Fallback sheet name used by the exporter when neither a sheet name nor a table name
/// is available (rollover continues with `Sheet2`, `Sheet3`, …).
pub const DEFAULT_SHEET_NAME: &str = "Sheet1";

/// Dialog state for the XLSX options section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XlsxDialogState {
    /// User-typed sheet name; empty means "derive from the table name".
    pub sheet_name: String,
    pub include_headers: bool,
    pub typed_dates: bool,
    pub freeze_header: bool,
    pub autofilter: bool,
}

impl Default for XlsxDialogState {
    fn default() -> Self {
        let defaults = XlsxOptions::default();
        Self {
            sheet_name: String::new(),
            include_headers: true,
            typed_dates: defaults.typed_dates,
            freeze_header: defaults.freeze_header,
            autofilter: defaults.autofilter,
        }
    }
}

/// Mouse-first actions emitted by [`render_xlsx_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum XlsxOptionsAction {
    /// The sheet-name field was clicked; the host should route keyboard input to it
    /// via [`XlsxDialogState::insert_sheet_name_text`] / [`XlsxDialogState::backspace_sheet_name`].
    FocusSheetName,
    ToggleHeaderRow,
    ToggleTypedDates,
    ToggleFreezeHeader,
    ToggleAutofilter,
}

impl XlsxDialogState {
    /// Apply a toggle action. Returns `false` for actions the host must handle itself
    /// (currently only [`XlsxOptionsAction::FocusSheetName`]).
    pub fn apply(&mut self, action: XlsxOptionsAction) -> bool {
        match action {
            XlsxOptionsAction::FocusSheetName => return false,
            XlsxOptionsAction::ToggleHeaderRow => self.include_headers = !self.include_headers,
            XlsxOptionsAction::ToggleTypedDates => self.typed_dates = !self.typed_dates,
            XlsxOptionsAction::ToggleFreezeHeader => {
                if self.include_headers {
                    self.freeze_header = !self.freeze_header;
                }
            }
            XlsxOptionsAction::ToggleAutofilter => {
                if self.include_headers {
                    self.autofilter = !self.autofilter;
                }
            }
        }
        true
    }

    /// Append typed text to the sheet name. Control characters are dropped and the name is
    /// capped at Excel's 31-character limit; forbidden characters (`[]:*?/\`) are kept so
    /// the inline validation message can explain them.
    pub fn insert_sheet_name_text(&mut self, text: &str) {
        let room = EXCEL_MAX_SHEET_NAME_CHARS.saturating_sub(self.sheet_name.chars().count());
        let accepted: String = text
            .chars()
            .filter(|c| !c.is_control())
            .take(room)
            .collect();
        self.sheet_name.push_str(&accepted);
    }

    /// Delete the last character of the sheet name.
    pub fn backspace_sheet_name(&mut self) {
        self.sheet_name.pop();
    }

    /// Validation error for a non-empty typed sheet name (empty is valid: derived name).
    pub fn sheet_name_error(&self) -> Option<SheetNameError> {
        let trimmed = self.sheet_name.trim();
        if trimmed.is_empty() {
            None
        } else {
            validate_sheet_name(trimmed).err()
        }
    }

    /// `true` when the options can be exported as-is.
    pub fn is_valid(&self) -> bool {
        self.sheet_name_error().is_none()
    }

    /// Sheet name the exporter will use for the first sheet (shown as placeholder).
    pub fn effective_sheet_name(&self, table_name: Option<&str>) -> String {
        let trimmed = self.sheet_name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        table_name
            .map(|t| sanitize_sheet_name(t, ""))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SHEET_NAME.to_string())
    }

    /// Convert the dialog state into [`XlsxOptions`] for `XlsxExporter`.
    pub fn to_xlsx_options(&self) -> Result<XlsxOptions, SheetNameError> {
        if let Some(err) = self.sheet_name_error() {
            return Err(err);
        }
        Ok(XlsxOptions {
            sheet_name: self.sheet_name.trim().to_string(),
            typed_dates: self.typed_dates,
            freeze_header: self.include_headers && self.freeze_header,
            autofilter: self.include_headers && self.autofilter,
            ..XlsxOptions::default()
        })
    }

    /// Copy the options that live in the shared [`ExportOptions`] (`include_headers`).
    /// XLSX writes NULL as a blank cell by default, so `null_text` is left untouched.
    pub fn apply_to_export_options(&self, options: &mut ExportOptions) {
        options.include_headers = self.include_headers;
    }
}

fn section_label(text: &'static str, tokens: &ThemeTokens) -> Div {
    div()
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(text)
}

fn toggle_row(
    id: (&'static str, usize),
    label: &'static str,
    hint: &'static str,
    checked: bool,
    enabled: bool,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let (fill, border) = match (checked, enabled) {
        (true, true) => (tokens.accent, tokens.accent_hover),
        (true, false) => (tokens.text_disabled, tokens.border_subtle),
        (false, _) => (tokens.bg_input, tokens.border_default),
    };
    let label_color = if enabled {
        tokens.text_primary
    } else {
        tokens.text_disabled
    };
    let check_box = div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .w(px(16.0))
        .h(px(16.0))
        .rounded(px(3.0))
        .border_1()
        .bg(fill)
        .border_color(border)
        .font_family(tokens.font_mono.clone())
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(tokens.text_primary)
        .child(if checked { "✓" } else { "" });

    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .px(px(tokens.spacing_sm + 2.0))
        .py(px(tokens.spacing_xs + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_surface)
        .border_1()
        .border_color(tokens.border_subtle)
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
                        .text_color(label_color)
                        .child(label),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(hint),
                ),
        )
}

/// XLSX options section (sheet name field + toggles) embedded in the export modal when
/// the XLSX format is selected. `table_name` feeds the sheet-name placeholder; while
/// `exporting` every control is inert.
pub fn render_xlsx_options(
    state: &XlsxDialogState,
    table_name: Option<&str>,
    sheet_name_focused: bool,
    exporting: bool,
    tokens: &ThemeTokens,
    on_action: impl Fn(XlsxOptionsAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let make_cb = |action: XlsxOptionsAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| cb(action, window, cx)
    };
    let hover_bg = tokens.bg_hover;
    let error = state.sheet_name_error();

    // Sheet name field
    let border = if error.is_some() {
        tokens.danger
    } else if sheet_name_focused {
        tokens.border_focus
    } else {
        tokens.border_default
    };
    let field_text = if state.sheet_name.is_empty() {
        div()
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_sm))
            .text_color(tokens.text_muted)
            .child(SharedString::from(state.effective_sheet_name(table_name)))
    } else {
        div()
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_sm))
            .text_color(tokens.text_primary)
            .child(SharedString::from(state.sheet_name.clone()))
    };
    let counter = div()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_muted)
        .child(format!(
            "{}/{EXCEL_MAX_SHEET_NAME_CHARS}",
            state.sheet_name.chars().count()
        ));
    let mut field = div()
        .id("xlsx-sheet-name-input")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(32.0))
        .px(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(border)
        .child(field_text)
        .child(counter);
    if !exporting {
        field = field
            .cursor_text()
            .on_click(make_cb(XlsxOptionsAction::FocusSheetName));
    }

    let mut sheet_group = div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_xs))
        .child(section_label("SHEET NAME", tokens))
        .child(field);
    if let Some(err) = error {
        sheet_group = sheet_group.child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.danger)
                .child(SharedString::from(err.to_string())),
        );
    }

    // Toggles
    let toggles: [(XlsxOptionsAction, &'static str, &'static str, bool, bool); 4] = [
        (
            XlsxOptionsAction::ToggleHeaderRow,
            "Header row",
            "Bold column names in the first row of every sheet",
            state.include_headers,
            true,
        ),
        (
            XlsxOptionsAction::ToggleFreezeHeader,
            "Freeze header",
            "Keep the header row visible while scrolling",
            state.include_headers && state.freeze_header,
            state.include_headers,
        ),
        (
            XlsxOptionsAction::ToggleAutofilter,
            "Autofilter",
            "Add filter drop-downs to the header row",
            state.include_headers && state.autofilter,
            state.include_headers,
        ),
        (
            XlsxOptionsAction::ToggleTypedDates,
            "Typed dates",
            "Write dates and timestamps as Excel dates (off: ISO text)",
            state.typed_dates,
            true,
        ),
    ];
    let mut toggle_list = div().flex().flex_col().gap(px(tokens.spacing_xs));
    for (idx, (action, label, hint, checked, enabled)) in toggles.into_iter().enumerate() {
        let mut row = toggle_row(("xlsx-toggle", idx), label, hint, checked, enabled, tokens);
        if enabled && !exporting {
            row = row
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(make_cb(action));
        }
        toggle_list = toggle_list.child(row);
    }

    div()
        .id("xlsx-options-section")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .child(sheet_group)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs))
                .child(section_label("XLSX OPTIONS", tokens))
                .child(toggle_list),
        )
        .child(
            div()
                .px(px(tokens.spacing_sm + 2.0))
                .py(px(tokens.spacing_xs))
                .rounded(px(tokens.radius_sm))
                .bg(hsla(0.0, 0.0, 1.0, 0.03))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(
                    "Over 1,048,575 rows continue on Sheet2, Sheet3… · NULL → empty cell · \
                     cells over 32,767 chars are truncated",
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::driver::DbEngine;
    use db_core::export::ExportFormat;
    use ui_kit::theme;

    #[test]
    fn xlsx_dialog_defaults_match_exporter_defaults() {
        let state = XlsxDialogState::default();
        assert!(state.include_headers && state.typed_dates);
        assert!(state.freeze_header && state.autofilter);
        assert!(state.is_valid());
        let opts = state.to_xlsx_options().unwrap();
        assert_eq!(opts, XlsxOptions::default());
    }

    #[test]
    fn xlsx_dialog_toggles_and_header_dependency() {
        let mut s = XlsxDialogState::default();
        assert!(!s.apply(XlsxOptionsAction::FocusSheetName));
        assert!(s.apply(XlsxOptionsAction::ToggleTypedDates));
        assert!(!s.typed_dates);
        s.apply(XlsxOptionsAction::ToggleAutofilter);
        assert!(!s.autofilter);
        s.apply(XlsxOptionsAction::ToggleAutofilter);
        assert!(s.autofilter);

        // Without a header row, freeze/autofilter are forced off and inert.
        s.apply(XlsxOptionsAction::ToggleHeaderRow);
        assert!(!s.include_headers);
        s.apply(XlsxOptionsAction::ToggleFreezeHeader);
        assert!(s.freeze_header, "toggle ignored while headers are off");
        let opts = s.to_xlsx_options().unwrap();
        assert!(!opts.freeze_header && !opts.autofilter && !opts.typed_dates);

        let mut export = ExportOptions::for_format(ExportFormat::Csv, DbEngine::MySql);
        s.apply_to_export_options(&mut export);
        assert!(!export.include_headers);
        s.apply(XlsxOptionsAction::ToggleHeaderRow);
        s.apply_to_export_options(&mut export);
        assert!(export.include_headers);
        assert!(s.to_xlsx_options().unwrap().freeze_header);
    }

    #[test]
    fn xlsx_dialog_sheet_name_editing_and_validation() {
        let mut s = XlsxDialogState::default();
        assert_eq!(s.effective_sheet_name(None), DEFAULT_SHEET_NAME);
        assert_eq!(s.effective_sheet_name(Some("orders")), "orders");
        assert_eq!(s.effective_sheet_name(Some("a/b")), "a_b");

        s.insert_sheet_name_text("Q1\u{7} report\n");
        assert_eq!(s.sheet_name, "Q1 report");
        assert_eq!(s.effective_sheet_name(Some("orders")), "Q1 report");
        assert_eq!(s.to_xlsx_options().unwrap().sheet_name, "Q1 report");

        s.insert_sheet_name_text(&"x".repeat(50));
        assert_eq!(s.sheet_name.chars().count(), EXCEL_MAX_SHEET_NAME_CHARS);
        s.backspace_sheet_name();
        assert_eq!(s.sheet_name.chars().count(), EXCEL_MAX_SHEET_NAME_CHARS - 1);

        s.sheet_name = "bad:name".to_string();
        assert_eq!(
            s.sheet_name_error(),
            Some(SheetNameError::ForbiddenChar(':'))
        );
        assert!(!s.is_valid());
        assert!(s.to_xlsx_options().is_err());

        s.sheet_name = "  ".to_string();
        assert!(s.is_valid());
        assert_eq!(s.to_xlsx_options().unwrap().sheet_name, "");

        s.sheet_name = "history".to_string();
        assert_eq!(s.sheet_name_error(), Some(SheetNameError::Reserved));
    }

    #[test]
    fn xlsx_headless_construction_of_options_section() {
        let tokens = theme();
        let mut s = XlsxDialogState::default();
        let _el = render_xlsx_options(&s, Some("orders"), false, false, &tokens, |_, _, _| {});
        let _busy = render_xlsx_options(&s, None, true, true, &tokens, |_, _, _| {});
        s.sheet_name = "bad?".to_string();
        s.include_headers = false;
        let _err = render_xlsx_options(&s, None, true, false, &tokens, |_, _, _| {});
    }
}
