//! Workspace tabs: the tab strip, the query view with its results, and the
//! empty state. Table, ER, monitor and diff tabs render in their own modules.

use db_core::driver::DbEngine;
use db_core::schema::ObjectKind;
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, StatefulInteractiveElement, Styled, div, px,
};
use ui_kit::{
    ButtonVariant, Icon, IconName, MemoryStatus, SqlEditorElement, SqlEditorState, TextStyleExt,
    VirtualGridElement, button_with_icon, icon_button, kbd_hint, modal_scrim, tooltip,
};

use crate::diff_ui::DiffViewState;
use crate::editor_tab::{
    ConnectionOption, EditorTab, EditorTabCore, EditorTabId, EditorToolbarAction, QueryResultTab,
    ResultTabStatus, RunScope, render_autocomplete_popup, render_connection_picker_banner,
    render_editor_toolbar, render_unsafe_dml_dialog,
};
use crate::explain_ui::render_explain_view;
use crate::grid_panel::{
    GridPanelToolbarAction, render_grid_toolbar, render_review_sql_modal, render_rls_error_banner,
    render_value_viewer_panel,
};
use crate::monitor_ui::MonitorViewState;
use crate::param_ui::render_param_form;

use super::commands::UiCommand;
use super::table_tab::TableTab;
use super::tools::ErSession;
use super::{ActiveField, FluentWhen as _, InvokeDbView, TabExtras};

/// Workspace tabs: widest title before truncation, the close box, its
/// icon, and the accent bar on the active tab.
const TAB_MAX_WIDTH: f32 = 220.0;
const TAB_CLOSE_SIZE: f32 = 16.0;
const TAB_CLOSE_ICON: f32 = 10.0;
const TAB_INDICATOR_HEIGHT: f32 = 2.0;
/// Width of the value viewer beside the result grid.
const VALUE_VIEWER_WIDTH: f32 = 320.0;

/// What a tab shows. Query tabs are the tabs without an entry.
pub(super) enum TabKind {
    Table(TableTab),
    Er(ErSession),
    Monitor(Box<MonitorViewState>),
    Diff(Box<DiffViewState>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ResultsView {
    #[default]
    Results,
    Messages,
    Plan,
}

pub(super) fn row_count_label(rows: usize) -> String {
    if rows == 1 {
        "1 row".into()
    } else {
        format!("{rows} rows")
    }
}

const RESULTS_HEIGHT: f32 = 300.0;
const PLAN_HEIGHT: f32 = 420.0;
/// The Results / Messages / Plan header and the empty results bar.
const RESULTS_HEADER_HEIGHT: f32 = 32.0;

impl InvokeDbView {
    pub(super) fn tab_index(&self, tab_id: u64) -> Option<usize> {
        self.editor_tabs.iter().position(|t| t.core.id.0 == tab_id)
    }

    pub(super) fn active_tab_id(&self) -> Option<u64> {
        self.editor_tabs
            .get(self.active_editor_tab)
            .map(|t| t.core.id.0)
    }

    pub(super) fn active_is_query(&self) -> bool {
        self.active_tab_id()
            .is_some_and(|id| !self.tab_kinds.contains_key(&id))
    }

    pub(super) fn engine_of(&self, profile_id: &str) -> Option<DbEngine> {
        self.profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| rt.profile.config.engine)
    }

    /// Connection that actions without an explicit target apply to.
    pub(super) fn context_profile_id(&self) -> Option<String> {
        self.editor_tabs
            .get(self.active_editor_tab)
            .and_then(|t| t.core.profile_id.clone())
            .or_else(|| self.active_profile_id.clone())
            .or_else(|| {
                self.profiles
                    .iter()
                    .find(|p| p.is_connected())
                    .map(|p| p.profile.id.clone())
            })
    }

    /// Append a tab and make it active.
    pub(super) fn push_tab(
        &mut self,
        title: String,
        profile_id: Option<String>,
        kind: Option<TabKind>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = EditorTabId(self.next_editor_tab_id);
        self.next_editor_tab_id += 1;
        let editor = cx.new(|cx| SqlEditorState::new(cx.focus_handle(), ""));
        self.editor_tabs.push(EditorTab::new(
            EditorTabCore::new(id, title, profile_id),
            editor,
        ));
        self.tab_extras.insert(id.0, TabExtras::new(cx));
        if let Some(kind) = kind {
            self.tab_kinds.insert(id.0, kind);
        }
        self.activate_tab(self.editor_tabs.len() - 1);
        self.sync_editor_schema_caches(cx);
        cx.notify();
        id.0
    }

    pub(super) fn open_new_editor_tab(&mut self, cx: &mut Context<Self>) {
        let bound = self.context_profile_id();
        let title = format!("Query {}", self.next_query_number);
        self.next_query_number += 1;
        let id = self.push_tab(title, bound, None, cx);
        if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == id) {
            tab.core.auto_title = true;
        }
    }

