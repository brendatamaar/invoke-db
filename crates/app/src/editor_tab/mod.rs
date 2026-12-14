//! Phase 2 SQL Editor Tab: contextual autocomplete popup, Format SQL,
//! multi-statement execution with `B2` unsafe-DML guard, and `.sql` file bindings.

pub mod autocomplete;
pub mod catalog;
pub mod execution;
pub mod file_bindings;

use std::path::PathBuf;
use std::rc::Rc;

use db_core::storage::{CellKind, ColumnMeta, ResultPage};
use db_sql::format_sql;
use gpui::{
    AnyElement, App, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px,
};
use ui_kit::{
    ButtonVariant, ICON_SIZE_SM, Icon, IconName, SqlEditorState, TextStyleExt, ThemeTokens,
    button_compact_with_icon, button_with_icon, empty_state, icon_button, status_pill, tooltip,
};

use db_core::driver::NamedParam;

use crate::param_ui::{
    HistoryParamValues, ParamContext, ParamFormState, ParamMemory, sql_needs_params,
};

pub use autocomplete::{
    AutocompletePopupState, MAX_POPUP_ITEMS, completion_kind_badge, completion_kind_color,
    render_autocomplete_popup,
};
pub use catalog::SchemaCacheCatalog;
pub use execution::{
    ExecutionDispatch, ExecutionPlan, PlannedStatement, QueryResultTab, ResultTabStatus, RunScope,
    UnsafeDmlDialog, plan_execution, render_unsafe_dml_dialog,
};
pub use file_bindings::{
    SqlFileBindingError, SqlFileBindingStore, SqlFileBindings, normalize_sql_path, read_sql_file,
    write_sql_file,
};

/// Maximum rows rendered in the Phase 2 compact result preview table
/// (Phase 3 replaces this preview body with `VirtualGridElement`).
const MAX_PREVIEW_ROWS: usize = 50;

/// Maximum characters shown per cell in the compact result preview table.
const MAX_PREVIEW_CELL_CHARS: usize = 80;

/// Unique identifier for an open SQL editor tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EditorTabId(pub u64);

/// Pure + UI-coordinated state of a single SQL editor tab.
#[derive(Debug)]
pub struct EditorTabCore {
    pub id: EditorTabId,
    pub title: String,
    /// `true` while the tab is unnamed: the visible title then follows the
    /// bound connection (see `InvokeDbView::tab_display_title`).
    pub auto_title: bool,
    pub file_path: Option<PathBuf>,
    pub profile_id: Option<String>,
    pub needs_connection_picker: bool,
    pub autocomplete: AutocompletePopupState,
    pub result_tabs: Vec<QueryResultTab>,
    pub active_result_tab: usize,
    pub pending_unsafe_confirm: Option<UnsafeDmlDialog>,
    /// Parameter form shown before running SQL with `:name` / `${name}`.
    pub pending_param_form: Option<ParamFormState>,
    /// Last parameter values entered in this tab (pre-fills the next form).
    pub param_memory: ParamMemory,
    pub status_message: Option<String>,
    next_result_tab_id: u64,
}

impl EditorTabCore {
    /// Construct a new SQL editor tab core.
    pub fn new(id: EditorTabId, title: impl Into<String>, profile_id: Option<String>) -> Self {
        Self {
            id,
            title: title.into(),
            auto_title: false,
            file_path: None,
            profile_id,
            needs_connection_picker: false,
            autocomplete: AutocompletePopupState::new(),
            result_tabs: Vec::new(),
            active_result_tab: 0,
            pending_unsafe_confirm: None,
            pending_param_form: None,
            param_memory: ParamMemory::default(),
            status_message: None,
            next_result_tab_id: 1,
        }
    }

    /// Format the entire SQL document using `db_sql::format_sql` via `editor.replace_all`
    /// so the edit stays on the editor's undo stack.
    pub fn format_document(&mut self, editor: &mut SqlEditorState) {
        self.autocomplete.dismiss();
        let original = editor.text();
        if original.trim().is_empty() {
            self.status_message = Some("Nothing to format".into());
            return;
        }
        let formatted = format_sql(&original);
        if formatted != original {
            editor.replace_all(&formatted);
            self.status_message = Some("Formatted SQL".into());
        } else {
            self.status_message = Some("SQL is already formatted".into());
        }
    }

    /// Load a `.sql` file's contents into this tab and resolve its app-state connection binding.
    ///
    /// If `bindings` already maps `path` to a `profile_id`, binds automatically.
    /// Otherwise sets `needs_connection_picker = true` so the user chooses a connection once.
    pub fn open_file_loaded(
        &mut self,
        editor: &mut SqlEditorState,
        path: PathBuf,
        content: String,
        bindings: &SqlFileBindings,
    ) {
        editor.load_text(&content);
        let title = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled.sql")
            .to_string();

        self.title = title.clone();
        self.auto_title = false;
        self.autocomplete.dismiss();
        self.pending_unsafe_confirm = None;
        self.pending_param_form = None;

        if let Some(bound_profile) = bindings.get(&path) {
            self.profile_id = Some(bound_profile.to_string());
            self.needs_connection_picker = false;
            self.status_message = Some(format!("Opened {title}"));
        } else {
            self.profile_id = None;
            self.needs_connection_picker = true;
            self.status_message = Some(format!("Opened {title} — select a connection"));
        }

        self.file_path = Some(path);
    }

