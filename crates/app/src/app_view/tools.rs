//! Phase 7 tool views (EXPLAIN, monitor, schema diff, ER diagram) wired into
//! the shell.
//!
//! Each tool keeps its own pure state in its `*_ui` module; this file only
//! routes actions and runtime events and issues `RuntimeCommand`s. ER, monitor
//! and diff are workspace tabs; EXPLAIN is the "Plan" view of a query tab.

use std::time::Duration;

use gpui::{
    AnyElement, AppContext, Context, Entity, IntoElement, KeyDownEvent, ParentElement, Styled,
    Window, div, px,
};
use ui_kit::er_canvas::ErCanvasState;

use db_core::driver::{DbEngine, TextQueryOptions, TextResult};
use db_core::schema::ObjectKind;

use crate::diff_ui::{
    DiffEffect, DiffEndpointChoice, DiffViewAction, render_diff_view,
};
use crate::editor_tab::{ExecutionPlan, RunScope, plan_execution};
use crate::er_ui::{
    ErViewAction, ErViewEffect, ErViewState, apply_er_filter_change, apply_er_view_action,
    render_er_view,
};
use crate::grid_panel::{SEARCH_PATH_NAMES_SQL, SearchPathNames, changes_catalog};
use crate::explain_ui::{
    ExplainActionOutcome, ExplainViewAction, ExplainViewState,
};
use crate::monitor_ui::{MonitorAction, MonitorViewState, render_monitor_view};
use crate::runtime::{RuntimeCommand, RuntimeEvent};
use crate::schema_tree::{NodeTarget, parse_node_id};

use super::sidebar::split_node_id;
use super::table_tab::TableSection;
use super::workspace::{ResultsView, TabKind};
use super::{ActiveField, InvokeDbView, typed_text};

pub(super) struct ExplainSession {
    profile_id: String,
    pub view: ExplainViewState,
}

pub(super) struct ErSession {
    pub view: ErViewState,
    canvas: Entity<ErCanvasState>,
}

/// How often the auto-refresh timer checks whether a monitor refresh is due.
const MONITOR_TICK: Duration = Duration::from_millis(500);

/// Bookkeeping shared by the tool views.
#[derive(Default)]
pub(super) struct ToolViews {
    next_request_id: u64,
}

impl ToolViews {
    fn next_request_id(&mut self) -> u64 {
        self.next_request_id += 1;
        self.next_request_id
    }
}

impl InvokeDbView {
    /// `profile_id` (or the context connection), only when it is connected.
    fn connected_profile(&mut self, profile_id: Option<String>) -> Option<(String, DbEngine)> {
        let found = profile_id
            .or_else(|| self.context_profile_id())
            .and_then(|id| {
                self.profiles
                    .iter()
                    .find(|p| p.profile.id == id && p.is_connected() && !p.connecting)
                    .map(|rt| (id.clone(), rt.profile.config.engine))
            });
        if found.is_none() {
            self.notice = "Cannot open: connect a database first".into();
        }
        found
    }

    /// Request the tables of `schema` unless a load is already in flight.
    pub(super) fn request_schema_tables(&mut self, profile_id: &str, schema: &str) {
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        rt.loading_schemas.insert(schema.to_string());
        let _ = self.runtime.try_send(RuntimeCommand::LoadSchemaTables {
            profile_id: profile_id.to_string(),
            schema: schema.to_string(),
        });
    }

    // ------------------------------------------------- PostgreSQL search_path

    /// Ask the server which schema each unqualified table name leads to.
    pub(super) fn request_search_path_names(&mut self, profile_id: &str) {
        if self.engine_of(profile_id) != Some(DbEngine::Postgres) {
            return;
        }
        let request_id = self.tools.next_request_id();
        self.name_lookups
            .insert(request_id, profile_id.to_string());
        let _ = self.runtime.try_send(RuntimeCommand::RunToolQuery {
            request_id,
            profile_id: profile_id.to_string(),
            sql: SEARCH_PATH_NAMES_SQL.to_string(),
            opts: TextQueryOptions {
                max_rows: 200_000,
                rollback_after: false,
            },
        });
    }

