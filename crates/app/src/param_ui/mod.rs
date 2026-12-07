//! Parameter execution form for `:name` binds and `${name}` substitution
//! (Phase 6, `B3`/`B4`).
//!
//! [`ParamFormState`] is pure (no GPUI, no I/O): it collects the distinct
//! `:name` value parameters and `${name}` identifier variables of the
//! statements about to run, pre-fills them from the tab's [`ParamMemory`],
//! renders a live preview of the final SQL and, on submit, produces a
//! [`ParamRun`]:
//!
//! * `${name}` is substituted with [`db_sql::substitute_identifiers`] using the
//!   profile's dialect (auto-quoted, `B3`); invalid identifiers (empty / NUL)
//!   are reported in the form and nothing runs.
//! * `:name` stays in the SQL and travels as `Vec<NamedParam>` to
//!   `DbSession::execute_query_with_params`, which binds it as a prepared
//!   statement parameter (`B4`). The literals in the preview are display-only.
//!
//! [`render_param_form`] draws the modal in the same Linear-dark style as the
//! export modal.

use std::collections::BTreeMap;
use std::rc::Rc;

use db_core::driver::{DbEngine, NamedParam, ParamValue};
use db_sql::{
    Dialect, SubstituteError, Token, TokenKind, distinct_params, is_unsafe_dml,
    substitute_identifiers, tokenize,
};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

use crate::editor_tab::PlannedStatement;

/// Values recorded in Query History for one run (`:name` -> value, `None` = NULL).
pub type HistoryParamValues = BTreeMap<String, Option<String>>;

/// Per-run settings taken from the bound connection profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamContext {
    /// Dialect used to quote `${name}` identifiers and preview literals.
    pub dialect: Dialect,
    /// Profile toggle "save parameter values in Query History" (default off).
    pub save_param_values: bool,
}

impl Default for ParamContext {
    fn default() -> Self {
        Self {
            dialect: Dialect::Postgres,
            save_param_values: false,
        }
    }
}

impl ParamContext {
    /// Context for a profile of `engine`.
    pub fn for_engine(engine: DbEngine, save_param_values: bool) -> Self {
        Self {
            dialect: dialect_for_engine(engine),
            save_param_values,
        }
    }
}

/// SQL dialect of a database engine.
pub fn dialect_for_engine(engine: DbEngine) -> Dialect {
    match engine {
        DbEngine::Postgres => Dialect::Postgres,
        DbEngine::MySql => Dialect::MySql,
        DbEngine::Sqlite => Dialect::Sqlite,
    }
}

/// `true` if `sql` contains a `:name` parameter or a `${name}` variable
/// outside strings, comments, dollar-quoted bodies and quoted identifiers.
pub fn sql_needs_params(sql: &str) -> bool {
    tokenize(sql)
        .iter()
        .any(|t| matches!(t.kind, TokenKind::Param | TokenKind::SubstVar))
}

/// Last values entered in the form, remembered per editor tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamMemory {
    values: BTreeMap<String, ParamValue>,
    idents: BTreeMap<String, String>,
}

impl ParamMemory {
    /// Last value of the `:name` parameter.
    pub fn value(&self, name: &str) -> Option<&ParamValue> {
        self.values.get(name)
    }

    /// Last value of the `${name}` identifier variable.
    pub fn ident(&self, name: &str) -> Option<&str> {
        self.idents.get(name).map(String::as_str)
    }

    /// `true` if nothing has been remembered yet.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.idents.is_empty()
    }
}

/// One `:name` value parameter row (value input + NULL toggle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueParamField {
    pub name: String,
    pub text: String,
    pub is_null: bool,
}

impl ValueParamField {
    /// The value that will be bound.
    pub fn value(&self) -> ParamValue {
        if self.is_null {
            ParamValue::Null
        } else {
            ParamValue::Text(self.text.clone())
        }
    }
}

/// One `${name}` identifier variable row (text input, never NULL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentVarField {
    pub name: String,
    pub text: String,
}

/// Address of an input in the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamFieldId {
    /// Index into [`ParamFormState::values`].
    Value(usize),
    /// Index into [`ParamFormState::idents`].
    Ident(usize),
}