    /// Bind this editor tab to `profile_id`, clearing `needs_connection_picker`.
    ///
    /// If `file_path` is set, records `file_path -> profile_id` in `bindings` (app state only)
    /// and returns `true` when `bindings` changed and should be saved to disk.
    pub fn bind_profile(&mut self, profile_id: String, bindings: &mut SqlFileBindings) -> bool {
        self.profile_id = Some(profile_id.clone());
        self.needs_connection_picker = false;
        self.status_message = Some("Bound connection profile".into());

        if let Some(ref path) = self.file_path {
            bindings.set(path, profile_id)
        } else {
            false
        }
    }

    /// Record completion of saving the `.sql` buffer to `path`.
    ///
    /// Marks the editor clean, updates `file_path`/`title`, and updates `bindings`
    /// if a `profile_id` is currently bound (never writing connection info into the `.sql` file).
    pub fn mark_file_saved(
        &mut self,
        editor: &mut SqlEditorState,
        path: PathBuf,
        bindings: &mut SqlFileBindings,
    ) -> bool {
        editor.mark_clean();
        if let Some(name) = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
        {
            self.title = name.to_string();
            self.auto_title = false;
        }
        let changed = self
            .profile_id
            .as_ref()
            .is_some_and(|pid| bindings.set(&path, pid.clone()));
        self.file_path = Some(path);
        self.status_message = Some(format!("Saved {}", self.title));
        changed
    }

    /// Plan and initiate execution for `scope`.
    ///
    /// - Returns `None` if nothing is runnable, if the statements contain `:name` /
    ///   `${name}` (storing a [`ParamFormState`] in `pending_param_form`, pre-filled
    ///   from this tab's [`ParamMemory`]), or if `B2` detects unsafe DML (storing
    ///   [`UnsafeDmlDialog`] in `pending_unsafe_confirm`).
    /// - Returns `Some(dispatch)` when ready to execute, creating one
    ///   [`QueryResultTab`] per statement.
    ///
    /// `ctx` carries the bound profile's dialect and "save parameter values" toggle.
    pub fn start_execution(
        &mut self,
        editor: &SqlEditorState,
        scope: RunScope,
        ctx: ParamContext,
    ) -> Option<ExecutionDispatch> {
        self.autocomplete.dismiss();

        let plan = plan_execution(editor, scope);
        let needs_params = match &plan {
            ExecutionPlan::Empty => false,
            ExecutionPlan::Ready(statements)
            | ExecutionPlan::NeedsUnsafeDmlConfirmation { statements, .. } => {
                statements.iter().any(|s| sql_needs_params(&s.sql))
            }
        };
        if needs_params {
            let statements = match plan {
                ExecutionPlan::Ready(statements)
                | ExecutionPlan::NeedsUnsafeDmlConfirmation { statements, .. } => statements,
                ExecutionPlan::Empty => Vec::new(),
            };
            // The B2 guard runs again on the substituted SQL after the form.
            self.pending_unsafe_confirm = None;
            self.pending_param_form =
                Some(ParamFormState::new(statements, ctx, &self.param_memory));
            self.status_message = Some("Enter query parameters".into());
            return None;
        }

        match plan {
            ExecutionPlan::Empty => {
                self.status_message = Some("No SQL statement to execute".into());
                None
            }
            ExecutionPlan::NeedsUnsafeDmlConfirmation {
                statements,
                unsafe_indices,
            } => {
                self.pending_unsafe_confirm = Some(UnsafeDmlDialog {
                    statements,
                    unsafe_indices,
                    params: Vec::new(),
                    history_params: None,
                });
                self.status_message =
                    Some("Confirmation required for UPDATE/DELETE without WHERE".into());
                None
            }
            ExecutionPlan::Ready(statements) => {
                self.pending_unsafe_confirm = None;
                Some(self.enqueue_statements(statements, Vec::new(), None))
            }
        }
    }