    fn on_search_path_names(&mut self, profile_id: &str, result: &Result<TextResult, String>) {
        let names = match result {
            Ok(result) => SearchPathNames::from_rows(&result.rows),
            Err(error) => {
                self.notice = format!(
                    "Could not read search_path ({error}); queries without a schema are read-only"
                );
                return;
            }
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        // Editing needs the columns and keys of every schema a name can lead to.
        let missing: Vec<String> = names
            .schemas()
            .into_iter()
            .filter(|s| !rt.loaded_schemas.contains(*s) && !rt.loading_schemas.contains(*s))
            .map(str::to_string)
            .collect();
        for schema in missing {
            self.request_schema_tables(profile_id, &schema);
        }
        if let Some(rt) = self.profile_mut(profile_id) {
            rt.search_path_names = Some(names);
        }
    }

    /// Tables may have been created, dropped or renamed: look the names up again.
    pub(super) fn after_statement(&mut self, tab_id: u64, result_tab_id: u64) {
        let changed = self.tab_index(tab_id).and_then(|index| {
            let core = &self.editor_tabs[index].core;
            let result = core.result_tabs.iter().find(|r| r.id == result_tab_id)?;
            changes_catalog(&result.sql)
                .then(|| core.profile_id.clone())
                .flatten()
        });
        if let Some(profile_id) = changed {
            self.request_search_path_names(&profile_id);
        }
    }

    // ---------------------------------------------------------------- EXPLAIN

    /// Statement the EXPLAIN button applies to: the selection, else the one at the cursor.
    fn editor_statement_for_explain(&self, cx: &Context<Self>) -> Option<String> {
        let tab = self.editor_tabs.get(self.active_editor_tab)?;
        let editor = tab.editor.read(cx);
        if let Some(selected) = editor.selected_text()
            && !selected.trim().is_empty()
        {
            return Some(selected);
        }
        match plan_execution(editor, RunScope::AtCursor) {
            ExecutionPlan::Empty => None,
            ExecutionPlan::Ready(statements)
            | ExecutionPlan::NeedsUnsafeDmlConfirmation { statements, .. } => {
                statements.into_iter().next().map(|s| s.sql)
            }
        }
    }

    /// Open the plan viewer for the active editor tab and run an *estimate*.
    /// Analyze (which executes the statement) always needs an explicit Run.
    pub(super) fn open_explain(&mut self, cx: &mut Context<Self>) {
        let bound = self
            .editor_tabs
            .get(self.active_editor_tab)
            .and_then(|t| t.core.profile_id.clone());
        let Some((profile_id, engine)) = bound.and_then(|pid| {
            self.profiles
                .iter()
                .find(|p| p.profile.id == pid && p.is_connected() && !p.connecting)
                .map(|p| (pid.clone(), p.profile.config.engine))
        }) else {
            self.notice = "Bind this SQL tab to a connected profile to use EXPLAIN".into();
            cx.notify();
            return;
        };
        let Some(statement) = self.editor_statement_for_explain(cx) else {
            self.notice = "No SQL statement to explain".into();
            cx.notify();
            return;
        };

        let Some(tab_id) = self.active_tab_id() else {
            return;
        };
        let mut view = ExplainViewState::new(engine);
        let request_id = self.tools.next_request_id();
        match view.begin_command(&statement, request_id, &profile_id) {
            Ok(command) => {
                let _ = self.runtime.try_send(command);
            }
            Err(error) => self.notice = error,
        }
        if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
            extras.explain = Some(ExplainSession { profile_id, view });
            extras.results_view = ResultsView::Plan;
        }
        cx.notify();
    }