/// Live preview of the final SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamPreview {
    /// Statements joined with `;\n`; `${name}` substituted and quoted, `:name`
    /// shown as dialect literals (display only — execution binds values).
    pub sql: String,
    /// Problems that block Run (invalid identifiers).
    pub errors: Vec<String>,
}

/// Everything needed to dispatch a parameterised run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamRun {
    /// Statements with `${name}` substituted; `is_unsafe_dml` recomputed on the
    /// substituted SQL so the `B2` guard still applies.
    pub statements: Vec<PlannedStatement>,
    /// `:name` bindings sent with every statement (drivers ignore extras).
    pub params: Vec<NamedParam>,
    /// Values to store in Query History; `Some` only when the profile toggle
    /// is on.
    pub history_values: Option<HistoryParamValues>,
}

/// Pure state of the parameter form modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamFormState {
    pub dialect: Dialect,
    pub statements: Vec<PlannedStatement>,
    pub values: Vec<ValueParamField>,
    pub idents: Vec<IdentVarField>,
    pub focused: Option<ParamFieldId>,
    pub save_param_values: bool,
    pub error: Option<String>,
}

impl ParamFormState {
    /// Build the form for `statements`, listing distinct `:name` and `${name}`
    /// in first-occurrence order and pre-filling them from `memory`.
    pub fn new(statements: Vec<PlannedStatement>, ctx: ParamContext, memory: &ParamMemory) -> Self {
        let mut value_names: Vec<String> = Vec::new();
        let mut ident_names: Vec<String> = Vec::new();
        for stmt in &statements {
            let tokens = tokenize(&stmt.sql);
            for name in distinct_params(&tokens) {
                if !value_names.contains(&name) {
                    value_names.push(name);
                }
            }
            for name in tokens.iter().filter_map(Token::subst_name) {
                if !ident_names.iter().any(|n| n == name) {
                    ident_names.push(name.to_string());
                }
            }
        }

        let values: Vec<ValueParamField> = value_names
            .into_iter()
            .map(|name| {
                let (text, is_null) = match memory.value(&name) {
                    Some(ParamValue::Text(t)) => (t.clone(), false),
                    Some(ParamValue::Null) => (String::new(), true),
                    None => (String::new(), false),
                };
                ValueParamField {
                    name,
                    text,
                    is_null,
                }
            })
            .collect();
        let idents: Vec<IdentVarField> = ident_names
            .into_iter()
            .map(|name| IdentVarField {
                text: memory.ident(&name).unwrap_or_default().to_string(),
                name,
            })
            .collect();

        let focused = if !idents.is_empty() {
            Some(ParamFieldId::Ident(0))
        } else if !values.is_empty() {
            Some(ParamFieldId::Value(0))
        } else {
            None
        };

        Self {
            dialect: ctx.dialect,
            statements,
            values,
            idents,
            focused,
            save_param_values: ctx.save_param_values,
            error: None,
        }
    }

    /// All inputs in visual order (identifiers first, then values).
    pub fn field_order(&self) -> Vec<ParamFieldId> {
        (0..self.idents.len())
            .map(ParamFieldId::Ident)
            .chain((0..self.values.len()).map(ParamFieldId::Value))
            .collect()
    }

    /// Focus `id` (ignored if out of range).
    pub fn focus(&mut self, id: ParamFieldId) {
        let valid = match id {
            ParamFieldId::Value(i) => i < self.values.len(),
            ParamFieldId::Ident(i) => i < self.idents.len(),
        };
        if valid {
            self.focused = Some(id);
        }
    }

    /// Move focus to the next input (wrapping); returns the new focus.
    pub fn focus_next(&mut self) -> Option<ParamFieldId> {
        let order = self.field_order();
        if order.is_empty() {
            return None;
        }
        let next = match self
            .focused
            .and_then(|f| order.iter().position(|o| *o == f))
        {
            Some(pos) => order[(pos + 1) % order.len()],
            None => order[0],
        };
        self.focused = Some(next);
        self.focused
    }

    /// Mutable text of input `id` for keyboard editing. Editing a value whose
    /// NULL toggle is on turns NULL off (the user is typing a value).
    pub fn field_text_mut(&mut self, id: ParamFieldId) -> Option<&mut String> {
        self.error = None;
        match id {
            ParamFieldId::Value(i) => self.values.get_mut(i).map(|f| {
                f.is_null = false;
                &mut f.text
            }),
            ParamFieldId::Ident(i) => self.idents.get_mut(i).map(|f| &mut f.text),
        }
    }