    /// Visible title of the tab at `index`. An unnamed query tab is named
    /// after its connection (`crm_emi_dev`, then `crm_emi_dev 2`, ...), like
    /// DBeaver; anything else keeps its own title.
    pub(super) fn tab_display_title(&self, index: usize) -> String {
        let Some(tab) = self.editor_tabs.get(index) else {
            return String::new();
        };
        let name_of = |t: &EditorTab| {
            t.core
                .auto_title
                .then(|| t.core.profile_id.as_deref())
                .flatten()
                .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
                .map(|rt| rt.profile.name.clone())
        };
        let Some(name) = name_of(tab) else {
            return tab.core.title.clone();
        };
        let nth = self.editor_tabs[..index]
            .iter()
            .filter(|t| name_of(t).as_deref() == Some(name.as_str()))
            .count();
        if nth == 0 {
            name
        } else {
            format!("{name} {}", nth + 1)
        }
    }

    pub(super) fn open_query_with_sql(
        &mut self,
        profile_id: String,
        sql: &str,
        cx: &mut Context<Self>,
    ) {
        self.open_new_editor_tab(cx);
        self.bind_active_tab_profile(profile_id, cx);
        if let Some(tab) = self.editor_tabs.get(self.active_editor_tab) {
            tab.editor.update(cx, |editor, cx| {
                editor.replace_all(sql);
                cx.notify();
            });
        }
    }

