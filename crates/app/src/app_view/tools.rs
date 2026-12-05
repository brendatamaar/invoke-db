//! Phase 7 tool views (EXPLAIN, monitor, schema diff, ER diagram) wired into
//! the shell.
//!
//! Each tool keeps its own pure state in its `*_ui` module; this file only
//! routes actions and runtime events and issues `RuntimeCommand`s.

use std::time::Duration;

use gpui::{
    AnyElement, AppContext, Context, Entity, IntoElement, KeyDownEvent, ParentElement, Styled,
    Window, div, px,
};
use ui_kit::er_canvas::ErCanvasState;

use db_core::driver::DbEngine;
use db_core::schema::ObjectKind;

use crate::diff_ui::{
    DiffEffect, DiffEndpointChoice, DiffViewAction, DiffViewState, render_diff_view,
};
use crate::editor_tab::{ExecutionPlan, RunScope, plan_execution};
use crate::er_ui::{
    ErViewAction, ErViewEffect, ErViewState, apply_er_filter_change, apply_er_view_action,
    render_er_view,
};
use crate::explain_ui::{
    ExplainActionOutcome, ExplainViewAction, ExplainViewState, render_explain_view,
};
use crate::monitor_ui::{MonitorAction, MonitorViewState, render_monitor_view};
use crate::runtime::{RuntimeCommand, RuntimeEvent};
use crate::schema_tree::{NodeTarget, parse_node_id};

use super::{ActiveField, InvokeDbView, MainViewMode};

pub(super) struct ExplainSession {
    profile_id: String,
    view: ExplainViewState,
}

pub(super) struct ErSession {
    profile_id: String,
    view: ErViewState,
    canvas: Entity<ErCanvasState>,
}

/// How often the auto-refresh timer checks whether a monitor refresh is due.
const MONITOR_TICK: Duration = Duration::from_millis(500);

/// State of the open Phase 7 tool views.
#[derive(Default)]
pub(super) struct ToolViews {
    explain: Option<ExplainSession>,
    diff: Option<DiffViewState>,
    er: Option<ErSession>,
    monitor: Option<MonitorViewState>,
    /// Bumped per opened monitor so the previous refresh timer stops.
    monitor_generation: u64,
    next_request_id: u64,
}

impl ToolViews {
    fn next_request_id(&mut self) -> u64 {
        self.next_request_id += 1;
        self.next_request_id
    }
}

fn tool_container(content: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.0))
        .min_h(px(0.0))
        .h_full()
        .child(content)
        .into_any_element()
}

impl InvokeDbView {
    /// The active profile, only when it is connected.
    fn connected_active_profile(&mut self) -> Option<(String, DbEngine)> {
        let found = self
            .active_profile()
            .filter(|rt| rt.is_connected() && !rt.connecting)
            .map(|rt| (rt.profile.id.clone(), rt.profile.config.engine));
        if found.is_none() {
            self.status_message = "Connect a profile first".into();
        }
        found
    }

    /// Request the tables of `schema` unless a load is already in flight.
    fn request_schema_tables(&mut self, profile_id: &str, schema: &str) {
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        rt.loading_schemas.insert(schema.to_string());
        let _ = self.runtime.try_send(RuntimeCommand::LoadSchemaTables {
            profile_id: profile_id.to_string(),
            schema: schema.to_string(),
        });
        self.status_message = format!("Loading tables for schema '{schema}'...");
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
            self.status_message = "Bind this SQL tab to a connected profile to use EXPLAIN".into();
            cx.notify();
            return;
        };
        let Some(statement) = self.editor_statement_for_explain(cx) else {
            self.status_message = "No SQL statement to explain".into();
            cx.notify();
            return;
        };