    /// Set the text of input `id`.
    pub fn set_text(&mut self, id: ParamFieldId, text: impl Into<String>) {
        if let Some(buf) = self.field_text_mut(id) {
            *buf = text.into();
        }
    }

    /// Flip the NULL toggle of value parameter `idx`.
    pub fn toggle_null(&mut self, idx: usize) {
        if let Some(f) = self.values.get_mut(idx) {
            f.is_null = !f.is_null;
            self.error = None;
        }
    }

    /// Flip the "save parameter values in Query History" toggle.
    pub fn toggle_save_param_values(&mut self) -> bool {
        self.save_param_values = !self.save_param_values;
        self.save_param_values
    }

    /// `:name` bindings in form order.
    pub fn named_params(&self) -> Vec<NamedParam> {
        self.values
            .iter()
            .map(|f| (f.name.clone(), f.value()))
            .collect()
    }

    /// `${name}` values keyed by name.
    pub fn ident_values(&self) -> BTreeMap<String, String> {
        self.idents
            .iter()
            .map(|f| (f.name.clone(), f.text.clone()))
            .collect()
    }

    /// Problems blocking Run: one message per invalid `${name}` value.
    pub fn validation_errors(&self) -> Vec<String> {
        self.idents
            .iter()
            .filter_map(|f| {
                if f.text.is_empty() {
                    Some(format!("${{{}}}: identifier is empty", f.name))
                } else if f.text.contains('\0') {
                    Some(format!(
                        "${{{}}}: identifier contains a NUL character",
                        f.name
                    ))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Statements with `${name}` substituted (`:name` still present).
    pub fn substituted_statements(&self) -> Result<Vec<PlannedStatement>, Vec<String>> {
        let errors = self.validation_errors();
        if !errors.is_empty() {
            return Err(errors);
        }
        let idents = self.ident_values();
        self.statements
            .iter()
            .map(|stmt| {
                let sql = substitute_identifiers(self.dialect, &stmt.sql, &idents)
                    .map_err(|e| vec![describe_subst_error(&e)])?;
                Ok(PlannedStatement {
                    is_unsafe_dml: is_unsafe_dml(&tokenize(&sql)),
                    sql,
                    ..stmt.clone()
                })
            })
            .collect()
    }

    /// Live preview of the final SQL with identifiers quoted and values shown
    /// as dialect literals. Invalid identifiers are left as `${name}`.
    pub fn preview(&self) -> ParamPreview {
        let errors = self.validation_errors();
        let mut idents = self.ident_values();
        idents.retain(|_, v| db_sql::is_valid_ident(v));
        let values: BTreeMap<String, ParamValue> = self
            .values
            .iter()
            .map(|f| (f.name.clone(), f.value()))
            .collect();

        let mut parts = Vec::with_capacity(self.statements.len());
        for stmt in &self.statements {
            let mut out = String::with_capacity(stmt.sql.len());
            for t in tokenize(&stmt.sql) {
                match t.kind {
                    TokenKind::SubstVar => {
                        let name = t.subst_name().unwrap_or_default();
                        match idents.get(name) {
                            Some(v) => out.push_str(
                                &db_sql::quote_ident(self.dialect, v).unwrap_or(t.text.clone()),
                            ),
                            None => out.push_str(&t.text),
                        }
                    }
                    TokenKind::Param => {
                        let name = t.param_name().unwrap_or_default();
                        match values.get(name) {
                            Some(v) => out.push_str(&preview_literal(self.dialect, v)),
                            None => out.push_str(&t.text),
                        }
                    }
                    _ => out.push_str(&t.text),
                }
            }
            parts.push(out);
        }
        ParamPreview {
            sql: parts.join(";\n"),
            errors,
        }
    }

    /// Validate and build the run. On failure stores the message in
    /// [`Self::error`] and returns `None` (nothing is executed).
    pub fn submit(&mut self) -> Option<ParamRun> {
        match self.substituted_statements() {
            Ok(statements) => {
                self.error = None;
                let params = self.named_params();
                let history_values = self.save_param_values.then(|| {
                    self.values
                        .iter()
                        .map(|f| {
                            let v = (!f.is_null).then(|| f.text.clone());
                            (f.name.clone(), v)
                        })
                        .collect()
                });
                Some(ParamRun {
                    statements,
                    params,
                    history_values,
                })
            }
            Err(errors) => {
                self.error = Some(errors.join("; "));
                None
            }
        }
    }

    /// Store the current inputs as the tab's last values.
    pub fn remember_into(&self, memory: &mut ParamMemory) {
        for f in &self.values {
            memory.values.insert(f.name.clone(), f.value());
        }
        for f in &self.idents {
            memory.idents.insert(f.name.clone(), f.text.clone());
        }
    }
}

fn describe_subst_error(err: &SubstituteError) -> String {
    match err {
        SubstituteError::Missing { name } => format!("${{{name}}}: no value"),
        SubstituteError::InvalidIdentifier { name, source } => format!("${{{name}}}: {source}"),
    }
}

/// Dialect string literal used in the PREVIEW only (`NULL` for NULL).
/// Postgres/SQLite double `'`; MySQL additionally escapes `\`.
pub fn preview_literal(dialect: Dialect, value: &ParamValue) -> String {
    match value {
        ParamValue::Null => "NULL".into(),
        ParamValue::Text(text) => {
            let mut out = String::with_capacity(text.len() + 2);
            out.push('\'');
            for c in text.chars() {
                match c {
                    '\'' => out.push_str("''"),
                    '\\' if dialect == Dialect::MySql => out.push_str("\\\\"),
                    _ => out.push(c),
                }
            }
            out.push('\'');
            out
        }
    }
}

/// Mouse actions emitted by [`render_param_form`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamFormAction {
    Focus(ParamFieldId),
    ToggleNull(usize),
    ToggleSaveParamValues,
    Run,
    Cancel,
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn section_label(text: &'static str, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(text)
}

fn checkbox(checked: bool, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(16.0))
        .h(px(16.0))
        .rounded(px(3.0))
        .border_1()
        .bg(if checked {
            tokens.accent
        } else {
            tokens.bg_input
        })
        .border_color(if checked {
            tokens.accent_hover
        } else {
            tokens.border_default
        })
        .font_family(tokens.font_mono.clone())
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(tokens.text_primary)
        .child(if checked { "✓" } else { "" })
}

/// Mouse-first GPUI modal listing `${name}` identifiers and `:name` values
/// (with NULL toggles), a live final-SQL preview, the Query History toggle
/// and Run/Cancel.
pub fn render_param_form(
    form: &ParamFormState,
    tokens: &ThemeTokens,
    on_action: impl Fn(ParamFormAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let make_cb = |action: ParamFormAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| cb(action, window, cx)
    };
    let subst_color = hsla(332.0 / 360.0, 0.80, 0.68, 1.0);

    let input_box = |id: ParamFieldId, text: &str, placeholder: &str, disabled: bool| {
        let focused = form.focused == Some(id);
        let element_id = match id {
            ParamFieldId::Value(i) => ("param-value-input", i),
            ParamFieldId::Ident(i) => ("param-ident-input", i),
        };
        let shown = if focused && !disabled {
            format!("{text}▏")
        } else {
            text.to_string()
        };
        let content = if disabled {
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_disabled)
                .child("NULL")
        } else if text.is_empty() && !focused {
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_muted)
                .child(SharedString::from(placeholder.to_string()))
        } else {
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_primary)
                .child(SharedString::from(shown))
        };
        div()
            .id(element_id)
            .flex()
            .flex_1()
            .flex_row()
            .items_center()
            .h(px(30.0))
            .px(px(tokens.spacing_sm + 2.0))
            .rounded(px(tokens.radius_sm))
            .bg(tokens.bg_input)
            .border_1()
            .border_color(if focused {
                tokens.border_focus
            } else {
                tokens.border_default
            })
            .cursor_text()
            .on_click(make_cb(ParamFormAction::Focus(id)))
            .child(content)
    };