    /// Run the pending parameter form.
    ///
    /// Remembers the entered values for this tab, substitutes `${name}` and
    /// re-applies the `B2` guard to the substituted SQL. Returns `None` while the
    /// form is invalid (the error stays in the form) or when unsafe DML now needs
    /// confirmation (`pending_unsafe_confirm`, carrying the bindings).
    pub fn submit_param_form(&mut self) -> Option<ExecutionDispatch> {
        let form = self.pending_param_form.as_mut()?;
        form.remember_into(&mut self.param_memory);
        let Some(run) = form.submit() else {
            self.status_message = form.error.clone();
            return None;
        };
        self.pending_param_form = None;

        let unsafe_indices: Vec<usize> = run
            .statements
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_unsafe_dml)
            .map(|(i, _)| i)
            .collect();
        if unsafe_indices.is_empty() {
            Some(self.enqueue_statements(run.statements, run.params, run.history_values))
        } else {
            self.pending_unsafe_confirm = Some(UnsafeDmlDialog {
                statements: run.statements,
                unsafe_indices,
                params: run.params,
                history_params: run.history_values,
            });
            self.status_message =
                Some("Confirmation required for UPDATE/DELETE without WHERE".into());
            None
        }
    }

    /// Close the parameter form without running (values are still remembered).
    pub fn cancel_param_form(&mut self) {
        if let Some(form) = self.pending_param_form.take() {
            form.remember_into(&mut self.param_memory);
        }
        self.status_message = Some("Execution cancelled".into());
    }

    /// Proceed with execution after the user explicitly clicks "Run Anyway" in the
    /// `B2` unsafe-DML confirmation dialog.
    pub fn confirm_unsafe_execution(&mut self) -> Option<ExecutionDispatch> {
        let dialog = self.pending_unsafe_confirm.take()?;
        Some(self.enqueue_statements(dialog.statements, dialog.params, dialog.history_params))
    }

    /// Dismiss the pending `B2` unsafe-DML confirmation dialog without executing.
    pub fn cancel_unsafe_execution(&mut self) {
        self.pending_unsafe_confirm = None;
        self.status_message = Some("Execution cancelled".into());
    }

    fn enqueue_statements(
        &mut self,
        statements: Vec<PlannedStatement>,
        params: Vec<NamedParam>,
        history_params: Option<HistoryParamValues>,
    ) -> ExecutionDispatch {
        let mut dispatch = Vec::with_capacity(statements.len());
        let mut tabs = Vec::with_capacity(statements.len());

        for stmt in statements {
            let tab_id = self.next_result_tab_id;
            self.next_result_tab_id += 1;
            dispatch.push((tab_id, stmt.sql.clone()));
            let mut tab = QueryResultTab::new(tab_id, stmt.index, stmt.sql);
            tab.history_params = history_params.clone();
            tabs.push(tab);
        }

        let count = tabs.len();
        self.result_tabs = tabs;
        self.active_result_tab = 0;
        self.status_message = Some(if count == 1 {
            "Running 1 statement…".into()
        } else {
            format!("Running {count} statements…")
        });
        ExecutionDispatch {
            statements: dispatch,
            params,
        }
    }

    /// Switch the active result tab by index.
    pub fn select_result_tab(&mut self, index: usize) {
        if index < self.result_tabs.len() {
            self.active_result_tab = index;
        }
    }

    /// Currently active result tab, if any.
    pub fn active_result(&self) -> Option<&QueryResultTab> {
        self.result_tabs.get(self.active_result_tab)
    }

    /// Look up a mutable result tab by its unique `result_tab_id`.
    pub fn result_tab_mut(&mut self, result_tab_id: u64) -> Option<&mut QueryResultTab> {
        self.result_tabs.iter_mut().find(|t| t.id == result_tab_id)
    }

    /// Apply result column metadata to a specific result tab.
    pub fn on_query_schema(&mut self, result_tab_id: u64, columns: Vec<ColumnMeta>) -> bool {
        let Some(tab) = self.result_tab_mut(result_tab_id) else {
            return false;
        };
        tab.apply_schema(columns);
        true
    }

    /// Apply a streamed page of rows to a specific result tab.
    pub fn on_query_page(
        &mut self,
        result_tab_id: u64,
        page: ResultPage,
        eof: bool,
        elapsed_ms: Option<f64>,
    ) -> bool {
        let Some(tab) = self.result_tab_mut(result_tab_id) else {
            return false;
        };
        tab.apply_page(page, eof, elapsed_ms);
        let total = tab.table.row_count();
        let title = tab.title.clone();
        if eof {
            self.status_message = Some(match elapsed_ms {
                Some(ms) => format!("{title}: {total} row(s) in {ms:.1} ms"),
                None => format!("{title}: {total} row(s)"),
            });
        }
        true
    }

    /// Apply DML `affected_rows` completion to a specific result tab.
    pub fn on_query_affected_rows(
        &mut self,
        result_tab_id: u64,
        affected_rows: u64,
        elapsed_ms: Option<f64>,
    ) -> bool {
        let Some(tab) = self.result_tab_mut(result_tab_id) else {
            return false;
        };
        tab.apply_affected_rows(affected_rows, elapsed_ms);
        let title = tab.title.clone();
        self.status_message = Some(match elapsed_ms {
            Some(ms) => format!("{title}: {affected_rows} row(s) affected in {ms:.1} ms"),
            None => format!("{title}: {affected_rows} row(s) affected"),
        });
        true
    }

    /// Apply a server/driver query error to a specific result tab.
    pub fn on_query_error(&mut self, result_tab_id: u64, error: String) -> bool {
        let Some(tab) = self.result_tab_mut(result_tab_id) else {
            return false;
        };
        let title = tab.title.clone();
        tab.apply_error(error.clone());
        self.status_message = Some(format!("{title} failed: {error}"));
        true
    }

    /// Apply query cancellation to a specific result tab.
    pub fn on_query_cancelled(&mut self, result_tab_id: u64) -> bool {
        let Some(tab) = self.result_tab_mut(result_tab_id) else {
            return false;
        };
        let title = tab.title.clone();
        tab.apply_cancelled();
        self.status_message = Some(format!("{title} cancelled"));
        true
    }
}

/// Unified GPUI SQL editor tab pairing [`EditorTabCore`] with its [`SqlEditorState`] entity.
pub struct EditorTab {
    pub core: EditorTabCore,
    pub editor: Entity<SqlEditorState>,
}

impl EditorTab {
    pub fn new(core: EditorTabCore, editor: Entity<SqlEditorState>) -> Self {
        Self { core, editor }
    }
}

/// Actions emitted by [`render_editor_toolbar`]. Menu actions carry the
/// pointer position so the dropdown opens next to its button.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditorToolbarAction {
    Run,
    RunMenu(Point<Pixels>),
    Format,
    MoreMenu(Point<Pixels>),
    ConnectionMenu(Point<Pixels>),
}

/// Connection entry displayed in [`render_connection_picker_banner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionOption {
    pub id: String,
    pub label: String,
    pub connected: bool,
}