    pub(super) fn duplicate_active_tab(&mut self, cx: &mut Context<Self>) {
        if !self.active_is_query() {
            return;
        }
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let sql = tab.editor.read(cx).text();
        let profile = tab.core.profile_id.clone();
        self.open_new_editor_tab(cx);
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            tab.core.profile_id = profile;
            tab.editor.update(cx, |editor, cx| {
                editor.replace_all(&sql);
                cx.notify();
            });
        }
        self.sync_editor_schema_caches(cx);
    }

    pub(super) fn activate_tab(&mut self, index: usize) {
        self.active_editor_tab = index;
        // The path bar and tab-local inputs belong to the tab being left.
        self.file_dialog = None;
        if matches!(
            self.active_field,
            ActiveField::ParamField(_)
                | ActiveField::TableFilter
                | ActiveField::ErFilter
                | ActiveField::MonitorFilter
                | ActiveField::SqlFilePath
                | ActiveField::SchemaFilter
        ) {
            self.active_field = ActiveField::None;
        }
        if let Some(profile) = self
            .editor_tabs
            .get(index)
            .and_then(|t| t.core.profile_id.clone())
        {
            self.active_profile_id = Some(profile);
        }
        self.focus_editor = true;
    }

    /// Drop a tab without any session or transaction handling.
    pub(super) fn remove_tab_at(&mut self, index: usize) {
        if index >= self.editor_tabs.len() {
            return;
        }
        let removed = self.editor_tabs.remove(index);
        self.tab_extras.remove(&removed.core.id.0);
        self.tab_kinds.remove(&removed.core.id.0);
        let mut active = self.active_editor_tab;
        if index < active {
            active -= 1;
        }
        self.activate_tab(active.min(self.editor_tabs.len().saturating_sub(1)));
    }

    pub(super) fn run_editor_smart(&mut self, cx: &mut Context<Self>) {
        let has_selection = self
            .editor_tabs
            .get(self.active_editor_tab)
            .is_some_and(|t| !t.editor.read(cx).selection_range().is_empty());
        let scope = if has_selection {
            RunScope::Selection
        } else {
            RunScope::AtCursor
        };
        self.run_active_editor(scope, cx);
    }

    // =========================================================================
    // Rendering
    // =========================================================================

    pub(super) fn render_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let body = match self.active_tab_id() {
            None => self.render_welcome(cx),
            Some(id) => match self.tab_kinds.get(&id) {
                None => self.render_query_view(cx),
                Some(TabKind::Table(table)) => self.render_table_tab(id, table, cx),
                Some(_) => self.render_tool_tab(id, cx),
            },
        };
        div()
            .relative()
            .flex()
            .flex_1()
            .flex_col()
            .min_w(px(0.0))
            .h_full()
            .bg(t.bg_panel)
            .child(self.render_tab_strip(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(body),
            )
            .children(self.render_tab_modals(cx))
            .into_any_element()
    }

    fn render_tab_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let mut strip = div()
            .id("tab-strip")
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .h(px(t.toolbar_height))
            .pr(px(t.spacing_sm))
            .overflow_x_scroll()
            .bg(t.bg_app)
            .border_b_1()
            .border_color(t.line);

        for (index, tab) in self.editor_tabs.iter().enumerate() {
            let id = tab.core.id.0;
            let active = index == self.active_editor_tab;
            let (icon, dirty) = match self.tab_kinds.get(&id) {
                None => (IconName::Code, tab.editor.read(cx).is_dirty()),
                Some(TabKind::Table(table)) => (
                    match table.kind {
                        ObjectKind::Table => IconName::Table,
                        ObjectKind::View | ObjectKind::MaterializedView => IconName::Eye,
                        ObjectKind::Function | ObjectKind::Procedure => IconName::Function,
                    },
                    false,
                ),
                Some(TabKind::Er(_)) => (IconName::Diagram, false),
                Some(TabKind::Monitor(_)) => (IconName::Monitor, false),
                Some(TabKind::Diff(_)) => (IconName::Diff, false),
            };
            let title = if dirty {
                format!("{} •", self.tab_display_title(index))
            } else {
                self.tab_display_title(index)
            };
            let group = gpui::SharedString::from(format!("tab-{id}"));
            let hover_bg = t.bg_hover;

            let close = div()
                .id(("tab-close", id))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(TAB_CLOSE_SIZE))
                .rounded(px(t.radius_sm))
                .when(!active, |d| {
                    d.opacity(0.0)
                        .group_hover(group.clone(), |s| s.opacity(1.0))
                })
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _window, cx| {
                        cx.stop_propagation();
                        if let Some(index) = this.tab_index(id) {
                            this.close_editor_tab(index, cx);
                        }
                    }),
                )
                .child(Icon::muted(IconName::Close, t).size(TAB_CLOSE_ICON));

            strip = strip.child(
                div()
                    .id(("workspace-tab", id))
                    .group(group.clone())
                    .relative()
                    .flex()
                    .flex_none()
                    .flex_row()
                    .items_center()
                    .gap(px(t.spacing_sm))
                    .h_full()
                    .max_w(px(TAB_MAX_WIDTH))
                    .pl(px(t.spacing_md))
                    .pr(px(t.spacing_sm))
                    .border_r_1()
                    .border_color(t.line)
                    .text_style(&::tokens::TEXT_BODY, t)
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.bg_panel)
                            .text_color(t.ink)
                            .font_weight(FontWeight::MEDIUM)
                            // The active-tab indicator.
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(px(TAB_INDICATOR_HEIGHT))
                                    .bg(t.accent),
                            )
                    })
                    .when(!active, |d| {
                        d.text_color(t.ink_muted).hover(move |s| s.bg(hover_bg))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _window, cx| {
                            if let Some(index) = this.tab_index(id) {
                                this.activate_tab(index);
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _ev, _window, cx| {
                            if let Some(index) = this.tab_index(id) {
                                this.close_editor_tab(index, cx);
                            }
                        }),
                    )
                    .child(Icon::new(icon, if active { t.accent } else { t.ink_muted }).small())
                    .child(div().min_w_0().truncate().child(title))
                    .child(close),
            );
        }

        strip
            .child(
                div().flex_none().px(px(t.spacing_xs)).child(
                    icon_button("btn-new-sql-tab", IconName::Plus, ButtonVariant::Ghost, t)
                        .tooltip(tooltip("New query  Alt N"))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.run_command(UiCommand::NewQuery { profile_id: None }, window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let first_launch = self.profiles.is_empty();
        let (title, text) = if first_launch {
            (
                "Connect to a database",
                "PostgreSQL, MySQL and SQLite are supported.",
            )
        } else {
            (
                "No tab open",
                "Open a table from the sidebar, or start a new query.",
            )
        };

        let mut actions = div().flex().flex_row().gap(px(t.spacing_sm));
        actions = if first_launch {
            actions
                .child(
                    button_with_icon(
                        "welcome-new-connection",
                        IconName::Plus,
                        "New connection",
                        ButtonVariant::Primary,
                        t,
                    )
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.open_new_profile_form(window, cx);
                    })),
                )
                .child(
                    button_with_icon(
                        "welcome-open-sqlite",
                        IconName::FolderOpen,
                        "Open SQLite file",
                        ButtonVariant::Secondary,
                        t,
                    )
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.open_new_profile_form(window, cx);
                        if let Some(form) = &mut this.profile_form {
                            form.switch_engine(DbEngine::Sqlite);
                        }
                    })),
                )
        } else {
            actions.child(
                button_with_icon(
                    "welcome-new-query",
                    IconName::Plus,
                    "New query",
                    ButtonVariant::Primary,
                    t,
                )
                .on_click(cx.listener(|this, _ev, window, cx| {
                    this.run_command(UiCommand::NewQuery { profile_id: None }, window, cx);
                })),
            )
        };

        let mut shortcuts = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_sm))
            .w(px(t.sidebar_width));
        for (label, keys) in [
            ("Search everything", "Ctrl K"),
            ("New query", "Alt N"),
            ("Run statement", "Ctrl ↵"),
            ("Toggle sidebar", "Ctrl B"),
        ] {
            shortcuts = shortcuts.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_style(&::tokens::TEXT_SMALL, t)
                    .text_color(t.ink_muted)
                    .child(label)
                    .child(kbd_hint(keys, t)),
            );
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(t.spacing_sm))
            .bg(t.bg_panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(t.spacing_2xl + t.spacing_lg))
                    .rounded(px(t.radius_lg))
                    .bg(t.bg_raised)
                    .border_1()
                    .border_color(t.line)
                    .child(Icon::muted(IconName::Database, t).size(t.spacing_xl)),
            )
            .child(
                div()
                    .pt(px(t.spacing_sm))
                    .text_style(&::tokens::TEXT_TITLE, t)
                    .text_color(t.ink)
                    .child(title),
            )
            .child(
                div()
                    .pb(px(t.spacing_sm))
                    .text_style(&::tokens::TEXT_BODY, t)
                    .text_color(t.ink_muted)
                    .child(text),
            )
            .child(actions)
            .child(div().pt(px(t.spacing_lg)).child(shortcuts))
            .into_any_element()
    }

    fn render_query_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return div().into_any_element();
        };
        let editor_read = tab.editor.read(cx);
        let cursor_pos = editor_read.cursor_local_position();
        let editor_width = editor_read.viewport_pixel_width();

        let bound = tab
            .core
            .profile_id
            .as_deref()
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid));
        let context_label = bound.map_or_else(
            || "Select connection".to_string(),
            |rt| {
                let database = &rt.profile.config.database;
                if database.is_empty() {
                    rt.profile.name.clone()
                } else {
                    format!("{} · {database}", rt.profile.name)
                }
            },
        );

        let view_for_toolbar = cx.entity().clone();
        let toolbar = render_editor_toolbar(
            &tab.core,
            &context_label,
            bound.map(|rt| rt.is_connected()),
            t,
            move |action, window, cx| {
                view_for_toolbar.update(cx, |this, cx| match action {
                    EditorToolbarAction::Run => this.run_command(UiCommand::Run, window, cx),
                    EditorToolbarAction::RunMenu(at) => this.open_menu(at, this.run_menu(), cx),
                    EditorToolbarAction::Format => {
                        this.run_command(UiCommand::Format, window, cx);
                    }
                    EditorToolbarAction::MoreMenu(at) => {
                        this.open_menu(at, this.query_more_menu(), cx);
                    }
                    EditorToolbarAction::ConnectionMenu(at) => {
                        this.open_menu(at, this.connection_picker_menu(), cx);
                    }
                });
            },
        );

        let options: Vec<ConnectionOption> = self
            .profiles
            .iter()
            .map(|rt| ConnectionOption {
                id: rt.profile.id.clone(),
                label: rt.profile.name.clone(),
                connected: rt.is_connected(),
            })
            .collect();
        let view_for_picker = cx.entity().clone();
        let banner =
            render_connection_picker_banner(&tab.core, &options, t, move |pid, _window, cx| {
                view_for_picker.update(cx, |this, cx| this.bind_active_tab_profile(pid, cx));
            });

        let view_for_editor = cx.entity().clone();
        let view_for_completion = cx.entity().clone();
        let editor_el = SqlEditorElement::new(
            ("sql-editor", tab.core.id.0),
            tab.editor.clone(),
            move |action, window, cx| {
                view_for_editor.update(cx, |this, cx| {
                    this.handle_editor_action(action, window, cx);
                });
            },
        )
        .on_completion_key(move |key, _window, cx| {
            view_for_completion.update(cx, |this, cx| this.handle_completion_key(key, cx))
        })
        .with_tokens(self.tokens.clone());

        let mut editor_pane = div()
            .relative()
            .flex()
            .flex_1()
            .min_h(px(80.0))
            .w_full()
            .bg(t.bg_panel)
            .child(editor_el);

        if tab.core.autocomplete.is_open() {
            let view_for_ac = cx.entity().clone();
            let popup = render_autocomplete_popup(
                &tab.core.autocomplete,
                t,
                &self.autocomplete_scroll,
                move |idx, _window, cx| {
                    view_for_ac.update(cx, |this, cx| this.accept_active_autocomplete(idx, cx));
                },
            );
            let popup_top = cursor_pos.map_or(px(36.0), |p| px((f32::from(p.y) + 22.0).max(24.0)));
            // 368 = popup width plus a margin, so it never runs off the right edge.
            let max_left = (f32::from(editor_width) - 368.0).max(48.0);
            let popup_left =
                cursor_pos.map_or(px(64.0), |p| px(f32::from(p.x).clamp(48.0, max_left)));
            editor_pane = editor_pane.child(
                div()
                    .absolute()
                    .top(popup_top)
                    .left(popup_left)
                    .child(popup),
            );
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(toolbar)
            .when_some(self.file_dialog.as_ref(), |col, dialog| {
                col.child(self.render_file_path_bar(dialog, cx))
            })
            .child(banner)
            .child(editor_pane)
            .child(self.render_results(tab, cx))
            .into_any_element()
    }

    fn render_results(&self, tab: &EditorTab, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let tab_id = tab.core.id.0;
        let Some(extras) = self.tab_extras.get(&tab_id) else {
            return div().into_any_element();
        };
        let has_plan = extras.explain.is_some();
        if tab.core.result_tabs.is_empty() && !has_plan {
            return div()
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(t.spacing_sm))
                .h(px(RESULTS_HEADER_HEIGHT))
                .w_full()
                .px(px(t.spacing_md))
                .border_t_1()
                .border_color(t.line)
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(t.ink_faint)
                .child("Run a query to see results")
                .child(kbd_hint("Ctrl ↵", t))
                .into_any_element();
        }
        let view = match extras.results_view {
            ResultsView::Plan if !has_plan => ResultsView::Results,
            view => view,
        };

        let mut header = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_lg))
            .h(px(RESULTS_HEADER_HEIGHT))
            .w_full()
            .px(px(t.spacing_md))
            .border_b_1()
            .border_color(t.line)
            .text_style(&::tokens::TEXT_SMALL, t);
        let mut sections = vec![
            (ResultsView::Results, "Results"),
            (ResultsView::Messages, "Messages"),
        ];
        if has_plan {
            sections.push((ResultsView::Plan, "Plan"));
        }
        for (index, (section, label)) in sections.into_iter().enumerate() {
            let active = section == view;
            let hover_fg = t.ink;
            header = header.child(
                div()
                    .id(("results-section", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .h_full()
                    .border_b_2()
                    .border_color(if active {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .when(active, |d| d.font_weight(FontWeight::MEDIUM))
                    .text_color(if active { t.ink } else { t.ink_muted })
                    .cursor_pointer()
                    .when(!active, |d| d.hover(move |s| s.text_color(hover_fg)))
                    .child(label)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        if let Some(extras) = this.tab_extras.get_mut(&tab_id) {
                            extras.results_view = section;
                        }
                        cx.notify();
                    })),
            );
        }

        // One pill per statement of a script run.
        if view == ResultsView::Results && tab.core.result_tabs.len() > 1 {
            let mut pills = div()
                .id("result-pills")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(t.spacing_xs))
                .min_w_0()
                .overflow_x_scroll();
            for (index, result) in tab.core.result_tabs.iter().enumerate() {
                let active = index == tab.core.active_result_tab;
                let hover_bg = t.bg_hover;
                pills = pills.child(
                    div()
                        .id(("res-tab-btn", result.id))
                        .flex_none()
                        .px(px(t.spacing_sm))
                        .py(px(t.spacing_xs / 2.0))
                        .rounded(px(t.radius_sm))
                        .text_color(if active { t.accent } else { t.ink_muted })
                        .cursor_pointer()
                        .when(active, |d| d.bg(t.accent_soft))
                        .when(!active, |d| d.hover(move |s| s.bg(hover_bg)))
                        .child(format!("{} ({})", result.title, result.summary_badge()))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.sync_result_tab_to_grid(tab_id, index, cx);
                        })),
                );
            }
            header = header.child(pills);
        }

        header = header.child(self.render_results_meta(tab, extras, cx));

        let body = match view {
            ResultsView::Plan => match &extras.explain {
                Some(session) => {
                    let entity = cx.entity().clone();
                    render_explain_view(&session.view, t, move |action, _window, cx| {
                        entity.update(cx, |this, cx| {
                            this.handle_explain_action(tab_id, action, cx);
                        });
                    })
                }
                None => div().into_any_element(),
            },
            ResultsView::Messages => self.render_messages(&tab.core.result_tabs),
            ResultsView::Results => match tab.core.active_result() {
                None => div()
                    .p(px(t.spacing_md))
                    .text_style(&::tokens::TEXT_SMALL, t)
                    .text_color(t.ink_faint)
                    .child("Nothing has been run in this tab yet.")
                    .into_any_element(),
                Some(result) => self.render_result_body(tab_id, result, cx),
            },
        };

        let height = if view == ResultsView::Plan {
            PLAN_HEIGHT
        } else {
            RESULTS_HEIGHT
        };
        div()
            .flex()
            .flex_col()
            .h(px(height))
            .min_h(px(RESULTS_HEADER_HEIGHT))
            .w_full()
            .bg(t.bg_panel)
            .border_t_1()
            .border_color(t.line)
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .child(body),
            )
            .into_any_element()
    }

    /// Right side of the results header: row count, timing and actions that only
    /// make sense once there is a result.
    fn render_results_meta(
        &self,
        tab: &EditorTab,
        extras: &TabExtras,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let tab_id = tab.core.id.0;
        let mut meta = div()
            .ml_auto()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .text_color(t.ink_faint);
        let Some(result) = tab.core.active_result() else {
            return meta.into_any_element();
        };
        let rows = result.table.row_count();
        let elapsed = result
            .elapsed_ms
            .map(|ms| format!(" · {ms:.0} ms"))
            .unwrap_or_default();
        let running = matches!(
            result.status,
            ResultTabStatus::Pending | ResultTabStatus::Running | ResultTabStatus::Streaming
        );
        let text = match result.status {
            ResultTabStatus::Pending | ResultTabStatus::Running => "Running…".to_string(),
            ResultTabStatus::Streaming => format!("{rows} rows loaded, more on scroll{elapsed}"),
            ResultTabStatus::Cancelled => "Cancelled".to_string(),
            ResultTabStatus::Error => "Error".to_string(),
            ResultTabStatus::Finished if result.table.col_count() > 0 => {
                format!("{}{elapsed}", row_count_label(rows))
            }
            ResultTabStatus::Finished => elapsed.trim_start_matches(" · ").to_string(),
        };
        meta = meta.child(
            div()
                .when(result.status == ResultTabStatus::Error, |d| {
                    d.text_color(t.danger)
                })
                .child(text),
        );

        if running {
            meta = meta.child(
                button_with_icon(
                    "btn-cancel-query",
                    IconName::Stop,
                    "Cancel",
                    ButtonVariant::Secondary,
                    t,
                )
                .h(px(t.control_height_compact))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.handle_grid_toolbar_action(
                        tab_id,
                        GridPanelToolbarAction::CancelQuery,
                        cx,
                    );
                })),
            );
        }
        if result.table.col_count() > 0 {
            let selected = extras.grid_state.read(cx).selected_cell().is_some();
            if selected && extras.grid_panel.edit.is_none() {
                meta = meta.child(
                    icon_button("btn-inspect-cell", IconName::Eye, ButtonVariant::Ghost, t)
                        .tooltip(tooltip("Inspect cell"))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.handle_grid_toolbar_action(
                                tab_id,
                                GridPanelToolbarAction::OpenValueViewer,
                                cx,
                            );
                        })),
                );
            }
            meta = meta.child(
                button_with_icon(
                    "btn-export-result",
                    IconName::Export,
                    "Export",
                    ButtonVariant::Secondary,
                    t,
                )
                .h(px(t.control_height_compact))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.open_export_for_query_result(tab_id, cx);
                })),
            );
        }
        meta.into_any_element()
    }

    /// Body of one result: its error, its outcome message, or its rows.
    pub(super) fn render_result_body(
        &self,
        tab_id: u64,
        result: &QueryResultTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let message = |text: String, color: gpui::Hsla| {
            div()
                .p(px(t.spacing_md))
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(color)
                .child(text)
        };

        if result.status == ResultTabStatus::Error {
            let error = result
                .error
                .clone()
                .unwrap_or_else(|| "Query failed".into());
            let copy = error.clone();
            return div()
                .id("result-error")
                .flex()
                .flex_col()
                .items_start()
                .gap(px(t.spacing_sm))
                .size_full()
                .overflow_y_scroll()
                .p(px(t.spacing_md))
                .child(
                    div()
                        .w_full()
                        .text_style(&::tokens::TEXT_CODE, t)
                        .text_color(t.danger)
                        .child(format!("ERROR: {error}")),
                )
                .child(
                    button_with_icon(
                        "btn-copy-error",
                        IconName::Copy,
                        "Copy message",
                        ButtonVariant::Secondary,
                        t,
                    )
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        this.notice = "Error message copied".into();
                        cx.notify();
                    })),
                )
                .into_any_element();
        }

        if result.table.col_count() == 0 {
            return match result.status {
                ResultTabStatus::Cancelled => message("Query cancelled.".into(), t.ink_faint),
                ResultTabStatus::Finished => message(
                    result.affected_rows.map_or_else(
                        || "✓ Statement executed.".to_string(),
                        |n| format!("✓ {n} row(s) affected."),
                    ),
                    t.add_ink,
                ),
                _ => message("Executing statement…".into(), t.ink_faint),
            }
            .into_any_element();
        }

        self.render_grid_area(tab_id, cx)
    }

    /// The result grid with its editing toolbar, banners and value viewer.
    fn render_grid_area(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let Some(extras) = self.tab_extras.get(&tab_id) else {
            return div().into_any_element();
        };
        let grid_read = extras.grid_state.read(cx);
        let selected_cell = grid_read.selected_cell();
        let memory_status = grid_read.memory_status();

        // Editing controls appear only for results that can be edited.
        let toolbar = (extras.grid_panel.edit.is_some()
            || !matches!(memory_status, MemoryStatus::Normal))
        .then(|| {
            let view = cx.entity().clone();
            render_grid_toolbar(
                &extras.grid_panel,
                selected_cell,
                false,
                memory_status,
                t,
                move |action, _window, cx| {
                    view.update(cx, |this, cx| {
                        this.handle_grid_toolbar_action(tab_id, action, cx);
                    });
                },
            )
        });

        let view_rls_rb = cx.entity().clone();
        let view_rls_dismiss = cx.entity().clone();
        let rls_banner = render_rls_error_banner(
            &extras.grid_panel,
            t,
            move |_window, cx| {
                view_rls_rb.update(cx, |this, cx| {
                    this.handle_grid_toolbar_action(
                        tab_id,
                        GridPanelToolbarAction::RollbackLocal,
                        cx,
                    );
                });
            },
            move |_window, cx| {
                view_rls_dismiss.update(cx, |this, cx| {
                    if let Some(ex) = this.tab_extras.get_mut(&tab_id) {
                        ex.grid_panel.dismiss_rls_banner();
                    }
                    cx.notify();
                });
            },
        );

        let view_grid = cx.entity().clone();
        let grid_el = VirtualGridElement::new(
            ("result-virtual-grid", tab_id),
            extras.grid_state.clone(),
            move |action, _window, cx| {
                view_grid.update(cx, |this, cx| this.handle_grid_action(tab_id, action, cx));
            },
        )
        .with_tokens(self.tokens.clone());
        let mut grid_row = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .child(div().flex_1().min_w(px(0.0)).h_full().child(grid_el));

        if let Some(ref viewer) = extras.grid_panel.value_viewer {
            let view_copy = cx.entity().clone();
            let view_close = cx.entity().clone();
            let panel = render_value_viewer_panel(
                viewer,
                t,
                move |text, _window, cx| {
                    view_copy.update(cx, |this, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        this.notice = "Cell value copied".into();
                        cx.notify();
                    });
                },
                move |_window, cx| {
                    view_close.update(cx, |this, cx| {
                        if let Some(ex) = this.tab_extras.get_mut(&tab_id) {
                            ex.grid_panel.close_value_viewer();
                        }
                        cx.notify();
                    });
                },
            );
            grid_row = grid_row.child(div().w(px(VALUE_VIEWER_WIDTH)).h_full().child(panel));
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .children(toolbar)
            .child(rls_banner)
            .child(grid_row)
            .into_any_element()
    }

    fn render_messages(&self, results: &[QueryResultTab]) -> AnyElement {
        let t = &self.tokens;
        let mut list = div()
            .id("result-messages")
            .flex()
            .flex_col()
            .gap(px(t.spacing_sm))
            .size_full()
            .overflow_y_scroll()
            .p(px(t.spacing_md))
            .text_style(&::tokens::TEXT_CODE_SMALL, t);
        for result in results {
            let (line, color) = match (&result.status, &result.error) {
                (_, Some(error)) => (format!("ERROR: {error}"), t.danger),
                _ => {
                    let elapsed = result
                        .elapsed_ms
                        .map(|ms| format!(" in {ms:.1} ms"))
                        .unwrap_or_default();
                    (format!("{}{elapsed}", result.summary_badge()), t.ink_muted)
                }
            };
            let sql: String = result
                .sql
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .child(div().text_color(color).child(line))
                    .child(div().text_color(t.ink_faint).truncate().child(sql)),
            );
        }
        list.into_any_element()
    }

    /// Dialogs that belong to the active tab and cover the workspace.
    fn render_tab_modals(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = &self.tokens;
        let mut out = Vec::new();
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return out;
        };
        let tab_id = tab.core.id.0;
        // The scrim keeps clicks and scrolling from reaching the editor or grid.
        let backdrop = |modal: AnyElement| modal_scrim(t).child(modal).into_any_element();

        if let Some(extras) = self.tab_extras.get(&tab_id)
            && extras.grid_panel.review_sql_open
        {
            let view_commit = cx.entity().clone();
            let view_back = cx.entity().clone();
            out.push(backdrop(
                render_review_sql_modal(
                    &extras.grid_panel,
                    t,
                    move |_window, cx| {
                        view_commit
                            .update(cx, |this, cx| this.confirm_grid_review_commit(tab_id, cx));
                    },
                    move |_window, cx| {
                        view_back.update(cx, |this, cx| this.close_grid_review_modal(tab_id, cx));
                    },
                )
                .into_any_element(),
            ));
        }

        if let Some(ref form) = tab.core.pending_param_form {
            let view = cx.entity().clone();
            out.push(render_param_form(form, t, move |action, window, cx| {
                view.update(cx, |this, cx| {
                    this.handle_param_form_action(action, window, cx);
                });
            }));
        }

        if let Some(ref dialog) = tab.core.pending_unsafe_confirm {
            let view_confirm = cx.entity().clone();
            let view_cancel = cx.entity().clone();
            out.push(backdrop(
                render_unsafe_dml_dialog(
                    dialog,
                    t,
                    move |_window, cx| {
                        view_confirm.update(cx, |this, cx| this.confirm_unsafe_dml(cx));
                    },
                    move |_window, cx| {
                        view_cancel.update(cx, |this, cx| this.cancel_unsafe_dml(cx));
                    },
                )
                .into_any_element(),
            ));
        }
        out
    }
}