    let name_chip = |label: String, color: Hsla| {
        div()
            .w(px(150.0))
            .overflow_hidden()
            .font_family(tokens.font_mono.clone())
            .text_size(px(tokens.text_sm))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .child(SharedString::from(label))
    };

    let mut fields = div()
        .id("param-form-fields")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .max_h(px(260.0))
        .overflow_y_scroll();

    if !form.idents.is_empty() {
        fields = fields.child(section_label("IDENTIFIERS  ${name}", tokens));
        for (i, f) in form.idents.iter().enumerate() {
            fields = fields.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .child(name_chip(format!("${{{}}}", f.name), subst_color))
                    .child(input_box(
                        ParamFieldId::Ident(i),
                        &f.text,
                        "table / column name",
                        false,
                    ))
                    // Same width as the NULL toggle so inputs line up.
                    .child(div().w(px(64.0))),
            );
        }
    }

    if !form.values.is_empty() {
        fields = fields.child(section_label("VALUES  :name", tokens));
        for (i, f) in form.values.iter().enumerate() {
            let hover_bg = tokens.bg_hover;
            let null_toggle = div()
                .id(("param-null-toggle", i))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .w(px(64.0))
                .px(px(4.0))
                .py(px(2.0))
                .rounded(px(tokens.radius_sm))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(make_cb(ParamFormAction::ToggleNull(i)))
                .child(checkbox(f.is_null, tokens))
                .child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_secondary)
                        .child("NULL"),
                );
            fields = fields.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .child(name_chip(format!(":{}", f.name), tokens.info))
                    .child(input_box(
                        ParamFieldId::Value(i),
                        &f.text,
                        "value",
                        f.is_null,
                    ))
                    .child(null_toggle),
            );
        }
    }

    let preview = form.preview();
    let preview_box = div()
        .id("param-form-preview")
        .flex()
        .flex_col()
        .max_h(px(160.0))
        .overflow_y_scroll()
        .p(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle)
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_sm))
        .text_color(tokens.text_primary)
        .child(SharedString::from(preview.sql.clone()));

    let hover_bg = tokens.bg_hover;
    let history_toggle = div()
        .id("param-save-history-toggle")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_sm + 2.0))
        .py(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_surface)
        .border_1()
        .border_color(tokens.border_subtle)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(make_cb(ParamFormAction::ToggleSaveParamValues))
        .child(checkbox(form.save_param_values, tokens))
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
                        .child("Save parameter values in Query History"),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child("Per connection · off by default"),
                ),
        );

    let mut card = div()
        .id("param-form-card")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w(px(600.0))
        .p(px(tokens.spacing_lg))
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
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(tokens.radius_sm))
                                .bg(with_alpha(tokens.info, 0.16))
                                .border_1()
                                .border_color(with_alpha(tokens.info, 0.40))
                                .font_family(tokens.font_mono.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.info)
                                .child("PARAMS"),
                        )
                        .child(
                            div()
                                .font_family(tokens.font_sans.clone())
                                .text_size(px(tokens.text_md))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child("Query Parameters"),
                        ),
                )
                .child(status_pill(
                    format!(
                        "{} statement(s) · {:?}",
                        form.statements.len(),
                        form.dialect
                    ),
                    tokens.text_secondary,
                    tokens,
                )),
        )
        .child(fields)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs))
                .child(section_label(
                    "PREVIEW (values bound as parameters)",
                    tokens,
                ))
                .child(preview_box),
        )
        .child(history_toggle);

    let blocking = form
        .error
        .clone()
        .or_else(|| (!preview.errors.is_empty()).then(|| preview.errors.join("; ")));
    if let Some(err) = blocking {
        card = card.child(
            div()
                .px(px(tokens.spacing_sm + 2.0))
                .py(px(tokens.spacing_xs + 2.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.danger, 0.12))
                .border_1()
                .border_color(with_alpha(tokens.danger, 0.40))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.danger)
                .child(SharedString::from(err)),
        );
    }

    card = card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(tokens.spacing_sm))
            .child(
                button_base(
                    "btn-param-cancel",
                    "Cancel",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(make_cb(ParamFormAction::Cancel)),
            )
            .child(
                button_base("btn-param-run", "Run", ButtonVariant::Primary, tokens)
                    .on_click(make_cb(ParamFormAction::Run)),
            ),
    );

    div()
        .id("param-form-backdrop")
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

    fn planned(sqls: &[&str]) -> Vec<PlannedStatement> {
        sqls.iter()
            .enumerate()
            .map(|(index, sql)| PlannedStatement {
                index,
                sql: (*sql).to_string(),
                start_byte: 0,
                end_byte: sql.len(),
                is_unsafe_dml: false,
            })
            .collect()
    }

    fn form(sqls: &[&str], dialect: Dialect) -> ParamFormState {
        ParamFormState::new(
            planned(sqls),
            ParamContext {
                dialect,
                save_param_values: false,
            },
            &ParamMemory::default(),
        )
    }

    #[test]
    fn detects_params_and_vars_but_not_casts_strings_or_comments() {
        assert!(sql_needs_params("SELECT :a"));
        assert!(sql_needs_params("SELECT * FROM ${t}"));
        assert!(!sql_needs_params(
            "SELECT x::int, ':a', '${t}' -- :c\n/* ${d} */"
        ));
        assert!(!sql_needs_params("SELECT $$ :a ${b} $$"));
    }

    #[test]
    fn lists_distinct_params_and_vars_in_first_occurrence_order() {
        let f = form(
            &[
                "SELECT :b, :a::int FROM ${t} WHERE x = :b",
                "SELECT :c, ':z', ${t}.${col}",
            ],
            Dialect::Postgres,
        );
        let names: Vec<&str> = f.values.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["b", "a", "c"]);
        let vars: Vec<&str> = f.idents.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(vars, vec!["t", "col"]);
        assert_eq!(f.focused, Some(ParamFieldId::Ident(0)));
        assert!(!f.save_param_values, "history toggle defaults to off");
    }

    #[test]
    fn null_toggle_and_typing() {
        let mut f = form(&["SELECT :a, :b"], Dialect::Postgres);
        f.set_text(ParamFieldId::Value(0), "1");
        f.toggle_null(1);
        assert_eq!(
            f.named_params(),
            vec![
                ("a".to_string(), ParamValue::Text("1".into())),
                ("b".to_string(), ParamValue::Null),
            ]
        );
        // Typing into a NULL field turns NULL off.
        f.field_text_mut(ParamFieldId::Value(1)).unwrap().push('x');
        assert_eq!(f.values[1].value(), ParamValue::Text("x".into()));
        // Empty text is an empty string, not NULL.
        let g = form(&["SELECT :a"], Dialect::Postgres);
        assert_eq!(g.named_params()[0].1, ParamValue::Text(String::new()));
    }

    #[test]
    fn preview_quotes_identifiers_and_shows_literals_per_dialect() {
        let mut f = form(
            &["SELECT * FROM ${t} WHERE a = :a AND b = :b AND c = :a::int -- :a"],
            Dialect::Postgres,
        );
        f.set_text(ParamFieldId::Ident(0), "My \"T\"");
        f.set_text(ParamFieldId::Value(0), "it's");
        f.toggle_null(1);
        let p = f.preview();
        assert!(p.errors.is_empty());
        assert_eq!(
            p.sql,
            "SELECT * FROM \"My \"\"T\"\"\" WHERE a = 'it''s' AND b = NULL AND c = 'it''s'::int -- :a"
        );

        let mut m = form(&["SELECT :a FROM ${t}", "SELECT 2"], Dialect::MySql);
        m.set_text(ParamFieldId::Ident(0), "a`b");
        m.set_text(ParamFieldId::Value(0), "x\\'y");
        assert_eq!(m.preview().sql, "SELECT 'x\\\\''y' FROM `a``b`;\nSELECT 2");
    }

    #[test]
    fn invalid_identifiers_block_submit() {
        let mut f = form(&["SELECT * FROM ${t}"], Dialect::Sqlite);
        assert_eq!(f.preview().errors.len(), 1);
        assert!(f.preview().sql.contains("${t}"));
        assert!(f.submit().is_none());
        assert!(f.error.as_deref().unwrap().contains("${t}"));

        f.set_text(ParamFieldId::Ident(0), "a\0b");
        assert!(f.submit().is_none());
        assert!(f.error.as_deref().unwrap().contains("NUL"));

        f.set_text(ParamFieldId::Ident(0), "users");
        let run = f.submit().unwrap();
        assert_eq!(run.statements[0].sql, "SELECT * FROM \"users\"");
        assert!(f.error.is_none());
    }

    #[test]
    fn submit_substitutes_rechecks_unsafe_dml_and_keeps_params() {
        let mut f = form(
            &["DELETE FROM ${t}", "UPDATE x SET a = :v WHERE id = :id"],
            Dialect::Postgres,
        );
        f.set_text(ParamFieldId::Ident(0), "logs");
        f.set_text(ParamFieldId::Value(0), "1");
        f.set_text(ParamFieldId::Value(1), "2");
        let run = f.submit().unwrap();
        assert_eq!(run.statements[0].sql, "DELETE FROM \"logs\"");
        assert!(run.statements[0].is_unsafe_dml);
        assert!(!run.statements[1].is_unsafe_dml);
        assert_eq!(run.statements[1].sql, "UPDATE x SET a = :v WHERE id = :id");
        assert_eq!(run.params.len(), 2);
        assert_eq!(run.history_values, None, "history off by default");
    }

    #[test]
    fn history_values_only_when_toggle_on() {
        let mut f = form(&["SELECT :a, :b"], Dialect::Postgres);
        f.set_text(ParamFieldId::Value(0), "1");
        f.toggle_null(1);
        assert!(f.toggle_save_param_values());
        let run = f.submit().unwrap();
        let hv = run.history_values.unwrap();
        assert_eq!(hv.get("a"), Some(&Some("1".to_string())));
        assert_eq!(hv.get("b"), Some(&None));
    }

    #[test]
    fn remembers_last_values_per_tab_memory() {
        let mut memory = ParamMemory::default();
        assert!(memory.is_empty());
        let mut f = form(&["SELECT :a, :b FROM ${t}"], Dialect::Postgres);
        f.set_text(ParamFieldId::Value(0), "42");
        f.toggle_null(1);
        f.set_text(ParamFieldId::Ident(0), "users");
        f.remember_into(&mut memory);

        let g = ParamFormState::new(
            planned(&["SELECT :b, :c FROM ${t}"]),
            ParamContext::default(),
            &memory,
        );
        assert_eq!(g.values[0].name, "b");
        assert!(g.values[0].is_null);
        assert_eq!(g.values[1].text, "");
        assert_eq!(g.idents[0].text, "users");
        assert_eq!(memory.value("a"), Some(&ParamValue::Text("42".into())));

        // Another tab's memory is independent.
        let other = ParamFormState::new(
            planned(&["SELECT :a"]),
            ParamContext::default(),
            &ParamMemory::default(),
        );
        assert_eq!(other.values[0].text, "");
    }

    #[test]
    fn focus_cycles_identifiers_then_values() {
        let mut f = form(&["SELECT :a, :b FROM ${t}"], Dialect::Postgres);
        assert_eq!(f.focused, Some(ParamFieldId::Ident(0)));
        assert_eq!(f.focus_next(), Some(ParamFieldId::Value(0)));
        assert_eq!(f.focus_next(), Some(ParamFieldId::Value(1)));
        assert_eq!(f.focus_next(), Some(ParamFieldId::Ident(0)));
        f.focus(ParamFieldId::Value(9));
        assert_eq!(f.focused, Some(ParamFieldId::Ident(0)));
    }

    #[test]
    fn dialect_mapping_and_literals() {
        assert_eq!(dialect_for_engine(DbEngine::MySql), Dialect::MySql);
        assert_eq!(
            ParamContext::for_engine(DbEngine::Sqlite, true),
            ParamContext {
                dialect: Dialect::Sqlite,
                save_param_values: true
            }
        );
        assert_eq!(
            preview_literal(Dialect::Postgres, &ParamValue::Null),
            "NULL"
        );
        assert_eq!(
            preview_literal(Dialect::Postgres, &ParamValue::Text("a\\b".into())),
            "'a\\b'"
        );
    }

    #[test]
    fn render_param_form_smoke() {
        let tokens = ThemeTokens::dark();
        let mut f = form(&["SELECT :a FROM ${t}"], Dialect::Postgres);
        let _ = render_param_form(&f, &tokens, |_, _, _| {});
        f.error = Some("bad".into());
        f.toggle_null(0);
        let _ = render_param_form(&f, &tokens, |_, _, _| {});
    }
}