/// Width of the chevron half of the split Run button.
const RUN_MENU_WIDTH: f32 = 20.0;
/// Opacity of the hairline between the two halves of the split Run button.
const SPLIT_DIVIDER_ALPHA: f32 = 0.3;
/// Narrowest column of the legacy preview table.
const PREVIEW_MIN_COL_WIDTH: f32 = 120.0;

fn status_color(status: ResultTabStatus, tokens: &ThemeTokens) -> Hsla {
    match status {
        ResultTabStatus::Pending => tokens.ink_faint,
        ResultTabStatus::Running | ResultTabStatus::Streaming => tokens.warning,
        ResultTabStatus::Finished => tokens.add_ink,
        ResultTabStatus::Cancelled => tokens.ink_muted,
        ResultTabStatus::Error => tokens.danger,
    }
}

/// Editor toolbar: one primary Run button with its dropdown, Format, a menu for
/// the rest, and the connection this tab runs on.
///
/// `connected` is `None` when no connection is bound.
pub fn render_editor_toolbar(
    core: &EditorTabCore,
    context_label: &str,
    connected: Option<bool>,
    tokens: &ThemeTokens,
    on_action: impl Fn(EditorToolbarAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let tab_key = core.id.0;

    let click = |action: EditorToolbarAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| cb(action, window, cx)
    };
    let open_menu = |menu: fn(Point<Pixels>) -> EditorToolbarAction| {
        let cb = Rc::clone(&on_action);
        move |ev: &MouseDownEvent, window: &mut Window, cx: &mut App| {
            cb(menu(ev.position), window, cx);
        }
    };

    let accent_hover = tokens.accent_hover;
    let split = div()
        .flex()
        .flex_row()
        .mr(px(tokens.spacing_sm))
        .child(
            button_with_icon(
                ("editor-run", tab_key),
                IconName::Play,
                "Run",
                ButtonVariant::Primary,
                tokens,
            )
            .rounded_r_none()
            .tooltip(tooltip("Run statement  Ctrl ↵"))
            .on_click(click(EditorToolbarAction::Run)),
        )
        .child(
            div()
                .id(("editor-run-menu", tab_key))
                .flex()
                .items_center()
                .justify_center()
                .w(px(RUN_MENU_WIDTH))
                .h(px(tokens.control_height))
                .rounded_r(px(tokens.radius_md))
                .bg(tokens.accent)
                .border_l_1()
                .border_color(tokens.on_accent.alpha(SPLIT_DIVIDER_ALPHA))
                .cursor_pointer()
                .hover(move |s| s.bg(accent_hover))
                .tooltip(tooltip("More run options"))
                .on_mouse_down(MouseButton::Left, open_menu(EditorToolbarAction::RunMenu))
                .child(Icon::new(IconName::ChevronDown, tokens.on_accent).size(ICON_SIZE_SM)),
        );

    let dot = match connected {
        Some(true) => tokens.add_ink,
        Some(false) => tokens.ink_faint,
        None => tokens.warning,
    };
    let hover_bg = tokens.bg_hover;
    let hover_border = tokens.line_control;
    let picker = div()
        .id(("editor-conn-picker", tab_key))
        .ml_auto()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .min_w_0()
        .h(px(tokens.control_height))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_raised)
        .border_1()
        .border_color(if core.needs_connection_picker {
            tokens.warning
        } else {
            tokens.line
        })
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .text_color(tokens.ink)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).border_color(hover_border))
        .on_mouse_down(
            MouseButton::Left,
            open_menu(EditorToolbarAction::ConnectionMenu),
        )
        .child(
            div()
                .flex_none()
                .size(px(tokens.spacing_sm - tokens.spacing_xs / 2.0))
                .rounded_full()
                .bg(dot),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(SharedString::from(context_label.to_string())),
        )
        .child(Icon::muted(IconName::ChevronDown, tokens).size(ICON_SIZE_SM));

    div()
        .id(("editor-toolbar", tab_key))
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w_full()
        .h(px(tokens.toolbar_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(split)
        .child(
            icon_button(
                ("editor-format-sql", tab_key),
                IconName::Format,
                ButtonVariant::Ghost,
                tokens,
            )
            .tooltip(tooltip("Format SQL  Shift Alt F"))
            .on_click(click(EditorToolbarAction::Format)),
        )
        .child(
            icon_button(
                ("editor-more", tab_key),
                IconName::More,
                ButtonVariant::Ghost,
                tokens,
            )
            .tooltip(tooltip("More"))
            .on_mouse_down(MouseButton::Left, open_menu(EditorToolbarAction::MoreMenu)),
        )
        .child(picker)
        .into_any_element()
}

/// Banner prompting the user to select a connection once for a newly opened `.sql` file.
///
/// Renders empty when `core.needs_connection_picker == false`.
pub fn render_connection_picker_banner(
    core: &EditorTabCore,
    connections: &[ConnectionOption],
    tokens: &ThemeTokens,
    on_select: impl Fn(String, &mut Window, &mut App) + 'static,
) -> AnyElement {
    if !core.needs_connection_picker {
        return div().into_any_element();
    }

    let on_select = Rc::new(on_select);
    let mut actions = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(tokens.spacing_xs));

    if connections.is_empty() {
        actions = actions.child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child("Create a connection in the sidebar first."),
        );
    } else {
        for (idx, conn) in connections.iter().enumerate() {
            let pid = conn.id.clone();
            let cb = Rc::clone(&on_select);
            actions = actions.child(
                button_compact_with_icon(
                    ("conn-pick-opt", idx),
                    if conn.connected {
                        IconName::Plug
                    } else {
                        IconName::Database
                    },
                    conn.label.clone(),
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(move |_ev, window, cx| cb(pid.clone(), window, cx)),
            );
        }
    }

    div()
        .id(("editor-conn-banner", core.id.0))
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_md))
        .w_full()
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .bg(tokens.warning_soft)
        .border_b_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_xs / 2.0))
                .min_w_0()
                .child(
                    div()
                        .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
                        .text_color(tokens.ink)
                        .child(format!("Choose a connection for {}", core.title)),
                )
                .child(
                    div()
                        .text_style(&::tokens::TEXT_SMALL, tokens)
                        .text_color(tokens.ink_muted)
                        .child("Your choice is remembered in Invoke DB app state and never written into the .sql file."),
                ),
        )
        .child(actions)
        .into_any_element()
}

