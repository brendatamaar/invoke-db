//! Contextual SQL autocomplete popup state and mouse-first GPUI renderer.
//!
//! Consumes the editor's incremental `LineCache` token stream (`editor.merged_tokens()`)
//! and an in-memory [`SchemaCatalog`] — zero network I/O during typing.

use std::ops::Range;
use std::rc::Rc;

use db_sql::{CompletionItem, CompletionKind, SchemaCatalog, Token, TokenKind, complete_tokens};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{CompletionKey, SqlEditorState, TextStyleExt, ThemeTokens, menu_card};

use gpui::prelude::FluentBuilder as _;

/// Maximum number of suggestions rendered in the autocomplete popup.
pub const MAX_POPUP_ITEMS: usize = 50;

/// Live state of the contextual SQL autocomplete popup for one editor tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutocompletePopupState {
    pub open: bool,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
    pub replace_range: Range<usize>,
    pub trigger_cursor: usize,
}

impl AutocompletePopupState {
    /// Create a closed autocomplete popup state.
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` when the popup is visible and has at least one suggestion.
    pub fn is_open(&self) -> bool {
        self.open && !self.items.is_empty()
    }

    /// Currently highlighted suggestion, if the popup is open.
    pub fn selected_item(&self) -> Option<&CompletionItem> {
        if !self.open {
            return None;
        }
        self.items.get(self.selected)
    }

    /// Refresh completion items from the editor's cached tokens and an in-memory catalog.
    ///
    /// - Reuses `editor.merged_tokens()` (no full re-lexing, zero network I/O).
    /// - Auto-opens when typing an identifier prefix or immediately after `.`.
    /// - Opens unconditionally when `explicit == true` (e.g. `Ctrl+Space`), provided
    ///   at least one suggestion matches.
    /// - Closes cleanly whenever no items match.
    pub fn refresh(
        &mut self,
        editor: &SqlEditorState,
        catalog: &dyn SchemaCatalog,
        explicit: bool,
    ) {
        let cursor_byte = editor.cursor_byte();
        self.trigger_cursor = cursor_byte;

        if !explicit && !editor.selection_range().is_empty() {
            self.dismiss();
            return;
        }

        let tokens = editor.merged_tokens();
        let (replace_range, has_prefix, after_dot) = analyze_cursor(&tokens, cursor_byte);

        if !explicit && !has_prefix && !after_dot {
            self.dismiss();
            return;
        }

        let mut items = complete_tokens(&tokens, cursor_byte, catalog);
        items.truncate(MAX_POPUP_ITEMS);

        if items.is_empty() {
            self.dismiss();
            return;
        }

        self.open = true;
        self.items = items;
        self.selected = 0;
        self.replace_range = replace_range;
    }

    /// Move selection to the next item (wrapping around).
    pub fn select_next(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
    }

    /// Move selection to the previous item (wrapping around).
    pub fn select_prev(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Close the popup and clear its suggestions.
    pub fn dismiss(&mut self) {
        self.open = false;
        self.items.clear();
        self.selected = 0;
    }

    /// Accept the currently selected suggestion into `editor`.
    pub fn accept_selected(&mut self, editor: &mut SqlEditorState) -> bool {
        self.accept_index(self.selected, editor)
    }

    /// Route a key from the editor. `true` means the popup used it; `false`
    /// leaves it to the editor.
    ///
    /// Enter and Tab both apply the suggestion (plus a trailing space) and stay
    /// on the line, even when the word is already typed in full.
    pub fn handle_key(&mut self, key: CompletionKey, editor: &mut SqlEditorState) -> bool {
        if !self.is_open() {
            return false;
        }
        match key {
            CompletionKey::Previous => self.select_prev(),
            CompletionKey::Next => self.select_next(),
            CompletionKey::Escape => self.dismiss(),
            CompletionKey::Enter | CompletionKey::Tab => return self.accept_selected(editor),
        }
        true
    }

    /// Accept the suggestion at `index` into `editor`, replacing `replace_range`.
    pub fn accept_index(&mut self, index: usize, editor: &mut SqlEditorState) -> bool {
        if !self.open || index >= self.items.len() {
            return false;
        }
        let item = &self.items[index];
        let mut insert = item.label.clone();
        let range = self.replace_range.clone();
        // A schema is followed by `.`; otherwise add a space unless the text
        // after the cursor already separates the next token.
        let next = editor
            .text()
            .get(range.end..)
            .and_then(|s| s.chars().next());
        if item.kind == CompletionKind::Schema {
            // Continue as `schema.` so the schema's tables come next.
            if next != Some('.') {
                insert.push('.');
            }
        } else if next.is_none_or(|c| !(c.is_whitespace() || ",);.(".contains(c))) {
            insert.push(' ');
        }
        editor.replace_byte_range(range, &insert);
        self.dismiss();
        true
    }
}

/// The identifier before the `.` that precedes the word being typed at
/// `cursor` (`crm` in `FROM crm.pen|` or `FROM crm.|`), used to find a schema
/// whose tables must be loaded.
pub fn qualifier_at(text: &str, cursor: usize) -> Option<String> {
    let is_ident = |c: &char| c.is_alphanumeric() || *c == '_' || *c == '$';
    let head = text.get(..cursor)?;
    let word_len: usize = head
        .chars()
        .rev()
        .take_while(is_ident)
        .map(char::len_utf8)
        .sum();
    let head = head[..head.len() - word_len].strip_suffix('.')?;
    let name: String = head
        .chars()
        .rev()
        .take_while(is_ident)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Inspect the merged token stream at `cursor_byte` to determine:
/// - `replace_range`: byte span of the partial identifier immediately before the cursor
/// - `has_prefix`: whether the cursor sits on a non-empty identifier/keyword prefix
/// - `after_dot`: whether the cursor sits immediately after a `.` token
fn analyze_cursor(tokens: &[Token], cursor_byte: usize) -> (Range<usize>, bool, bool) {
    let mut replace_range = cursor_byte..cursor_byte;
    let mut has_prefix = false;

    if let Some(tok) = tokens
        .iter()
        .find(|t| t.start < cursor_byte && cursor_byte <= t.end)
        && matches!(tok.kind, TokenKind::Ident | TokenKind::Keyword)
    {
        replace_range = tok.start..cursor_byte;
        has_prefix = true;
    }

    let after_dot = tokens
        .iter()
        .rfind(|t| t.end <= replace_range.start)
        .is_some_and(|t| t.kind == TokenKind::Dot && t.end == replace_range.start);

    (replace_range, has_prefix, after_dot)
}

/// Short badge text for a [`CompletionKind`].
pub const fn completion_kind_badge(kind: CompletionKind) -> &'static str {
    match kind {
        CompletionKind::Table => "TBL",
        CompletionKind::Column => "COL",
        CompletionKind::Schema => "SCH",
        CompletionKind::Keyword => "KW",
    }
}

/// Semantic accent color for a [`CompletionKind`].
pub fn completion_kind_color(kind: CompletionKind, tokens: &ThemeTokens) -> Hsla {
    match kind {
        CompletionKind::Table => tokens.badge_table,
        CompletionKind::Column => tokens.badge_column,
        CompletionKind::Schema => tokens.badge_schema,
        CompletionKind::Keyword => tokens.accent,
    }
}

/// Autocomplete popover size: the card width, the list height before it
/// scrolls, and the kind badge column.
const POPUP_WIDTH: f32 = 360.0;
const POPUP_LIST_MAX_HEIGHT: f32 = 260.0;
const KIND_BADGE_WIDTH: f32 = 30.0;
/// Widest the right-hand detail (`type · table`, schema) may grow.
const DETAIL_MAX_WIDTH: f32 = 170.0;

/// Mouse-first GPUI renderer for the contextual autocomplete popup.
///
/// Clicking any suggestion invokes `on_accept(index, window, cx)`.
pub fn render_autocomplete_popup(
    state: &AutocompletePopupState,
    tokens: &ThemeTokens,
    scroll: &ScrollHandle,
    on_accept: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> AnyElement {
    if !state.is_open() {
        return div().into_any_element();
    }

    let on_accept = Rc::new(on_accept);
    let mut list = div()
        .id("autocomplete-popup-list")
        .flex()
        .flex_col()
        .max_h(px(POPUP_LIST_MAX_HEIGHT))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .p(px(tokens.spacing_xs));

    for (index, item) in state.items.iter().enumerate() {
        let is_selected = index == state.selected;
        let badge_label = completion_kind_badge(item.kind);
        let badge_color = completion_kind_color(item.kind, tokens);
        let hover_bg = tokens.bg_hover;
        let on_accept_row = Rc::clone(&on_accept);

        let mut row = div()
            .id(("autocomplete-item", index))
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(tokens.spacing_sm))
            .h(px(tokens.row_height))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_md))
            .when(is_selected, |d| d.bg(hover_bg))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev, window, cx| {
                on_accept_row(index, window, cx);
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .w(px(KIND_BADGE_WIDTH))
                            .h(px(::tokens::ROW_DIFF - tokens.spacing_xs))
                            .rounded(px(tokens.radius_sm))
                            .bg(tokens.bg_app)
                            .border_1()
                            .border_color(tokens.line)
                            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(badge_color)
                            .child(badge_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_style(&::tokens::TEXT_CODE, tokens)
                            .when(is_selected, |d| d.font_weight(FontWeight::MEDIUM))
                            .text_color(tokens.ink)
                            .child(SharedString::from(if item.kind == CompletionKind::Schema {
                                format!("{}.", item.label)
                            } else {
                                item.label.clone()
                            })),
                    ),
            );

        if let Some(ref detail) = item.detail {
            row = row.child(
                // The name keeps priority: a long detail is clipped, never the label.
                div()
                    .min_w_0()
                    .max_w(px(DETAIL_MAX_WIDTH))
                    .truncate()
                    .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                    .text_color(tokens.ink_faint)
                    .child(SharedString::from(detail.clone())),
            );
        }

        list = list.child(row);
    }

    menu_card(tokens)
        .id("autocomplete-popup")
        .occlude()
        .p_0()
        .w(px(POPUP_WIDTH))
        .overflow_hidden()
        .child(list)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens.spacing_sm))
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .border_t_1()
                .border_color(tokens.line)
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_faint)
                .child(format!("{} suggestion(s)", state.items.len()))
                .child("↑↓ select · Enter/Tab accept · Esc close"),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use db_core::schema::{ColumnInfo, ObjectKind, SchemaCache, TableInfo, TablePrivileges};
    use ui_kit::theme;

    use super::*;
    use crate::editor_tab::catalog::SchemaCacheCatalog;

    fn sample_catalog() -> SchemaCacheCatalog {
        let mut cache = SchemaCache::new();
        cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "users".into(),
            kind: ObjectKind::Table,
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: true,
                    ordinal: 1,
                    privileges: None,
                },
                ColumnInfo {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 2,
                    privileges: None,
                },
                ColumnInfo {
                    name: "email_verified".into(),
                    data_type: "boolean".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 3,
                    privileges: None,
                },
            ],
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        });
        cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "user_sessions".into(),
            kind: ObjectKind::Table,
            columns: vec![ColumnInfo {
                name: "token".into(),
                data_type: "text".into(),
                nullable: false,
                default_expr: None,
                is_primary_key: true,
                ordinal: 1,
                privileges: None,
            }],
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        });
        SchemaCacheCatalog::from_schema_cache(&cache)
    }

    #[test]
    fn auto_opens_on_prefix_and_accepts_into_editor() {
        let catalog = sample_catalog();
        let mut editor = SqlEditorState::new_headless("SELECT * FROM use");
        editor.set_cursor_byte(editor.len_bytes(), false);

        let mut popup = AutocompletePopupState::new();
        popup.refresh(&editor, &catalog, false);

        assert!(popup.is_open());
        assert_eq!(popup.replace_range, 14..17);
        let labels: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["user_sessions", "users"]);

        // Navigate down to `users` and accept it.
        popup.select_next();
        assert_eq!(popup.selected, 1);
        assert!(popup.accept_selected(&mut editor));

        assert!(!popup.is_open());
        assert_eq!(editor.text(), "SELECT * FROM users ");
        assert_eq!(editor.cursor_byte(), "SELECT * FROM users ".len());
    }

    #[test]
    fn auto_opens_after_dot_for_alias_columns_and_replaces_prefix() {
        let catalog = sample_catalog();
        let sql = "SELECT u. FROM users u";
        let dot_end = sql.find("u.").unwrap() + 2;
        let mut editor = SqlEditorState::new_headless(sql);
        editor.set_cursor_byte(dot_end, false);

        let mut popup = AutocompletePopupState::new();
        popup.refresh(&editor, &catalog, false);
        assert!(popup.is_open());
        assert_eq!(popup.replace_range, dot_end..dot_end);
        assert_eq!(popup.items.len(), 3);

        // Now type `em` after the dot and accept `email_verified`.
        editor.insert_text("em");
        popup.refresh(&editor, &catalog, false);
        assert!(popup.is_open());
        assert_eq!(popup.replace_range, dot_end..(dot_end + 2));
        let labels: Vec<&str> = popup.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["email", "email_verified"]);

        assert!(popup.accept_index(1, &mut editor));
        assert_eq!(editor.text(), "SELECT u.email_verified FROM users u");
    }

    #[test]
    fn explicit_trigger_opens_after_whitespace_and_caps_at_max_items() {
        let mut cache = SchemaCache::new();
        cache.upsert_tables_batch((0..120).map(|i| TableInfo {
            schema: "public".into(),
            name: format!("t_{i:03}"),
            kind: ObjectKind::Table,
            columns: Vec::new(),
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        }));
        let catalog = SchemaCacheCatalog::from_schema_cache(&cache);

        let mut editor = SqlEditorState::new_headless("SELECT * FROM ");
        editor.set_cursor_byte(editor.len_bytes(), false);

        let mut popup = AutocompletePopupState::new();
        // Implicit refresh after whitespace stays closed.
        popup.refresh(&editor, &catalog, false);
        assert!(!popup.is_open());

        // Explicit Ctrl+Space opens and caps at MAX_POPUP_ITEMS.
        popup.refresh(&editor, &catalog, true);
        assert!(popup.is_open());
        assert_eq!(popup.items.len(), MAX_POPUP_ITEMS);
        assert_eq!(popup.replace_range, editor.len_bytes()..editor.len_bytes());

        // Wrap-around selection navigation works cleanly.
        popup.select_prev();
        assert_eq!(popup.selected, MAX_POPUP_ITEMS - 1);
        popup.select_next();
        assert_eq!(popup.selected, 0);

        // Headless popup construction succeeds without panicking.
        let tokens = theme();
        let _el = render_autocomplete_popup(&popup, &tokens, &ScrollHandle::new(), |_, _, _| {});
    }

    fn open_popup(sql: &str) -> (AutocompletePopupState, SqlEditorState) {
        let mut editor = SqlEditorState::new_headless(sql);
        editor.set_cursor_byte(editor.len_bytes(), false);
        let mut popup = AutocompletePopupState::new();
        popup.refresh(&editor, &sample_catalog(), false);
        assert!(popup.is_open(), "{sql}");
        (popup, editor)
    }

    #[test]
    fn keys_navigate_accept_and_close_the_popup() {
        let (mut popup, mut editor) = open_popup("SELECT * FROM use");
        assert!(popup.handle_key(CompletionKey::Next, &mut editor));
        assert_eq!(popup.selected, 1);
        assert!(popup.handle_key(CompletionKey::Previous, &mut editor));
        assert_eq!(popup.selected, 0);
        assert!(popup.handle_key(CompletionKey::Next, &mut editor));
        assert!(popup.handle_key(CompletionKey::Enter, &mut editor));
        assert_eq!(editor.text(), "SELECT * FROM users ");
        assert!(!popup.is_open());

        let (mut popup, mut editor) = open_popup("SELECT * FROM use");
        assert!(popup.handle_key(CompletionKey::Tab, &mut editor));
        assert_eq!(editor.text(), "SELECT * FROM user_sessions ");

        let (mut popup, mut editor) = open_popup("SELECT * FROM use");
        assert!(popup.handle_key(CompletionKey::Escape, &mut editor));
        assert!(!popup.is_open());
        assert_eq!(editor.text(), "SELECT * FROM use");

        // Closed popup: every key belongs to the editor.
        for key in [
            CompletionKey::Previous,
            CompletionKey::Next,
            CompletionKey::Enter,
            CompletionKey::Tab,
            CompletionKey::Escape,
        ] {
            assert!(!popup.handle_key(key, &mut editor), "{key:?}");
        }
    }

    #[test]
    fn schema_is_accepted_with_a_dot_and_no_space() {
        let (mut popup, mut editor) = open_popup("SELECT * FROM pu");
        assert_eq!(popup.items[0].kind, CompletionKind::Schema);
        assert!(popup.handle_key(CompletionKey::Tab, &mut editor));
        assert_eq!(editor.text(), "SELECT * FROM public.");
    }

    #[test]
    fn qualifier_is_the_name_before_the_dot() {
        assert_eq!(qualifier_at("FROM crm.pen", 12).as_deref(), Some("crm"));
        assert_eq!(qualifier_at("FROM crm.", 9).as_deref(), Some("crm"));
        assert_eq!(qualifier_at("FROM crm", 8), None);
    }

    #[test]
    fn enter_on_a_fully_typed_word_applies_like_tab() {
        let (mut popup, mut editor) = open_popup("SELECT * FROM USERS");
        assert!(popup.handle_key(CompletionKey::Enter, &mut editor));
        assert!(!popup.is_open());
        assert_eq!(editor.text(), "SELECT * FROM users ");
    }
}