    pub(super) fn handle_explain_action(
        &mut self,
        tab_id: u64,
        action: ExplainViewAction,
        cx: &mut Context<Self>,
    ) {
        let request_id = self.tools.next_request_id();
        let Some(extras) = self.tab_extras.get_mut(&tab_id) else {
            return;
        };
        let Some(session) = extras.explain.as_mut() else {
            return;
        };
        match session.view.apply_action(action) {
            ExplainActionOutcome::None => {}
            ExplainActionOutcome::RunRequested => {
                match session.view.rerun_command(request_id, &session.profile_id) {
                    Some(Ok(command)) => {
                        let _ = self.runtime.try_send(command);
                    }
                    Some(Err(error)) => self.notice = error,
                    None => self.notice = "Nothing to explain yet".into(),
                }
            }
            ExplainActionOutcome::CloseRequested => {
                extras.explain = None;
                extras.results_view = ResultsView::Results;
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------ Schema diff

    pub(super) fn open_schema_diff(&mut self, cx: &mut Context<Self>) {
        let existing = self.editor_tabs.iter().position(|tab| {
            matches!(self.tab_kinds.get(&tab.core.id.0), Some(TabKind::Diff(_)))
        });
        match existing {
            Some(index) => self.activate_tab(index),
            None => {
                self.push_tab(
                    "Schema diff".into(),
                    None,
                    Some(TabKind::Diff(Box::default())),
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn diff_endpoint_choices(&self) -> Vec<DiffEndpointChoice> {
        self.profiles
            .iter()
            .filter(|rt| rt.is_connected())
            .map(|rt| {
                let mut schemas: Vec<String> = rt
                    .schema_cache
                    .list_databases()
                    .iter()
                    .flat_map(|db| rt.schema_cache.list_schemas(&db.name))
                    .map(|s| s.name.clone())
                    .collect();
                schemas.sort();
                schemas.dedup();
                DiffEndpointChoice {
                    profile_id: rt.profile.id.clone(),
                    profile_name: rt.profile.name.clone(),
                    engine: rt.profile.config.engine,
                    schemas,
                }
            })
            .collect()
    }

    fn handle_diff_action(
        &mut self,
        tab_id: u64,
        action: DiffViewAction,
        cx: &mut Context<Self>,
    ) {
        let Some(TabKind::Diff(diff)) = self.tab_kinds.get_mut(&tab_id) else {
            return;
        };
        match diff.apply(action) {
            DiffEffect::None => {}
            DiffEffect::Load(requests) => {
                for request in requests {
                    self.request_schema_tables(&request.profile_id, &request.schema);
                }
            }
            DiffEffect::OpenInEditor {
                profile_id,
                title,
                sql,
                ..
            } => {
                self.open_new_editor_tab(cx);
                if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                    tab.core.profile_id = Some(profile_id);
                    tab.core.title = title;
                    tab.core.auto_title = false;
                    tab.editor.update(cx, |editor, cx| {
                        editor.replace_all(&sql);
                        cx.notify();
                    });
                }
                self.sync_editor_schema_caches(cx);
                self.notice = "Migration SQL opened. Review it before running.".into();
            }
            DiffEffect::Close => {
                if let Some(index) = self.tab_index(tab_id) {
                    self.close_editor_tab(index, cx);
                }
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------- ER diagram

    /// Schema an ER diagram targets without an explicit one: the selected tree
    /// node's, else `public`, else the first known schema.
    fn er_target_schema(&self, profile_id: &str, cx: &Context<Self>) -> Option<String> {
        let selected = self
            .tree_state
            .read(cx)
            .selected_id()
            .and_then(|id| split_node_id(id))
            .filter(|(owner, _)| *owner == profile_id)
            .and_then(|(_, node)| node.and_then(parse_node_id));
        match selected {
            Some(
                NodeTarget::Schema { schema, .. }
                | NodeTarget::Folder { schema, .. }
                | NodeTarget::Object { schema, .. }
                | NodeTarget::Column { schema, .. },
            ) => Some(schema),
            _ => {
                let rt = self.profiles.iter().find(|p| p.profile.id == profile_id)?;
                let names: Vec<&str> = rt
                    .schema_cache
                    .list_databases()
                    .iter()
                    .flat_map(|db| rt.schema_cache.list_schemas(&db.name))
                    .map(|s| s.name.as_str())
                    .collect();
                names
                    .iter()
                    .find(|n| **n == "public")
                    .or_else(|| names.first())
                    .map(|n| n.to_string())
            }
        }
    }

    pub(super) fn open_er_diagram(
        &mut self,
        profile_id: Option<String>,
        schema: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some((profile_id, _)) = self.connected_profile(profile_id) else {
            cx.notify();
            return;
        };
        let Some(schema) = schema.or_else(|| self.er_target_schema(&profile_id, cx)) else {
            self.notice = "Cannot open ER diagram: no schema found".into();
            cx.notify();
            return;
        };
        let existing = self.editor_tabs.iter().position(|tab| {
            tab.core.profile_id.as_deref() == Some(profile_id.as_str())
                && matches!(
                    self.tab_kinds.get(&tab.core.id.0),
                    Some(TabKind::Er(er)) if er.view.schema == schema
                )
        });
        if let Some(index) = existing {
            self.activate_tab(index);
            cx.notify();
            return;
        }
        let canvas = cx.new(|_| ErCanvasState::new());
        let tab_id = self.push_tab(
            format!("ER · {schema}"),
            Some(profile_id.clone()),
            Some(TabKind::Er(ErSession {
                view: ErViewState::new(schema.clone()),
                canvas,
            })),
            cx,
        );
        self.rebuild_er(tab_id, cx);
        let loaded = self
            .profiles
            .iter()
            .any(|p| p.profile.id == profile_id && p.loaded_schemas.contains(&schema));
        if !loaded {
            self.request_schema_tables(&profile_id, &schema);
        }
        cx.notify();
    }

    fn rebuild_er(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(profile_id) = self
            .tab_index(tab_id)
            .and_then(|i| self.editor_tabs[i].core.profile_id.clone())
        else {
            return;
        };
        let Some(TabKind::Er(er)) = self.tab_kinds.get_mut(&tab_id) else {
            return;
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        let loaded = rt.loaded_schemas.contains(&er.view.schema);
        let canvas = er.canvas.clone();
        canvas.update(cx, |canvas, cx| {
            er.view.rebuild(&rt.schema_cache, loaded, canvas);
            cx.notify();
        });
    }

    fn handle_er_action(
        &mut self,
        tab_id: u64,
        action: ErViewAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action != ErViewAction::FocusFilter && self.active_field == ActiveField::ErFilter {
            self.active_field = ActiveField::None;
        }
        let Some(profile_id) = self
            .tab_index(tab_id)
            .and_then(|i| self.editor_tabs[i].core.profile_id.clone())
        else {
            return;
        };
        let Some(TabKind::Er(er)) = self.tab_kinds.get_mut(&tab_id) else {
            return;
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        let canvas = er.canvas.clone();
        let effect = canvas.update(cx, |canvas, cx| {
            let effect = apply_er_view_action(&mut er.view, canvas, &rt.schema_cache, &action);
            cx.notify();
            effect
        });
        match effect {
            ErViewEffect::None => {}
            ErViewEffect::FocusFilter => {
                self.active_field = ActiveField::ErFilter;
                window.focus(&self.focus_handle);
            }
            ErViewEffect::LoadTables { schema } => {
                self.request_schema_tables(&profile_id, &schema);
            }
            ErViewEffect::OpenTable { schema, table } => {
                let kind = self
                    .profiles
                    .iter()
                    .find(|p| p.profile.id == profile_id)
                    .and_then(|p| p.schema_cache.get_table(&schema, &table))
                    .map_or(ObjectKind::Table, |t| t.kind);
                self.open_object(&profile_id, &schema, &table, kind, TableSection::Data, cx);
            }
        }
        cx.notify();
    }

    /// Keystrokes for the ER table filter.
    pub(super) fn handle_er_filter_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if matches!(key, "escape" | "enter") {
            self.active_field = ActiveField::None;
            cx.notify();
            return;
        }
        let paste = key == "v" && (mods.control || mods.platform);
        let text = if paste {
            cx.read_from_clipboard().and_then(|c| c.text())
        } else if mods.control || mods.alt || mods.platform {
            None
        } else {
            typed_text(&event.keystroke)
        };
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let (tab_id, profile_id) = (tab.core.id.0, tab.core.profile_id.clone());
        let Some(TabKind::Er(er)) = self.tab_kinds.get_mut(&tab_id) else {
            return;
        };
        if key == "backspace" {
            if !er.view.filter_backspace() {
                return;
            }
        } else {
            let clean: String = text
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            if clean.is_empty() {
                return;
            }
            er.view.filter_insert(&clean);
        }
        let Some(rt) = self
            .profiles
            .iter()
            .find(|p| Some(&p.profile.id) == profile_id.as_ref())
        else {
            return;
        };
        let canvas = er.canvas.clone();
        canvas.update(cx, |canvas, cx| {
            apply_er_filter_change(&mut er.view, canvas, &rt.schema_cache);
            cx.notify();
        });
        cx.notify();
    }

    // --------------------------------------------------------- Session monitor

    /// Millisecond clock shared by the monitor's refresh timer and renderer.
    fn monitor_now_ms(&self) -> u64 {
        u64::try_from(self.app_start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn open_monitor(&mut self, profile_id: Option<String>, cx: &mut Context<Self>) {
        let Some((profile_id, engine)) = self.connected_profile(profile_id) else {
            cx.notify();
            return;
        };
        let existing = self.editor_tabs.iter().position(|tab| {
            tab.core.profile_id.as_deref() == Some(profile_id.as_str())
                && matches!(
                    self.tab_kinds.get(&tab.core.id.0),
                    Some(TabKind::Monitor(_))
                )
        });
        let tab_id = match existing {
            Some(index) => {
                self.activate_tab(index);
                self.editor_tabs[index].core.id.0
            }
            None => {
                let name = self
                    .profiles
                    .iter()
                    .find(|p| p.profile.id == profile_id)
                    .map_or_else(String::new, |p| p.profile.name.clone());
                let tab_id = self.push_tab(
                    format!("Monitor · {name}"),
                    Some(profile_id.clone()),
                    Some(TabKind::Monitor(Box::new(MonitorViewState::new(
                        profile_id, engine,
                    )))),
                    cx,
                );
                self.spawn_monitor_timer(tab_id, cx);
                tab_id
            }
        };
        self.tick_monitor(tab_id);
        cx.notify();
    }

    /// Runs only while the monitor tab exists, so an idle app has no timer.
    /// Tab ids are never reused.
    fn spawn_monitor_timer(&self, tab_id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(MONITOR_TICK).await;
                let alive = this.update(cx, |view, cx| {
                    if !matches!(view.tab_kinds.get(&tab_id), Some(TabKind::Monitor(_))) {
                        return false;
                    }
                    if view.active_tab_id() == Some(tab_id) {
                        view.tick_monitor(tab_id);
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Send a refresh when one is due.
    fn tick_monitor(&mut self, tab_id: u64) {
        let now_ms = self.monitor_now_ms();
        let request_id = self.tools.next_request_id();
        if let Some(TabKind::Monitor(monitor)) = self.tab_kinds.get_mut(&tab_id)
            && monitor.refresh_due(now_ms)
            && let Some(command) = monitor.request_refresh(request_id)
        {
            let _ = self.runtime.try_send(command);
        }
    }

    fn handle_monitor_action(
        &mut self,
        tab_id: u64,
        action: MonitorAction,
        cx: &mut Context<Self>,
    ) {
        let next_request_id = &mut self.tools.next_request_id;
        let Some(TabKind::Monitor(monitor)) = self.tab_kinds.get_mut(&tab_id) else {
            return;
        };
        let command = monitor.handle_action(action, || {
            *next_request_id += 1;
            *next_request_id
        });
        if let Some(command) = command {
            let _ = self.runtime.try_send(command);
        }
        cx.notify();
    }

    pub(super) fn monitor_filter_mut(&mut self) -> Option<&mut String> {
        let tab_id = self.active_tab_id()?;
        match self.tab_kinds.get_mut(&tab_id) {
            Some(TabKind::Monitor(monitor)) => Some(&mut monitor.filter),
            _ => None,
        }
    }

    // ---------------------------------------------------------- Runtime events

    pub(super) fn on_tool_query_event(&mut self, event: RuntimeEvent) {
        if let RuntimeEvent::ToolQueryResult {
            request_id, result, ..
        } = &event
            && let Some(profile_id) = self.name_lookups.remove(request_id)
        {
            self.on_search_path_names(&profile_id, result);
            return;
        }
        for extras in self.tab_extras.values_mut() {
            if let Some(session) = extras.explain.as_mut() {
                session.view.apply_runtime_event(&event);
            }
        }
        let RuntimeEvent::ToolQueryResult {
            request_id,
            result,
            elapsed_ms,
            ..
        } = event
        else {
            return;
        };
        let now_ms = self.monitor_now_ms();
        let next_request_id = &mut self.tools.next_request_id;
        let Some(monitor) = self.tab_kinds.values_mut().find_map(|kind| match kind {
            TabKind::Monitor(monitor) if monitor.owns_request(request_id) => Some(monitor),
            _ => None,
        }) else {
            return;
        };
        let follow_up =
            monitor.on_tool_query_result(request_id, result, elapsed_ms, now_ms, || {
                *next_request_id += 1;
                *next_request_id
            });
        if let Some(command) = follow_up {
            let _ = self.runtime.try_send(command);
        }
    }

    /// Call before the tables are moved into the profile's schema cache.
    pub(super) fn tools_before_tables_loaded(&mut self, event: &RuntimeEvent) {
        if let RuntimeEvent::TablesLoaded {
            profile_id,
            schema,
            tables,
            elapsed_ms,
        } = event
        {
            for kind in self.tab_kinds.values_mut() {
                if let TabKind::Diff(diff) = kind {
                    diff.on_tables_loaded(profile_id, schema, tables, *elapsed_ms);
                }
            }
        }
    }

    pub(super) fn tools_after_tables_loaded(
        &mut self,
        profile_id: &str,
        schema: &str,
        cx: &mut Context<Self>,
    ) {
        let diagrams: Vec<u64> = self
            .editor_tabs
            .iter()
            .filter(|tab| tab.core.profile_id.as_deref() == Some(profile_id))
            .map(|tab| tab.core.id.0)
            .filter(|id| {
                matches!(
                    self.tab_kinds.get(id),
                    Some(TabKind::Er(er)) if er.view.schema == schema
                )
            })
            .collect();
        for tab_id in diagrams {
            self.rebuild_er(tab_id, cx);
        }
    }

    pub(super) fn tools_on_metadata_error(&mut self, profile_id: &str, error: &str) {
        for kind in self.tab_kinds.values_mut() {
            if let TabKind::Diff(diff) = kind {
                diff.on_load_error(profile_id, error);
            }
        }
    }

    /// Drop every tool view bound to a profile that went away.
    pub(super) fn close_tool_views_for(&mut self, profile_id: &str) {
        for extras in self.tab_extras.values_mut() {
            if extras
                .explain
                .as_ref()
                .is_some_and(|s| s.profile_id == profile_id)
            {
                extras.explain = None;
                extras.results_view = ResultsView::Results;
            }
        }
        let doomed: Vec<u64> = self
            .editor_tabs
            .iter()
            .filter(|tab| {
                let bound = tab.core.profile_id.as_deref() == Some(profile_id);
                match self.tab_kinds.get(&tab.core.id.0) {
                    Some(TabKind::Er(_) | TabKind::Monitor(_)) => bound,
                    Some(TabKind::Diff(diff)) => [&diff.source, &diff.target].iter().any(|side| {
                        side.endpoint
                            .as_ref()
                            .is_some_and(|e| e.profile_id == profile_id)
                    }),
                    Some(TabKind::Table(_)) | None => false,
                }
            })
            .map(|tab| tab.core.id.0)
            .collect();
        for tab_id in doomed {
            if let Some(index) = self.tab_index(tab_id) {
                self.remove_tab_at(index);
            }
        }
    }

    // --------------------------------------------------------------- Rendering

    /// Body of an ER, monitor or diff tab.
    pub(super) fn render_tool_tab(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().clone();
        let content = match self.tab_kinds.get(&tab_id) {
            Some(TabKind::Monitor(monitor)) => {
                let filter = div()
                    .w(px(220.0))
                    .child(self.render_input_field(
                        "monitor-filter",
                        "",
                        &monitor.filter,
                        "Filter user, query, state…",
                        false,
                        ActiveField::MonitorFilter,
                        cx,
                    ))
                    .into_any_element();
                render_monitor_view(
                    monitor,
                    self.monitor_now_ms(),
                    Some(filter),
                    &self.tokens,
                    move |action, _window, cx| {
                        view.update(cx, |this, cx| {
                            this.handle_monitor_action(tab_id, action, cx);
                        });
                    },
                )
            }
            Some(TabKind::Diff(diff)) => {
                let choices = self.diff_endpoint_choices();
                render_diff_view(diff, &choices, &self.tokens, move |action, _window, cx| {
                    view.update(cx, |this, cx| this.handle_diff_action(tab_id, action, cx));
                })
            }
            Some(TabKind::Er(er)) => render_er_view(
                &er.view,
                &er.canvas,
                self.active_field == ActiveField::ErFilter,
                &self.tokens,
                cx,
                move |action, window, cx| {
                    view.update(cx, |this, cx| {
                        this.handle_er_action(tab_id, action, window, cx);
                    });
                },
            ),
            Some(TabKind::Table(_)) | None => div().into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(content)
            .into_any_element()
    }
}