/// Multi-statement result tabs strip plus compact preview body for the active result tab.
///
/// Phase 3 replaces the preview table body with `VirtualGridElement`.
pub fn render_result_tabs_panel(
    core: &EditorTabCore,
    tokens: &ThemeTokens,
    on_select_tab: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> AnyElement {
    if core.result_tabs.is_empty() {
        return div()
            .id(("result-panel-empty", core.id.0))
            .flex()
            .flex_col()
            .size_full()
            .bg(tokens.bg_app)
            .border_t_1()
            .border_color(tokens.line)
            .child(empty_state(
                "No query results yet",
                "Click Run, Run Selection, or Run All to execute SQL statements.",
                tokens,
            ))
            .into_any_element();
    }

    let on_select_tab = Rc::new(on_select_tab);
    let mut tab_strip = div()
        .id(("result-tab-strip", core.id.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w_full()
        .h(px(tokens.toolbar_height - tokens.spacing_sm))
        .px(px(tokens.spacing_sm))
        .bg(tokens.bg_panel)
        .border_t_1()
        .border_b_1()
        .border_color(tokens.line);

    for (idx, tab) in core.result_tabs.iter().enumerate() {
        let is_active = idx == core.active_result_tab;
        let dot_color = status_color(tab.status, tokens);
        let tab_bg = if is_active {
            tokens.accent_soft
        } else {
            tokens.bg_raised
        };
        let hover_bg = if is_active {
            tokens.accent_soft
        } else {
            tokens.bg_hover
        };
        let cb = Rc::clone(&on_select_tab);

        tab_strip = tab_strip.child(
            div()
                .id(("result-tab-pill", tab.id))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .bg(tab_bg)
                .border_1()
                .border_color(if is_active {
                    tokens.accent
                } else {
                    tokens.line
                })
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev, window, cx| cb(idx, window, cx))
                .child(
                    div()
                        .flex_none()
                        .size(px(tokens.spacing_sm - tokens.spacing_xs / 2.0))
                        .rounded_full()
                        .bg(dot_color),
                )
                .child(
                    div()
                        .text_style(&::tokens::TEXT_SMALL, tokens)
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(tokens.ink)
                        .child(SharedString::from(tab.title.clone())),
                )
                .child(
                    div()
                        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                        .text_color(tokens.ink_faint)
                        .child(SharedString::from(tab.summary_badge())),
                ),
        );
    }

    let body = match core.active_result() {
        Some(active) => render_active_result_body(active, tokens),
        None => div().into_any_element(),
    };

    div()
        .id(("result-tabs-panel", core.id.0))
        .flex()
        .flex_col()
        .size_full()
        .bg(tokens.bg_app)
        .child(tab_strip)
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
}

fn render_active_result_body(tab: &QueryResultTab, tokens: &ThemeTokens) -> AnyElement {
    if let Some(ref err) = tab.error {
        return div()
            .flex()
            .flex_col()
            .gap(px(tokens.spacing_sm))
            .p(px(tokens.spacing_md))
            .child(status_pill("Query error", tokens.danger, tokens))
            .child(
                div()
                    .p(px(tokens.spacing_sm))
                    .rounded(px(tokens.radius_sm))
                    .bg(tokens.remove_bg)
                    .border_1()
                    .border_color(tokens.line)
                    .text_style(&::tokens::TEXT_CODE, tokens)
                    .text_color(tokens.danger)
                    .child(SharedString::from(err.clone())),
            )
            .child(
                div()
                    .p(px(tokens.spacing_sm))
                    .rounded(px(tokens.radius_sm))
                    .bg(tokens.bg_input)
                    .border_1()
                    .border_color(tokens.line)
                    .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                    .text_color(tokens.ink_faint)
                    .child(SharedString::from(tab.sql.clone())),
            )
            .into_any_element();
    }

    if tab.status == ResultTabStatus::Cancelled {
        return div()
            .flex()
            .flex_col()
            .gap(px(tokens.spacing_sm))
            .p(px(tokens.spacing_md))
            .child(status_pill("Cancelled", tokens.ink_muted, tokens))
            .child(
                div()
                    .text_style(&::tokens::TEXT_SMALL, tokens)
                    .text_color(tokens.ink_faint)
                    .child("Query execution was cancelled."),
            )
            .into_any_element();
    }

    if tab.table.col_count() > 0 {
        return render_preview_table(tab, tokens);
    }

    if matches!(
        tab.status,
        ResultTabStatus::Pending | ResultTabStatus::Running
    ) {
        return div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(tokens.spacing_sm))
            .p(px(tokens.spacing_md))
            .child(status_pill(tab.status.label(), tokens.warning, tokens))
            .child(
                div()
                    .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                    .text_color(tokens.ink_faint)
                    .child(SharedString::from(tab.sql.clone())),
            )
            .into_any_element();
    }

    let message = match (tab.affected_rows, tab.elapsed_ms) {
        (Some(n), Some(ms)) => format!("{n} row(s) affected in {ms:.1} ms."),
        (Some(n), None) => format!("{n} row(s) affected."),
        (None, Some(ms)) => format!("Statement completed in {ms:.1} ms."),
        (None, None) => "Statement completed successfully.".into(),
    };

    div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .p(px(tokens.spacing_md))
        .child(status_pill("Completed", tokens.add_ink, tokens))
        .child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink)
                .child(message),
        )
        .into_any_element()
}