        let mut view = ExplainViewState::new(engine);
        let request_id = self.tools.next_request_id();
        match view.begin_command(&statement, request_id, &profile_id) {
            Ok(command) => {
                let _ = self.runtime.try_send(command);
                self.status_message = "Running EXPLAIN...".into();
            }
            Err(error) => self.status_message = error,
        }
        self.tools.explain = Some(ExplainSession { profile_id, view });
        self.main_mode = MainViewMode::Explain;
        cx.notify();
    }

    fn handle_explain_action(&mut self, action: ExplainViewAction, cx: &mut Context<Self>) {
        let request_id = self.tools.next_request_id();
        let Some(session) = self.tools.explain.as_mut() else {
            return;
        };
        match session.view.apply_action(action) {
            ExplainActionOutcome::None => {}
            ExplainActionOutcome::RunRequested => {
                match session.view.rerun_command(request_id, &session.profile_id) {
                    Some(Ok(command)) => {
                        let _ = self.runtime.try_send(command);
                        self.status_message = "Running EXPLAIN...".into();
                    }
                    Some(Err(error)) => self.status_message = error,
                    None => self.status_message = "Nothing to explain yet".into(),
                }
            }
            ExplainActionOutcome::CloseRequested => {
                self.tools.explain = None;
                self.main_mode = MainViewMode::SqlEditor;
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------ Schema diff

    pub(super) fn open_schema_diff(&mut self, cx: &mut Context<Self>) {
        self.tools.diff.get_or_insert_with(DiffViewState::new);
        self.main_mode = MainViewMode::SchemaDiff;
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

    fn handle_diff_action(&mut self, action: DiffViewAction, cx: &mut Context<Self>) {
        let Some(diff) = self.tools.diff.as_mut() else {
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
                    tab.editor.update(cx, |editor, cx| {
                        editor.replace_all(&sql);
                        cx.notify();
                    });
                }
                self.sync_editor_schema_caches(cx);
                self.status_message = "Migration SQL opened — review before running".into();
            }
            DiffEffect::Close => {
                self.tools.diff = None;
                self.main_mode = MainViewMode::SqlEditor;
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------- ER diagram

    /// Schema the ER button targets: the selected tree node's, else `public`,
    /// else the first known schema.
    fn er_target_schema(&self, cx: &Context<Self>) -> Option<String> {
        let selected = self
            .tree_state
            .read(cx)
            .selected_id()
            .and_then(|id| parse_node_id(id));
        match selected {
            Some(
                NodeTarget::Schema { schema, .. }
                | NodeTarget::Folder { schema, .. }
                | NodeTarget::Object { schema, .. }
                | NodeTarget::Column { schema, .. },
            ) => Some(schema),
            _ => {
                let rt = self.active_profile()?;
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

    pub(super) fn open_er_diagram(&mut self, cx: &mut Context<Self>) {
        let Some((profile_id, _)) = self.connected_active_profile() else {
            cx.notify();
            return;
        };
        let Some(schema) = self.er_target_schema(cx) else {
            self.status_message = "No schema loaded yet".into();
            cx.notify();
            return;
        };
        self.main_mode = MainViewMode::ErDiagram;
        let same = self
            .tools
            .er
            .as_ref()
            .is_some_and(|er| er.profile_id == profile_id && er.view.schema == schema);
        if !same {
            let canvas = cx.new(|_| ErCanvasState::new());
            self.tools.er = Some(ErSession {
                profile_id: profile_id.clone(),
                view: ErViewState::new(schema.clone()),
                canvas,
            });
            self.rebuild_er(cx);
            let loaded = self
                .profiles
                .iter()
                .any(|p| p.profile.id == profile_id && p.loaded_schemas.contains(&schema));
            if !loaded {
                self.request_schema_tables(&profile_id, &schema);
            }
        }
        cx.notify();
    }

    fn rebuild_er(&mut self, cx: &mut Context<Self>) {
        let Some(er) = self.tools.er.as_mut() else {
            return;
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == er.profile_id) else {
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
        action: ErViewAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action != ErViewAction::FocusFilter && self.active_field == ActiveField::ErFilter {
            self.active_field = ActiveField::None;
        }
        let Some(er) = self.tools.er.as_mut() else {
            return;
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == er.profile_id) else {
            return;
        };
        let canvas = er.canvas.clone();
        let effect = canvas.update(cx, |canvas, cx| {
            let effect = apply_er_view_action(&mut er.view, canvas, &rt.schema_cache, &action);
            cx.notify();
            effect
        });
        let profile_id = er.profile_id.clone();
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
                self.open_ddl(&profile_id, schema, table, kind, cx);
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
            event.keystroke.key_char.clone()
        };
        let Some(er) = self.tools.er.as_mut() else {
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
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == er.profile_id) else {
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

    pub(super) fn open_monitor(&mut self, cx: &mut Context<Self>) {
        let Some((profile_id, engine)) = self.connected_active_profile() else {
            cx.notify();
            return;
        };
        self.main_mode = MainViewMode::Monitor;
        let same = self
            .tools
            .monitor
            .as_ref()
            .is_some_and(|m| m.profile_id == profile_id);
        if !same {
            self.tools.monitor = Some(MonitorViewState::new(profile_id, engine));
            self.tools.monitor_generation += 1;
            self.spawn_monitor_timer(self.tools.monitor_generation, cx);
        }
        self.tick_monitor();
        cx.notify();
    }

    /// Runs only while a monitor is open, so an idle app has no timer.
    fn spawn_monitor_timer(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(MONITOR_TICK).await;
                let alive = this.update(cx, |view, cx| {
                    if view.tools.monitor.is_none() || view.tools.monitor_generation != generation {
                        return false;
                    }
                    if view.main_mode == MainViewMode::Monitor {
                        view.tick_monitor();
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
    fn tick_monitor(&mut self) {
        let now_ms = self.monitor_now_ms();
        let request_id = self.tools.next_request_id();
        if let Some(monitor) = self.tools.monitor.as_mut()
            && monitor.refresh_due(now_ms)
            && let Some(command) = monitor.request_refresh(request_id)
        {
            let _ = self.runtime.try_send(command);
        }
    }

    fn handle_monitor_action(&mut self, action: MonitorAction, cx: &mut Context<Self>) {
        let ToolViews {
            monitor,
            next_request_id,
            ..
        } = &mut self.tools;
        let Some(monitor) = monitor.as_mut() else {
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

    fn close_monitor(&mut self, cx: &mut Context<Self>) {
        self.tools.monitor = None;
        if self.active_field == ActiveField::MonitorFilter {
            self.active_field = ActiveField::None;
        }
        self.main_mode = MainViewMode::SqlEditor;
        cx.notify();
    }

    pub(super) fn monitor_filter_mut(&mut self) -> Option<&mut String> {
        self.tools.monitor.as_mut().map(|m| &mut m.filter)
    }

    // ---------------------------------------------------------- Runtime events

    pub(super) fn on_tool_query_event(&mut self, event: RuntimeEvent) {
        if let Some(session) = self.tools.explain.as_mut() {
            session.view.apply_runtime_event(&event);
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
        let ToolViews {
            monitor,
            next_request_id,
            ..
        } = &mut self.tools;
        let Some(monitor) = monitor.as_mut() else {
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
            && let Some(diff) = self.tools.diff.as_mut()
        {
            diff.on_tables_loaded(profile_id, schema, tables, *elapsed_ms);
        }
    }

    pub(super) fn tools_after_tables_loaded(
        &mut self,
        profile_id: &str,
        schema: &str,
        cx: &mut Context<Self>,
    ) {
        if self
            .tools
            .er
            .as_ref()
            .is_some_and(|er| er.profile_id == profile_id && er.view.schema == schema)
        {
            self.rebuild_er(cx);
        }
    }

    pub(super) fn tools_on_metadata_error(&mut self, profile_id: &str, error: &str) {
        if let Some(diff) = self.tools.diff.as_mut() {
            diff.on_load_error(profile_id, error);
        }
    }

    /// Drop every tool view bound to a profile that went away.
    pub(super) fn close_tool_views_for(&mut self, profile_id: &str) {
        if self
            .tools
            .explain
            .as_ref()
            .is_some_and(|s| s.profile_id == profile_id)
        {
            self.tools.explain = None;
        }
        if self
            .tools
            .er
            .as_ref()
            .is_some_and(|s| s.profile_id == profile_id)
        {
            self.tools.er = None;
        }
        let diff_uses_profile = self.tools.diff.as_ref().is_some_and(|d| {
            [&d.source, &d.target].iter().any(|side| {
                side.endpoint
                    .as_ref()
                    .is_some_and(|e| e.profile_id == profile_id)
            })
        });
        if diff_uses_profile {
            self.tools.diff = None;
        }
        if self
            .tools
            .monitor
            .as_ref()
            .is_some_and(|m| m.profile_id == profile_id)
        {
            self.tools.monitor = None;
        }
        let orphaned = match self.main_mode {
            MainViewMode::Explain => self.tools.explain.is_none(),
            MainViewMode::Monitor => self.tools.monitor.is_none(),
            MainViewMode::SchemaDiff => self.tools.diff.is_none(),
            MainViewMode::ErDiagram => self.tools.er.is_none(),
            MainViewMode::SqlEditor | MainViewMode::DdlViewer => false,
        };
        if orphaned {
            self.main_mode = MainViewMode::SqlEditor;
        }
    }

    // --------------------------------------------------------------- Rendering

    /// The active tool view, or `None` when the main area shows editor / DDL.
    pub(super) fn render_tool_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = cx.entity().clone();
        let content = match self.main_mode {
            MainViewMode::SqlEditor | MainViewMode::DdlViewer => return None,
            MainViewMode::Explain => {
                let session = self.tools.explain.as_ref()?;
                render_explain_view(&session.view, &self.tokens, move |action, _window, cx| {
                    view.update(cx, |this, cx| this.handle_explain_action(action, cx));
                })
            }
            MainViewMode::Monitor => {
                let monitor = self.tools.monitor.as_ref()?;
                let filter = div()
                    .w(px(220.0))
                    .child(self.render_input_field(
                        "monitor-filter",
                        "Filter",
                        &monitor.filter,
                        "user, query, state...",
                        false,
                        ActiveField::MonitorFilter,
                        cx,
                    ))
                    .into_any_element();
                let close =
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .p(px(4.0))
                        .child(self.render_button(
                            "btn-close-monitor",
                            "Close monitor",
                            self.tokens.bg_surface_elevated,
                            self.tokens.bg_hover,
                            self.tokens.text_secondary,
                            |this, _window, cx| this.close_monitor(cx),
                            cx,
                        ));
                let body = render_monitor_view(
                    monitor,
                    self.monitor_now_ms(),
                    Some(filter),
                    &self.tokens,
                    move |action, _window, cx| {
                        view.update(cx, |this, cx| this.handle_monitor_action(action, cx));
                    },
                );
                div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(close)
                    .child(div().flex().flex_col().flex_1().min_h(px(0.0)).child(body))
                    .into_any_element()
            }
            MainViewMode::SchemaDiff => {
                let diff = self.tools.diff.as_ref()?;
                let choices = self.diff_endpoint_choices();
                render_diff_view(diff, &choices, &self.tokens, move |action, _window, cx| {
                    view.update(cx, |this, cx| this.handle_diff_action(action, cx));
                })
            }
            MainViewMode::ErDiagram => {
                let er = self.tools.er.as_ref()?;
                render_er_view(
                    &er.view,
                    &er.canvas,
                    self.active_field == ActiveField::ErFilter,
                    &self.tokens,
                    cx,
                    move |action, window, cx| {
                        view.update(cx, |this, cx| this.handle_er_action(action, window, cx));
                    },
                )
            }
        };
        Some(tool_container(content))
    }
}