fn render_preview_table(tab: &QueryResultTab, tokens: &ThemeTokens) -> AnyElement {
    let col_count = tab.table.col_count();
    let total_rows = tab.table.row_count();
    let preview_rows = total_rows.min(MAX_PREVIEW_ROWS);

    let mut header_row = div()
        .flex()
        .flex_row()
        .w_full()
        .h(px(tokens.row_height))
        .bg(tokens.bg_app)
        .border_b_1()
        .border_color(tokens.line);

    for col in tab.table.columns() {
        header_row = header_row.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_xs))
                .min_w(px(PREVIEW_MIN_COL_WIDTH))
                .flex_1()
                .px(px(tokens.spacing_sm))
                .border_r_1()
                .border_color(tokens.line)
                .child(
                    div()
                        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.ink)
                        .child(SharedString::from(col.name.clone())),
                )
                .child(
                    div()
                        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                        .text_color(tokens.ink_faint)
                        .child(SharedString::from(col.type_name.clone())),
                ),
        );
    }

    let mut body_rows = div()
        .id(("result-preview-scroll", tab.id))
        .flex()
        .flex_col()
        .flex_1()
        .overflow_y_scroll();

    let mut cell_buf = String::with_capacity(MAX_PREVIEW_CELL_CHARS);
    for row_idx in 0..preview_rows {
        let row_bg = if row_idx % 2 == 0 {
            tokens.bg_app
        } else {
            tokens.bg_panel
        };
        let mut row_div = div()
            .flex()
            .flex_row()
            .w_full()
            .h(px(tokens.row_height))
            .bg(row_bg)
            .border_b_1()
            .border_color(tokens.line);

        for col_idx in 0..col_count {
            let kind =
                tab.table
                    .format_cell_into(row_idx, col_idx, MAX_PREVIEW_CELL_CHARS, &mut cell_buf);
            let fg = match kind {
                CellKind::Null => tokens.ink_faint,
                CellKind::Number => tokens.info,
                CellKind::Bool => tokens.warning,
                CellKind::Blob => tokens.badge_schema,
                CellKind::Text => tokens.ink,
            };
            row_div = row_div.child(
                div()
                    .flex()
                    .items_center()
                    .min_w(px(PREVIEW_MIN_COL_WIDTH))
                    .flex_1()
                    .px(px(tokens.spacing_sm))
                    .border_r_1()
                    .border_color(tokens.line)
                    .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                    .text_color(fg)
                    .child(SharedString::from(cell_buf.clone())),
            );
        }

        body_rows = body_rows.child(row_div);
    }

    let footer_text = if total_rows > preview_rows {
        format!(
            "Showing {preview_rows} of {total_rows} loaded row(s){}",
            tab.elapsed_ms
                .map(|ms| format!(" · {ms:.1} ms"))
                .unwrap_or_default()
        )
    } else {
        format!(
            "{total_rows} row(s){}",
            tab.elapsed_ms
                .map(|ms| format!(" · {ms:.1} ms"))
                .unwrap_or_default()
        )
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .child(header_row)
        .child(body_rows)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .bg(tokens.bg_panel)
                .border_t_1()
                .border_color(tokens.line)
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink_faint)
                .child(footer_text)
                .child(SharedString::from(tab.status.label())),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use db_core::session::SessionState;
    use db_core::storage::ColumnData;
    use ui_kit::theme;

    use super::*;

    static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_sql_dir(tag: &str) -> PathBuf {
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-editor-tab-{tag}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn format_document_updates_editor_via_replace_all_and_is_idempotent() {
        let mut core = EditorTabCore::new(EditorTabId(1), "Query 1", Some("pg-1".into()));
        let mut editor = SqlEditorState::new_headless(
            "select id,email from users where active=true order by id",
        );

        core.format_document(&mut editor);
        let expected = "SELECT id, email\nFROM users\nWHERE active = TRUE\nORDER BY id";
        assert_eq!(editor.text(), expected);
        assert!(editor.is_dirty());
        assert_eq!(core.status_message.as_deref(), Some("Formatted SQL"));

        // Formatting again is idempotent and reports already formatted.
        core.format_document(&mut editor);
        assert_eq!(editor.text(), expected);
        assert_eq!(
            core.status_message.as_deref(),
            Some("SQL is already formatted")
        );
    }

    #[test]
    fn open_file_first_time_requests_connection_picker_then_auto_binds_on_reopen() {
        let dir = temp_sql_dir("bindings");
        let sql_path = dir.join("orders.sql");
        let store_path = dir.join("sql_file_bindings.json");
        let sql_body = "SELECT * FROM orders LIMIT 10;\n";
        write_sql_file(&sql_path, sql_body).unwrap();

        let store = SqlFileBindingStore::with_path(store_path);
        let mut bindings = store.load().unwrap();

        let mut core = EditorTabCore::new(EditorTabId(1), "Untitled", None);
        let mut editor = SqlEditorState::new_headless("");

        // First open: unknown path -> prompt user once for a connection.
        let loaded_text = read_sql_file(&sql_path).unwrap();
        core.open_file_loaded(&mut editor, sql_path.clone(), loaded_text, &bindings);
        assert_eq!(core.title, "orders.sql");
        assert!(core.needs_connection_picker);
        assert_eq!(core.profile_id, None);
        assert_eq!(editor.text(), sql_body);

        // User selects connection once -> recorded only in app-state bindings.
        assert!(core.bind_profile("pg-staging".into(), &mut bindings));
        assert!(!core.needs_connection_picker);
        assert_eq!(core.profile_id.as_deref(), Some("pg-staging"));
        store.save(&bindings).unwrap();

        // Save file back and confirm no connection metadata ever touches the `.sql` file.
        write_sql_file(&sql_path, &editor.text()).unwrap();
        assert!(!core.mark_file_saved(&mut editor, sql_path.clone(), &mut bindings));
        assert!(!editor.is_dirty());
        let raw_disk = read_sql_file(&sql_path).unwrap();
        assert_eq!(raw_disk, sql_body);
        assert!(!raw_disk.contains("pg-staging"));

        // Reopen in a fresh tab with reloaded bindings -> auto-binds without picker!
        let reloaded_bindings = store.load().unwrap();
        let mut tab2 = EditorTabCore::new(EditorTabId(2), "Untitled", None);
        let mut editor2 = SqlEditorState::new_headless("");
        tab2.open_file_loaded(&mut editor2, sql_path, raw_disk, &reloaded_bindings);
        assert!(!tab2.needs_connection_picker);
        assert_eq!(tab2.profile_id.as_deref(), Some("pg-staging"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_statement_execution_and_streaming_into_separate_result_tabs() {
        let mut core = EditorTabCore::new(EditorTabId(1), "Query 1", Some("pg-1".into()));
        let editor = SqlEditorState::new_headless(
            "SELECT id, name FROM users;\nUPDATE users SET active = true WHERE id = 1;\nSELECT 1/0;",
        );

        let jobs = core
            .start_execution(&editor, RunScope::All, ParamContext::default())
            .expect("safe statements should dispatch immediately")
            .statements;
        assert_eq!(jobs.len(), 3);
        assert_eq!(core.result_tabs.len(), 3);
        assert_eq!(core.result_tabs[0].title, "Result 1");
        assert_eq!(core.result_tabs[1].title, "Result 2");
        assert_eq!(core.result_tabs[2].title, "Result 3");

        // Stream schema + 2 pages into Result 1.
        let r1 = jobs[0].0;
        assert!(core.on_query_schema(
            r1,
            vec![
                ColumnMeta {
                    name: "id".into(),
                    type_name: "int8".into(),
                    type_oid: 20,
                },
                ColumnMeta {
                    name: "name".into(),
                    type_name: "text".into(),
                    type_oid: 25,
                },
            ]
        ));

        let mut c0 = ColumnData::new_int64(1);
        c0.push_i64(Some(1));
        let mut c1 = ColumnData::new_text(1);
        c1.push_text(Some("Ada"));
        assert!(core.on_query_page(
            r1,
            ResultPage {
                row_count: 1,
                columns: vec![c0, c1],
            },
            false,
            Some(2.1)
        ));
        assert_eq!(core.result_tabs[0].status, ResultTabStatus::Streaming);
        assert!(matches!(
            core.result_tabs[0].session.session,
            SessionState::StreamingReadOnly(_)
        ));

        let mut c0b = ColumnData::new_int64(1);
        c0b.push_i64(Some(2));
        let mut c1b = ColumnData::new_text(1);
        c1b.push_text(None);
        assert!(core.on_query_page(
            r1,
            ResultPage {
                row_count: 1,
                columns: vec![c0b, c1b],
            },
            true,
            Some(4.5)
        ));
        assert_eq!(core.result_tabs[0].status, ResultTabStatus::Finished);
        assert_eq!(core.result_tabs[0].table.row_count(), 2);
        assert_eq!(core.result_tabs[0].session.session, SessionState::Idle);

        // Apply affected rows to Result 2.
        let r2 = jobs[1].0;
        assert!(core.on_query_affected_rows(r2, 1, Some(1.2)));
        assert_eq!(core.result_tabs[1].status, ResultTabStatus::Finished);
        assert_eq!(core.result_tabs[1].affected_rows, Some(1));

        // Apply error to Result 3.
        let r3 = jobs[2].0;
        assert!(core.on_query_error(r3, "division by zero".into()));
        assert_eq!(core.result_tabs[2].status, ResultTabStatus::Error);
        assert_eq!(
            core.result_tabs[2].error.as_deref(),
            Some("division by zero")
        );

        // Headless GPUI rendering of toolbar, connection banner, and all result tab states.
        let tokens = theme();
        let _toolbar = render_editor_toolbar(&core, "Local PG", Some(true), &tokens, |_, _, _| {});
        let _banner = render_connection_picker_banner(
            &core,
            &[ConnectionOption {
                id: "pg-1".into(),
                label: "Local PG".into(),
                connected: true,
            }],
            &tokens,
            |_, _, _| {},
        );
        for idx in 0..3 {
            core.select_result_tab(idx);
            let _panel = render_result_tabs_panel(&core, &tokens, |_, _, _| {});
        }
    }

    #[test]
    fn unsafe_dml_blocks_until_explicit_confirmation_or_cancel() {
        let mut core = EditorTabCore::new(EditorTabId(7), "Danger.sql", Some("pg-1".into()));
        let editor = SqlEditorState::new_headless("DELETE FROM audit_logs;");

        assert!(
            core.start_execution(&editor, RunScope::All, ParamContext::default())
                .is_none()
        );
        assert!(core.pending_unsafe_confirm.is_some());
        assert!(core.result_tabs.is_empty());

        // Cancel clears pending dialog without launching anything.
        core.cancel_unsafe_execution();
        assert!(core.pending_unsafe_confirm.is_none());
        assert!(core.result_tabs.is_empty());

        // Trigger again and confirm -> launches statement and creates result tab.
        assert!(
            core.start_execution(&editor, RunScope::All, ParamContext::default())
                .is_none()
        );
        let confirmed = core
            .confirm_unsafe_execution()
            .expect("confirmed execution should dispatch")
            .statements;
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].1, "DELETE FROM audit_logs");
        assert_eq!(core.result_tabs.len(), 1);
        assert!(core.pending_unsafe_confirm.is_none());

        // Cancellation event updates result tab status cleanly.
        assert!(core.on_query_cancelled(confirmed[0].0));
        assert_eq!(core.result_tabs[0].status, ResultTabStatus::Cancelled);
        assert_eq!(core.result_tabs[0].session.session, SessionState::Idle);
    }

    #[test]
    fn param_sql_opens_form_then_dispatches_with_bindings_and_remembers_values() {
        use crate::param_ui::ParamFieldId;
        use db_core::driver::ParamValue;
        use db_sql::Dialect;

        let mut core = EditorTabCore::new(EditorTabId(3), "Params", Some("pg-1".into()));
        let editor =
            SqlEditorState::new_headless("SELECT * FROM ${t} WHERE id = :id AND x::int > 0");
        let ctx = ParamContext {
            dialect: Dialect::Postgres,
            save_param_values: true,
        };

        assert!(core.start_execution(&editor, RunScope::All, ctx).is_none());
        assert!(core.result_tabs.is_empty());
        let form = core.pending_param_form.as_mut().expect("form opens");
        assert_eq!(form.values.len(), 1, "`::int` is not a parameter");
        form.set_text(ParamFieldId::Ident(0), "users");
        form.set_text(ParamFieldId::Value(0), "7");

        let dispatch = core.submit_param_form().expect("runs");
        assert!(core.pending_param_form.is_none());
        assert_eq!(
            dispatch.statements[0].1,
            "SELECT * FROM \"users\" WHERE id = :id AND x::int > 0"
        );
        assert_eq!(
            dispatch.params,
            vec![("id".to_string(), ParamValue::Text("7".into()))]
        );
        let hp = core.result_tabs[0].history_params.clone().unwrap();
        assert_eq!(hp.get("id"), Some(&Some("7".to_string())));

        // Next run in the same tab pre-fills the last values.
        assert!(
            core.start_execution(&editor, RunScope::All, ParamContext::default())
                .is_none()
        );
        let form = core.pending_param_form.as_ref().unwrap();
        assert_eq!(form.values[0].text, "7");
        assert_eq!(form.idents[0].text, "users");
        assert!(!form.save_param_values);
        core.cancel_param_form();
        assert!(core.pending_param_form.is_none());
    }

    #[test]
    fn param_form_invalid_identifier_never_dispatches() {
        let mut core = EditorTabCore::new(EditorTabId(4), "Params", Some("pg-1".into()));
        let editor = SqlEditorState::new_headless("SELECT * FROM ${t}");
        assert!(
            core.start_execution(&editor, RunScope::All, ParamContext::default())
                .is_none()
        );
        assert!(core.submit_param_form().is_none());
        assert!(
            core.pending_param_form.is_some(),
            "form stays open with the error"
        );
        assert!(core.pending_param_form.as_ref().unwrap().error.is_some());
        assert!(core.result_tabs.is_empty());
    }

    #[test]
    fn unsafe_dml_guard_applies_to_substituted_sql_and_keeps_bindings() {
        use crate::param_ui::ParamFieldId;

        let mut core = EditorTabCore::new(EditorTabId(5), "Params", Some("pg-1".into()));
        let editor = SqlEditorState::new_headless("UPDATE ${t} SET a = :a");
        assert!(
            core.start_execution(&editor, RunScope::All, ParamContext::default())
                .is_none()
        );
        assert!(core.pending_unsafe_confirm.is_none(), "form comes first");
        let form = core.pending_param_form.as_mut().unwrap();
        form.set_text(ParamFieldId::Ident(0), "t1");
        form.toggle_null(0);
        assert!(core.submit_param_form().is_none());
        let dialog = core.pending_unsafe_confirm.as_ref().expect("B2 confirm");
        assert_eq!(dialog.statements[0].sql, "UPDATE \"t1\" SET a = :a");
        let dispatch = core.confirm_unsafe_execution().unwrap();
        assert_eq!(dispatch.params.len(), 1);
        assert_eq!(core.result_tabs[0].history_params, None);
    }
}
