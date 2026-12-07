//! Desktop shell for Invoke DB: state, runtime events and input routing.
//!
//! The visuals live in the child modules: `chrome` (top and status bars),
//! `sidebar` (the connection tree), `workspace` and `table_tab` (tabs), `menu`,
//! `palette`. User actions are data in `commands`.
//!
//! Hard cold-start discipline (`< 300 ms`):
//! - Zero blocking I/O in [`InvokeDbView::new`] or the first `render()` pass.
//! - On the first render, schedules a one-shot `window.on_next_frame(...)` callback
//!   that records `cold_start_ms`, steps profiles with `Q3` `ProfileInput::AppStart`,
//!   and dispatches `RuntimeCommand::LoadProfiles` asynchronously to the Tokio thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use db_core::connection::{ConnOwner, ProfileEffect, ProfileInput, SessionId};
use db_core::driver::{DbEngine, NamedParam, SslMode};
use db_core::export::ExportSource;
use db_core::schema::{DatabaseInfo, SchemaCache};
use db_core::session::{
    SessionCore, SessionInput, SessionMode, SessionState, step as session_step,
};
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    ButtonVariant, CompletionKey, GridAction, Icon, IconName, SqlEditorAction, SqlEditorState,
    ThemeTokens, VirtualGridState, VirtualTreeState, icon_button, theme,
};

use crate::credentials::{CredentialStore, default_credential_store};
use crate::editor_tab::{
    EditorTab, EditorTabCore, EditorTabId, ExecutionDispatch, QueryResultTab, ResultTabStatus,
    RunScope, SchemaCacheCatalog, SqlFileBindings,
};
use crate::export_ui::{
    ExportDialogAction, ExportDialogState, default_database_for_engine, default_port_for_engine,
    default_username_for_engine, engine_label, render_engine_switcher, render_export_modal,
};
use crate::grid_panel::{
    EditableTableTarget, GridEditController, GridPanelState, GridPanelToolbarAction,
    ValueViewerState, build_fk_navigation_query, changes_catalog, changes_name_resolution,
    disguises_a_column, extract_fk_column_hints, source_table, unqualified_schema,
};
use crate::history::{
    CloseTabOutcome, CloseTabPromptState, QueryHistory, cancel_close_prompt,
    confirm_close_with_commit, confirm_close_with_rollback, render_close_tab_prompt_modal,
    render_history_panel, request_close_tab,
};
use crate::param_ui::{
    HistoryParamValues, ParamContext, ParamFieldId, ParamFormAction,
};
use crate::profiles::{
    ConnectionProfile, PasswordPolicy, ProfileRuntimeState, ProfileStore, generate_profile_id,
};
use crate::runtime::{AppRuntimeHandle, RuntimeCommand, RuntimeEvent};
use crate::schema_tree::{FolderKind, database_node_id, folder_node_id, schema_node_id};
use crate::ssh_ui::{
    AgentStatus, HostKeyModalAction, HostKeyModalState, HostKeyUiRequest, SshField, SshFormAction,
    SshProfileFormState, SshSecretPromptAction, SshSecretPromptState, q3_receive_host_key,
    render_host_key_modal, render_ssh_profile_form, render_ssh_secret_prompt,
};
use db_transport::ssh::HostKeyVerdict;

mod chrome;
mod commands;
mod data_tools;
mod menu;
mod palette;
mod sidebar;
mod table_tab;
mod tools;
mod workspace;
use chrome::Toast;
use commands::UiCommand;
use data_tools::{DataTools, JobKind};
use menu::MenuState;
use palette::PaletteState;
use tools::{ExplainSession, ToolViews};
use workspace::{ResultsView, TabKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    SchemaFilter,
    HistorySearch,
    PromptPassword,
    SqlFilePath,
    ExportPath,
    /// Sheet name of the XLSX export options.
    ExportSheetName,
    FormName,
    FormHost,
    FormPort,
    FormDatabase,
    FormUsername,
    FormPassword,
    FormFilePath,
    /// Input of the parameter form of the active editor tab.
    ParamField(ParamFieldId),
    /// SSH tunnel section of the profile form (Phase 5).
    Ssh(SshField),
    /// Masked password / passphrase prompt of an SSH hop.
    SshSecret,
    /// Table filter of the ER diagram (Phase 7).
    ErFilter,
    /// Session filter of the monitor (Phase 7).
    MonitorFilter,
    /// `WHERE` condition of the active table tab.
    TableFilter,
}

/// Phase 3 per-tab state pairing 90 fps `VirtualGridState`, `Q2` `GridPanelState`,
/// and `Q1` tab-level `SessionCore` (explicit transactions & Close-Tab Guard).
struct TabExtras {
    grid_state: Entity<VirtualGridState>,
    grid_panel: GridPanelState,
    session_core: SessionCore,
    bound_result_tab_id: Option<u64>,
    last_table_hint: Option<(String, String)>,
    /// Parameters of the last run, needed to reload a result after a commit.
    last_params: Vec<NamedParam>,
    /// Connection on which this tab's session ran something like `USE`, after
    /// which a table named without a schema can no longer be located.
    moved_names_on: Option<String>,
    /// Section of the results panel being shown.
    results_view: ResultsView,
    /// EXPLAIN of this tab, shown as the "Plan" section.
    explain: Option<ExplainSession>,
}

impl TabExtras {
    fn new(cx: &mut Context<InvokeDbView>) -> Self {
        let (session_core, _) = session_step(
            &SessionCore::closed(),
            SessionInput::OpenTab(SessionMode::AutoCommit),
        );
        Self {
            // Without a focus handle the grid never receives key presses, so the
            // inline cell editor ignores Enter, Escape and typing.
            grid_state: cx.new(|cx| {
                let mut grid = VirtualGridState::new();
                grid.set_focus_handle(cx.focus_handle());
                grid
            }),
            grid_panel: GridPanelState::new(),
            session_core,
            bound_result_tab_id: None,
            last_table_hint: None,
            last_params: Vec::new(),
            moved_names_on: None,
            results_view: ResultsView::default(),
            explain: None,
        }
    }

    fn is_in_explicit_tx(&self) -> bool {
        matches!(
            self.session_core.session,
            SessionState::InTransaction { .. }
                | SessionState::Cancelling(db_core::session::CancelInfo {
                    return_to_tx: true,
                    ..
                })
        )
    }
}

/// Only a statement that starts with `SELECT` may be run again by itself.
/// Grids can also be editable for e.g. `DELETE FROM t RETURNING *`, which must
/// never be repeated behind the user's back.
fn is_plain_select(sql: &str) -> bool {
    db_sql::tokenize(sql)
        .iter()
        .find(|t| !t.kind.is_trivia())
        .is_some_and(|t| t.is_keyword("SELECT"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilePathDialogMode {
    Open,
    Save,
}

#[derive(Debug, Clone)]
struct FilePathDialogState {
    mode: FilePathDialogMode,
    path: String,
}

#[derive(Debug, Clone)]
struct ProfileFormState {
    editing_id: Option<String>,
    engine: DbEngine,
    name: String,
    host: String,
    port: String,
    database: String,
    username: String,
    password: String,
    file_path: String,
    read_only: bool,
    ssl_mode: SslMode,
    password_policy: PasswordPolicy,
    validation_error: Option<String>,
    /// SSH tunnel section (network engines only).
    ssh: SshProfileFormState,
}

impl ProfileFormState {
    fn new_empty() -> Self {
        Self {
            editing_id: None,
            engine: DbEngine::Postgres,
            name: String::new(),
            host: "localhost".into(),
            port: "5432".into(),
            database: "postgres".into(),
            username: "postgres".into(),
            password: String::new(),
            file_path: String::new(),
            read_only: false,
            ssl_mode: SslMode::Prefer,
            password_policy: PasswordPolicy::Save,
            validation_error: None,
            ssh: SshProfileFormState::new(),
        }
    }

    fn switch_engine(&mut self, engine: DbEngine) {
        if self.engine == engine {
            return;
        }
        self.engine = engine;
        self.validation_error = None;
        if let Some(port) = default_port_for_engine(engine) {
            self.port = port.to_string();
        }
        self.username = default_username_for_engine(engine).to_string();
        self.database = default_database_for_engine(engine).to_string();
        if engine == DbEngine::Sqlite && self.file_path.is_empty() {
            self.file_path = ":memory:".into();
        }
    }

    fn from_profile(profile: &ConnectionProfile) -> Self {
        let default_port = default_port_for_engine(profile.config.engine)
            .unwrap_or(5432)
            .to_string();
        let (host, port) = profile
            .config
            .endpoint
            .as_ref()
            .map(|ep| (ep.host.clone(), ep.port.to_string()))
            .unwrap_or_else(|| ("localhost".into(), default_port));
        Self {
            editing_id: Some(profile.id.clone()),
            engine: profile.config.engine,
            name: profile.name.clone(),
            host,
            port,
            database: profile.config.database.clone(),
            username: profile.config.username.clone(),
            password: String::new(),
            file_path: profile.config.file_path.clone().unwrap_or_default(),
            read_only: profile.config.read_only,
            ssl_mode: profile.config.ssl_mode,
            password_policy: profile.password_policy,
            validation_error: None,
            ssh: SshProfileFormState::from_settings(profile.ssh.as_ref()),
        }
    }
}

#[derive(Debug, Clone)]
struct PasswordPromptState {
    profile_id: String,
    profile_name: String,
    password: String,
}

fn next_ssl_mode(mode: SslMode) -> SslMode {
    match mode {
        SslMode::Disable => SslMode::Prefer,
        SslMode::Prefer => SslMode::Require,
        SslMode::Require => SslMode::VerifyCa,
        SslMode::VerifyCa => SslMode::VerifyFull,
        SslMode::VerifyFull => SslMode::Disable,
    }
}

fn ssl_mode_label(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "Disable",
        SslMode::Prefer => "Prefer",
        SslMode::Require => "Require",
        SslMode::VerifyCa => "Verify CA",
        SslMode::VerifyFull => "Verify Full",
    }
}

/// Text a key press types into a field drawn by the app itself.
///
/// GPUI on Windows reports the space bar without a `key_char`.
fn typed_text(keystroke: &gpui::Keystroke) -> Option<String> {
    keystroke
        .key_char
        .clone()
        .or_else(|| (keystroke.key == "space").then(|| " ".to_string()))
}

/// Root GPUI view for Invoke DB.
pub struct InvokeDbView {
    app_start: Instant,
    cold_start_ms: Option<f64>,
    /// `IDB_PERF` only: when each tab's cancel was requested.
    perf_cancel_sent: HashMap<u64, Instant>,
    first_frame_scheduled: bool,
    app_started: bool,

    runtime: AppRuntimeHandle,
    tokens: ThemeTokens,
    focus_handle: FocusHandle,

    profiles: Vec<ProfileRuntimeState>,
    active_profile_id: Option<String>,

    schema_filter: String,
    tree_state: Entity<VirtualTreeState>,

    active_field: ActiveField,
    field_all_selected: bool,
    profile_form: Option<ProfileFormState>,
    password_prompt: Option<PasswordPromptState>,
    /// Pending mandatory host-key modals (front = shown). Phase 5.
    host_key_modals: VecDeque<HostKeyModalState>,
    /// Pending SSH password / passphrase prompts (front = shown).
    ssh_secret_prompts: VecDeque<SshSecretPromptState>,
    /// DB password typed before an SSH connect, used once the tunnel is up.
    pending_db_passwords: HashMap<String, Option<String>>,

    /// Every workspace tab, whatever it shows.
    editor_tabs: Vec<EditorTab>,
    /// Table, ER, monitor and diff tabs; tabs without an entry are SQL editors.
    tab_kinds: HashMap<u64, TabKind>,
    next_query_number: u64,
    tab_extras: HashMap<u64, TabExtras>,
    /// Autocomplete catalog per profile, with the `(tables, schemas)` counts it was built from.
    /// Building it sorts every table, so it is memoised instead of rebuilt on each keystroke.
    autocomplete_catalogs: HashMap<String, (usize, usize, Arc<SchemaCacheCatalog>)>,
    /// Scroll position of the completion popup (keeps the keyboard selection visible).
    autocomplete_scroll: ScrollHandle,
    active_editor_tab: usize,
    next_editor_tab_id: u64,
    file_bindings: SqlFileBindings,
    file_dialog: Option<FilePathDialogState>,

    query_history: QueryHistory,
    history_open: bool,
    history_search: String,
    close_tab_prompt: Option<(usize, CloseTabPromptState)>,
    export_dialog: Option<ExportDialogState>,
    /// Phase 7 tool views.
    tools: ToolViews,
    /// Phase 8 import / backup dialogs.
    data_tools: DataTools,

    sidebar_open: bool,
    /// Connected connections folded shut in the tree.
    collapsed_connections: HashSet<String>,
    menu: Option<MenuState>,
    palette: Option<PaletteState>,
    palette_scroll: ScrollHandle,
    /// Connection waiting for a delete confirmation.
    delete_confirm: Option<String>,
    /// Pending `search_path` lookups: request id to connection.
    name_lookups: HashMap<u64, String>,
    /// Connection of the open table export.
    export_profile_id: Option<String>,
    /// Give the SQL editor the keyboard on the next frame.
    focus_editor: bool,

    /// Message waiting to be shown as a toast.
    notice: String,
    toast: Option<Toast>,
    toast_seq: u64,
}

impl InvokeDbView {
    /// Construct the shell with zero synchronous I/O (no file reads, no CredMan, no network).
    pub fn new(app_start: Instant, cx: &mut Context<Self>) -> Self {
        Self::with_stores(
            app_start,
            default_credential_store(),
            ProfileStore::with_default_path(),
            cx,
        )
    }

    pub fn with_stores(
        app_start: Instant,
        cred_store: Arc<dyn CredentialStore>,
        profile_store: ProfileStore,
        cx: &mut Context<Self>,
    ) -> Self {
        let runtime = AppRuntimeHandle::spawn(cred_store, profile_store);
        let ev_rx = runtime.ev_rx.clone();

        // Foreground coalescing loop: blocks via Waker (0% CPU idle), drains burst, 1x cx.notify().
        cx.spawn(async move |this, cx| {
            while let Ok(first_ev) = ev_rx.recv().await {
                let mut batch = vec![first_ev];
                while let Ok(more) = ev_rx.try_recv() {
                    batch.push(more);
                }
                let updated = this.update(cx, |view, cx| {
                    for ev in batch {
                        view.handle_runtime_event(ev, cx);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        let tree_state = cx.new(|_| VirtualTreeState::new());
        let focus_handle = cx.focus_handle();
        let initial_editor = cx.new(|cx| SqlEditorState::new(cx.focus_handle(), ""));
        let initial_tab = EditorTab::new(
            EditorTabCore::new(EditorTabId(1), "Query 1", None),
            initial_editor,
        );
        let mut tab_extras = HashMap::new();
        tab_extras.insert(1, TabExtras::new(cx));

        Self {
            app_start,
            cold_start_ms: None,
            perf_cancel_sent: HashMap::new(),
            first_frame_scheduled: false,
            app_started: false,
            runtime,
            tokens: theme(),
            focus_handle,
            profiles: Vec::new(),
            active_profile_id: None,
            schema_filter: String::new(),
            tree_state,
            active_field: ActiveField::None,
            field_all_selected: false,
            profile_form: None,
            password_prompt: None,
            host_key_modals: VecDeque::new(),
            ssh_secret_prompts: VecDeque::new(),
            pending_db_passwords: HashMap::new(),
            editor_tabs: vec![initial_tab],
            tab_kinds: HashMap::new(),
            next_query_number: 2,
            tab_extras,
            autocomplete_catalogs: HashMap::new(),
            autocomplete_scroll: ScrollHandle::new(),
            active_editor_tab: 0,
            next_editor_tab_id: 2,
            file_bindings: SqlFileBindings::new(),
            file_dialog: None,
            query_history: QueryHistory::new(),
            history_open: false,
            history_search: String::new(),
            close_tab_prompt: None,
            export_dialog: None,
            tools: ToolViews::default(),
            data_tools: DataTools::default(),
            sidebar_open: true,
            collapsed_connections: HashSet::new(),
            menu: None,
            palette: None,
            palette_scroll: ScrollHandle::new(),
            delete_confirm: None,
            name_lookups: HashMap::new(),
            export_profile_id: None,
            focus_editor: true,
            notice: String::new(),
            toast: None,
            toast_seq: 0,
        }
    }

    /// Invoked once AFTER the first frame has painted so cold-start stays `< 300 ms`.
    fn on_first_frame_painted(&mut self, cx: &mut Context<Self>) {
        if self.app_started {
            return;
        }
        let elapsed = self.app_start.elapsed().as_secs_f64() * 1000.0;
        self.cold_start_ms = Some(elapsed);
        ui_kit::perf::record("cold_start_ms", elapsed);
        self.app_started = true;

        // Step any in-memory profiles with Q3 AppStart (guarantees Disconnected, active_count == 0).
        for profile in &mut self.profiles {
            let _ = profile.on_app_start();
        }

        let _ = self.runtime.try_send(RuntimeCommand::LoadProfiles);
        let _ = self.runtime.try_send(RuntimeCommand::LoadFileBindings);
        let _ = self.runtime.try_send(RuntimeCommand::LoadQueryHistory);
        cx.notify();
    }

    fn active_profile(&self) -> Option<&ProfileRuntimeState> {
        let id = self.active_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.profile.id == id)
    }

    fn profile_mut(&mut self, profile_id: &str) -> Option<&mut ProfileRuntimeState> {
        self.profiles
            .iter_mut()
            .find(|p| p.profile.id == profile_id)
    }

    fn handle_runtime_event(&mut self, event: RuntimeEvent, cx: &mut Context<Self>) {
        self.tools_before_tables_loaded(&event);
        match event {
            RuntimeEvent::ProfilesLoaded(loaded) => {
                self.profiles = loaded
                    .into_iter()
                    .map(|p| {
                        let mut rt = ProfileRuntimeState::new(p);
                        if self.app_started {
                            let _ = rt.on_app_start();
                        }
                        rt
                    })
                    .collect();
                if self.active_profile_id.is_none()
                    && let Some(first) = self.profiles.first()
                {
                    self.active_profile_id = Some(first.profile.id.clone());
                }
                self.mirror_save_param_flags();
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::ProfilesLoadFailed { error } => {
                self.notice = format!("Failed to load profiles: {error}");
            }
            RuntimeEvent::ProfilesSaved => {}
            RuntimeEvent::ProfilesSaveFailed { error } => {
                self.notice = format!("Failed to save profiles: {error}");
            }
            RuntimeEvent::PasswordSaved { .. } | RuntimeEvent::PasswordDeleted { .. } => {}
            RuntimeEvent::PasswordError { profile_id, error } => {
                self.notice = format!("Credential error ({profile_id}): {error}");
            }
            RuntimeEvent::ProfileConnected {
                profile_id,
                elapsed_ms: _,
            } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.connecting = false;
                    rt.last_error = None;
                    let name = rt.profile.name.clone();
                    self.notice = format!("Connected to {name}");
                }
                self.active_profile_id = Some(profile_id.clone());
                self.request_search_path_names(&profile_id);
                // A new connection means new sessions with default name lookup.
                for extras in self.tab_extras.values_mut() {
                    if extras.moved_names_on.as_deref() == Some(profile_id.as_str()) {
                        extras.moved_names_on = None;
                    }
                }
                // Auto-bind initial empty SQL tab if it has no connection yet.
                if self.active_is_query()
                    && let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab)
                    && tab.core.profile_id.is_none()
                    && tab.core.file_path.is_none()
                {
                    tab.core.profile_id = Some(profile_id);
                }
                self.sync_editor_schema_caches(cx);
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::ProfileConnectFailed { profile_id, error } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.connecting = false;
                    rt.last_error = Some(error.clone());
                    // Roll Q3 cleanly back to Disconnected so active_count returns to 0.
                    let effects = rt.request_disconnect();
                    let _ = rt.teardown_complete();
                    rt.reset_metadata_state();
                    if effects.iter().any(|e| {
                        matches!(
                            e,
                            ProfileEffect::CloseSshTunnel | ProfileEffect::AbortSshHandshake
                        )
                    }) {
                        let _ = self.runtime.try_send(RuntimeCommand::CloseSshTunnel {
                            profile_id: profile_id.clone(),
                        });
                    }
                }
                self.notice = format!("Connect failed: {error}");
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::SshHostKey(request) => self.handle_ssh_host_key_request(request),
            RuntimeEvent::SshSecretPrompt(request) => {
                self.ssh_secret_prompts
                    .push_back(SshSecretPromptState::from_request(request));
                if self.ssh_secret_prompts.len() == 1 {
                    self.active_field = ActiveField::SshSecret;
                }
            }
            RuntimeEvent::SshTunnelEstablished {
                profile_id,
                local_endpoint,
                elapsed_ms,
            } => self.on_ssh_tunnel_established(&profile_id, &local_endpoint, elapsed_ms),
            RuntimeEvent::SshTunnelFailed { profile_id, error } => {
                self.on_ssh_tunnel_failed(&profile_id, error);
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::SshTunnelDropped { profile_id } => {
                self.on_ssh_tunnel_dropped(&profile_id);
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::SshTunnelClosed { .. } => {}
            event @ RuntimeEvent::ToolQueryResult { .. } => self.on_tool_query_event(event),
            event @ (RuntimeEvent::ImportPreviewLoaded { .. }
            | RuntimeEvent::Import { .. }
            | RuntimeEvent::BackupToolDetected { .. }
            | RuntimeEvent::Backup { .. }
            | RuntimeEvent::BackupFinished { .. }) => self.on_data_tool_event(event),
            RuntimeEvent::ProfileDisconnected { profile_id } => {
                self.close_tool_views_for(&profile_id);
                self.close_data_tools_for(&profile_id);
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.teardown_complete();
                    rt.reset_metadata_state();
                    let name = rt.profile.name.clone();
                    self.notice = format!("Disconnected from {name}");
                }
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::DatabasesLoaded {
                profile_id,
                databases,
            } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let target_db = rt.profile.config.database.clone();
                    for db in databases {
                        let expand_this =
                            db.name.eq_ignore_ascii_case(&target_db) || target_db.is_empty();
                        if expand_this {
                            rt.expanded_nodes.insert(database_node_id(&db.name));
                        }
                        rt.schema_cache.upsert_database(db);
                    }
                }
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::SchemasLoaded {
                profile_id,
                database,
                schemas,
            } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let schema_names: Vec<String> =
                        schemas.iter().map(|s| s.name.clone()).collect();
                    rt.schema_cache.upsert_database(DatabaseInfo {
                        name: database.clone(),
                        schemas: schema_names,
                    });
                    rt.expanded_nodes.insert(database_node_id(&database));
                    // Open `public`, or the only schema there is (SQLite, MySQL).
                    // The runtime loads the tables of that schema itself.
                    let only_one = schemas.len() == 1;
                    for schema in schemas {
                        if only_one || schema.name == "public" {
                            rt.expanded_nodes
                                .insert(schema_node_id(&database, &schema.name));
                            rt.expanded_nodes.insert(folder_node_id(
                                &database,
                                &schema.name,
                                FolderKind::Tables,
                            ));
                            rt.loading_schemas.insert(schema.name.clone());
                        }
                        rt.schema_cache.upsert_schema(schema);
                    }
                }
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::TablesLoaded {
                profile_id,
                schema,
                tables,
                elapsed_ms,
            } => {
                ui_kit::perf::record("tables_load_ms", elapsed_ms);
                let perf_ui = ui_kit::perf::start();
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.loading_schemas.remove(&schema);
                    rt.loaded_schemas.insert(schema.clone());
                    rt.schema_cache.upsert_tables_batch(tables);
                }
                self.rebuild_schema_tree(cx);
                self.sync_editor_schema_caches(cx);
                self.tools_after_tables_loaded(&profile_id, &schema, cx);
                ui_kit::perf::finish("tables_ui_ms", perf_ui);
            }
            RuntimeEvent::MetadataError { profile_id, error } => {
                self.tools_on_metadata_error(&profile_id, &error);
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.loading_schemas.clear();
                    rt.last_error = Some(error.clone());
                }
                self.notice = format!("Metadata error: {error}");
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::DdlLoaded {
                profile_id,
                schema,
                object_name,
                kind: _,
                ddl,
                elapsed_ms: _,
            } => self.apply_ddl(&profile_id, &schema, &object_name, Ok(ddl)),
            RuntimeEvent::DdlError {
                profile_id,
                schema,
                object_name,
                error,
            } => self.apply_ddl(&profile_id, &schema, &object_name, Err(error)),
            RuntimeEvent::FileBindingsLoaded(bindings) => {
                self.file_bindings = bindings;
            }
            RuntimeEvent::FileBindingsSaved => {}
            RuntimeEvent::FileBindingsError { error } => {
                self.notice = format!("SQL file bindings error: {error}");
            }
            RuntimeEvent::SqlFileOpened {
                tab_id,
                path,
                content,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    let bindings = self.file_bindings.clone();
                    let title_before = path.display().to_string();
                    tab.editor.update(cx, |editor, cx| {
                        tab.core.open_file_loaded(editor, path, content, &bindings);
                        cx.notify();
                    });
                    self.notice = format!("Opened {title_before}");
                    self.sync_editor_schema_caches(cx);
                }
            }
            RuntimeEvent::SqlFileSaved { tab_id, path } => {
                let mut bindings_changed = false;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    let display = path.display().to_string();
                    tab.editor.update(cx, |editor, cx| {
                        bindings_changed =
                            tab.core
                                .mark_file_saved(editor, path, &mut self.file_bindings);
                        cx.notify();
                    });
                    self.notice = format!("Saved {display}");
                }
                if bindings_changed {
                    let _ = self
                        .runtime
                        .try_send(RuntimeCommand::SaveFileBindings(self.file_bindings.clone()));
                }
            }
            RuntimeEvent::SqlFileError { tab_id: _, error } => {
                self.notice = error;
            }
            RuntimeEvent::TabSessionOpened { tab_id, profile_id } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.open_tab_session(SessionId(tab_id));
                }
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    extras.session_core.session_connected = true;
                }
            }
            RuntimeEvent::TabSessionClosed { tab_id, profile_id } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.close_tab_session(SessionId(tab_id));
                }
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    extras.session_core.session_connected = false;
                }
            }
            RuntimeEvent::QuerySchema {
                tab_id,
                result_tab_id,
                columns,
            } => {
                let mut profile_id_for_tab = None;
                let mut sql_for_tab = None;
                let mut is_active_result = false;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_schema(result_tab_id, columns.clone());
                    profile_id_for_tab = tab.core.profile_id.clone();
                    is_active_result = tab
                        .core
                        .active_result()
                        .is_some_and(|r| r.id == result_tab_id);
                    sql_for_tab = tab
                        .core
                        .result_tabs
                        .iter()
                        .find(|r| r.id == result_tab_id)
                        .map(|r| r.sql.clone());
                }
                if is_active_result {
                    let fk_hints = profile_id_for_tab
                        .as_deref()
                        .zip(sql_for_tab.as_deref())
                        .and_then(|(pid, sql)| {
                            let (schema_opt, tbl) = source_table(sql)?;
                            let rt = self.profiles.iter().find(|p| p.profile.id == pid)?;
                            let moved = self
                                .tab_extras
                                .get(&tab_id)
                                .is_some_and(|e| e.moved_names_on.as_deref() == Some(pid));
                            let schema = match schema_opt {
                                Some(schema) => schema,
                                None if moved => return None,
                                None => unqualified_schema(
                                    rt.profile.config.engine,
                                    &rt.profile.config.database,
                                    rt.search_path_names.as_ref(),
                                    &tbl,
                                )?,
                            };
                            let known = rt.schema_cache.columns_of(&schema, &tbl);
                            if disguises_a_column(sql, known.iter().map(|c| c.name.as_str())) {
                                return None;
                            }
                            Some((
                                schema.clone(),
                                tbl.clone(),
                                extract_fk_column_hints(&rt.schema_cache, &schema, &tbl, &columns),
                            ))
                        });
                    if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                        extras.bound_result_tab_id = Some(result_tab_id);
                        extras.grid_panel.clear_edit_controller();
                        extras.last_table_hint =
                            fk_hints.as_ref().map(|(s, t, _)| (s.clone(), t.clone()));
                        let grid = extras.grid_state.clone();
                        let hints = fk_hints.map(|(_, _, h)| h).unwrap_or_default();
                        grid.update(cx, |g, cx| {
                            g.set_schema(columns);
                            g.set_fk_columns(hints);
                            g.set_can_inline_edit(false);
                            cx.notify();
                        });
                    }
                }
            }
            RuntimeEvent::QueryPage {
                tab_id,
                result_tab_id,
                page,
                eof,
                elapsed_ms,
            } => {
                let mut profile_id_for_tab = None;
                let mut sql_for_history = None;
                let mut total_rows = 0usize;
                let mut is_active_result = false;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core
                        .on_query_page(result_tab_id, page.clone(), eof, Some(elapsed_ms));
                    profile_id_for_tab = tab.core.profile_id.clone();
                    is_active_result = tab
                        .core
                        .active_result()
                        .is_some_and(|r| r.id == result_tab_id);
                    if let Some(rtab) = tab.core.result_tabs.iter().find(|r| r.id == result_tab_id)
                    {
                        total_rows = rtab.table.row_count();
                        if eof {
                            sql_for_history = Some((rtab.sql.clone(), rtab.history_params.clone()));
                        }
                    }
                }
                if is_active_result && let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let grid = extras.grid_state.clone();
                    grid.update(cx, |g, cx| {
                        g.push_page(page, eof);
                        cx.notify();
                    });
                    if eof
                        && let Some((schema, tbl)) = extras.last_table_hint.clone()
                        && let Some(pid) = profile_id_for_tab.as_deref()
                        && let Some(rt) = self.profiles.iter().find(|p| p.profile.id == pid)
                    {
                        let table_ref = grid.read(cx).table();
                        if let Some(target) = EditableTableTarget::discover(
                            rt.profile.config.engine,
                            &schema,
                            &tbl,
                            table_ref,
                            &rt.schema_cache,
                        ) {
                            let ctrl = GridEditController::from_table_and_schema(
                                target,
                                table_ref,
                                &rt.schema_cache,
                            );
                            extras.grid_panel.attach_editable_table(ctrl);
                            grid.update(cx, |g, cx| {
                                extras.grid_panel.sync_overlay_to_grid(g);
                                cx.notify();
                            });
                        }
                    }
                }
                if !self.tab_kinds.contains_key(&tab_id)
                    && let (Some(pid), Some((sql, hist_params))) =
                        (profile_id_for_tab, sql_for_history)
                {
                    self.record_query_history(
                        pid,
                        sql,
                        hist_params,
                        Some(elapsed_ms),
                        Some(total_rows),
                        None,
                        None,
                    );
                }
            }
            RuntimeEvent::QueryAffectedRows {
                tab_id,
                result_tab_id,
                affected_rows,
                elapsed_ms,
            } => {
                self.after_statement(tab_id, result_tab_id);
                let mut hist: Option<(String, String, Option<HistoryParamValues>)> = None;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core
                        .on_query_affected_rows(result_tab_id, affected_rows, Some(elapsed_ms));
                    if let (Some(pid), Some(rtab)) = (
                        tab.core.profile_id.clone(),
                        tab.core.result_tabs.iter().find(|r| r.id == result_tab_id),
                    ) {
                        hist = Some((pid, rtab.sql.clone(), rtab.history_params.clone()));
                    }
                }
                if let Some((pid, sql, hist_params)) = hist {
                    self.record_query_history(
                        pid,
                        sql,
                        hist_params,
                        Some(elapsed_ms),
                        None,
                        Some(affected_rows),
                        None,
                    );
                }
            }
            RuntimeEvent::QueryError {
                tab_id,
                result_tab_id,
                error,
            } => {
                self.after_statement(tab_id, result_tab_id);
                let mut hist: Option<(String, String, Option<HistoryParamValues>)> = None;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_error(result_tab_id, error.clone());
                    if let (Some(pid), Some(rtab)) = (
                        tab.core.profile_id.clone(),
                        tab.core.result_tabs.iter().find(|r| r.id == result_tab_id),
                    ) {
                        hist = Some((pid, rtab.sql.clone(), rtab.history_params.clone()));
                    }
                }
                if !self.tab_kinds.contains_key(&tab_id)
                    && let Some((pid, sql, hist_params)) = hist
                {
                    self.record_query_history(
                        pid,
                        sql,
                        hist_params,
                        None,
                        None,
                        None,
                        Some(error.clone()),
                    );
                }
                // The results panel of the tab shows the message itself.
                if self.active_tab_id() != Some(tab_id) {
                    self.notice = format!("Query error: {error}");
                }
            }
            RuntimeEvent::QueryCancelled {
                tab_id,
                result_tab_id,
            } => {
                self.after_statement(tab_id, result_tab_id);
                if let Some(sent) = self.perf_cancel_sent.remove(&tab_id) {
                    ui_kit::perf::record("cancel_ms", sent.elapsed().as_secs_f64() * 1000.0);
                }
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_cancelled(result_tab_id);
                }
                self.notice = "Query cancelled".into();
            }
            RuntimeEvent::EditCommitSucceeded {
                tab_id,
                result_tab_id,
            } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let _ = extras.grid_panel.on_commit_succeeded();
                    let grid = extras.grid_state.clone();
                    grid.update(cx, |g, cx| {
                        extras.grid_panel.sync_overlay_to_grid(g);
                        cx.notify();
                    });
                }
                // The grid still holds the rows fetched before the commit.
                self.notice = if self.reload_result(tab_id, result_tab_id) {
                    "Inline edits committed; result reloaded".into()
                } else {
                    "Inline edits committed; run the query again to see the new values".into()
                };
            }
            RuntimeEvent::EditCommitPermissionDenied {
                tab_id,
                result_tab_id: _,
                message,
            } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let _ = extras
                        .grid_panel
                        .on_commit_permission_denied(message.clone());
                    let grid = extras.grid_state.clone();
                    grid.update(cx, |g, cx| {
                        extras.grid_panel.sync_overlay_to_grid(g);
                        cx.notify();
                    });
                }
                self.notice = format!("Commit blocked by server permission/RLS: {message}");
            }
            RuntimeEvent::EditCommitFailed {
                tab_id,
                result_tab_id: _,
                message,
            } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let _ = extras.grid_panel.on_commit_other_error(message.clone());
                }
                self.notice = format!("Commit failed: {message}");
            }
            RuntimeEvent::TabTxUpdated {
                tab_id,
                in_tx,
                message,
            } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let input = if in_tx {
                        SessionInput::BeginTx
                    } else if message.contains("committed") {
                        SessionInput::CommitTx
                    } else {
                        SessionInput::RollbackTx
                    };
                    let (next, _) = session_step(&extras.session_core, input);
                    extras.session_core = next;
                }
                self.notice = message;
            }
            RuntimeEvent::QueryHistoryLoaded(history) => {
                self.query_history = history;
                self.mirror_save_param_flags();
            }
            RuntimeEvent::QueryHistorySaved => {}
            RuntimeEvent::QueryHistoryError { error } => {
                self.notice = format!("Query history error: {error}");
            }
            RuntimeEvent::ExportCompleted {
                profile_id,
                path,
                stats,
            } => {
                if let Some(pid) = profile_id {
                    self.end_job_session(JobKind::Export, &pid);
                }
                if let Some(dialog) = &mut self.export_dialog {
                    dialog.exporting = false;
                    dialog.progress_rows = stats.rows_written;
                    dialog.error = None;
                    dialog.last_stats = Some(stats);
                }
                self.notice = format!(
                    "Exported {} row(s) ({} bytes) to {}",
                    stats.rows_written,
                    stats.bytes_written,
                    path.display()
                );
            }
            RuntimeEvent::ExportFailed { profile_id, error } => {
                if let Some(pid) = profile_id {
                    self.end_job_session(JobKind::Export, &pid);
                }
                if let Some(dialog) = &mut self.export_dialog {
                    dialog.exporting = false;
                    dialog.error = Some(error.clone());
                }
                self.notice = format!("Export failed: {error}");
            }
        }
    }

    /// `ConnectionProfile::save_param_values` is the source of truth for the
    /// per-connection "save parameter values in Query History" toggle; mirror it
    /// into `QueryHistory` so `record` strips values when it is off.
    fn mirror_save_param_flags(&mut self) {
        for rt in &self.profiles {
            self.query_history
                .set_save_params(rt.profile.id.clone(), rt.profile.save_param_values);
        }
    }

    /// Set the per-connection toggle, persisting both profiles and history.
    fn set_save_param_values(&mut self, profile_id: &str, enabled: bool) {
        let mut changed = false;
        if let Some(rt) = self
            .profiles
            .iter_mut()
            .find(|p| p.profile.id == profile_id)
            && rt.profile.save_param_values != enabled
        {
            rt.profile.save_param_values = enabled;
            changed = true;
        }
        if changed {
            self.persist_profiles();
        }
        self.query_history
            .set_save_params(profile_id.to_string(), enabled);
        let _ = self
            .runtime
            .try_send(RuntimeCommand::SaveQueryHistory(self.query_history.clone()));
    }

    fn param_context_for_profile(&self, profile_id: Option<&str>) -> ParamContext {
        profile_id
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
            .map(|rt| {
                ParamContext::for_engine(rt.profile.config.engine, rt.profile.save_param_values)
            })
            .unwrap_or_default()
    }

    fn persist_profiles(&self) {
        let snapshot: Vec<ConnectionProfile> =
            self.profiles.iter().map(|rt| rt.profile.clone()).collect();
        let _ = self
            .runtime
            .try_send(RuntimeCommand::SaveProfiles(snapshot));
    }

    fn open_new_profile_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password_prompt = None;
        let mut form = ProfileFormState::new_empty();
        form.ssh = form.ssh.with_agent(AgentStatus::probe_default());
        self.profile_form = Some(form);
        self.active_field = ActiveField::FormName;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn open_edit_profile_form(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) {
            self.password_prompt = None;
            let mut form = ProfileFormState::from_profile(&rt.profile);
            form.ssh = form.ssh.with_agent(AgentStatus::probe_default());
            self.profile_form = Some(form);
            self.active_field = ActiveField::FormName;
            window.focus(&self.focus_handle);
            cx.notify();
        }
    }

    fn submit_profile_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.profile_form.clone() else {
            return;
        };
        let name = form.name.trim().to_string();
        if name.is_empty() {
            if let Some(f) = &mut self.profile_form {
                f.validation_error = Some("Profile name is required".into());
            }
            cx.notify();
            return;
        }

        // SSH tunnel section (network engines only).
        let ssh_settings = if form.engine == DbEngine::Sqlite {
            None
        } else {
            let Some(f) = self.profile_form.as_mut() else {
                return;
            };
            if !f.ssh.validate() {
                f.validation_error = Some("Fix the highlighted SSH tunnel fields".into());
                cx.notify();
                return;
            }
            match f.ssh.to_settings() {
                Ok(settings) => settings,
                Err(err) => {
                    f.validation_error = Some(format!("SSH tunnel: {err}"));
                    cx.notify();
                    return;
                }
            }
        };

        let id = form.editing_id.unwrap_or_else(generate_profile_id);
        let mut profile = match form.engine {
            DbEngine::Sqlite => {
                let file_path = form.file_path.trim().to_string();
                if file_path.is_empty() {
                    if let Some(f) = &mut self.profile_form {
                        f.validation_error =
                            Some("SQLite file path (or :memory:) is required".into());
                    }
                    cx.notify();
                    return;
                }
                ConnectionProfile::new_sqlite(id.clone(), name.clone(), file_path, form.read_only)
            }
            DbEngine::Postgres | DbEngine::MySql => {
                let host = form.host.trim().to_string();
                let database = form.database.trim().to_string();
                let username = form.username.trim().to_string();
                if host.is_empty() {
                    if let Some(f) = &mut self.profile_form {
                        f.validation_error = Some("Host is required".into());
                    }
                    cx.notify();
                    return;
                }
                let Ok(port) = form.port.trim().parse::<u16>() else {
                    if let Some(f) = &mut self.profile_form {
                        f.validation_error = Some("Port must be a valid number (1–65535)".into());
                    }
                    cx.notify();
                    return;
                };
                if port == 0 {
                    if let Some(f) = &mut self.profile_form {
                        f.validation_error = Some("Port must be greater than 0".into());
                    }
                    cx.notify();
                    return;
                }
                if form.engine == DbEngine::MySql {
                    ConnectionProfile::new_mysql(
                        id.clone(),
                        name.clone(),
                        host,
                        port,
                        database,
                        username,
                        form.ssl_mode,
                        form.password_policy,
                    )
                } else {
                    ConnectionProfile::new_postgres(
                        id.clone(),
                        name.clone(),
                        host,
                        port,
                        database,
                        username,
                        form.ssl_mode,
                        form.password_policy,
                    )
                }
            }
        };

        profile.set_ssh(ssh_settings);

        if let Some(existing) = self.profile_mut(&id) {
            // Keep per-connection settings the form does not edit.
            profile.save_param_values = existing.profile.save_param_values;
            existing.profile = profile;
        } else {
            let mut rt = ProfileRuntimeState::new(profile);
            if self.app_started {
                let _ = rt.on_app_start();
            }
            self.profiles.push(rt);
        }

        self.active_profile_id = Some(id.clone());
        self.persist_profiles();

        match form.password_policy {
            PasswordPolicy::Save => {
                if !form.password.is_empty() {
                    let _ = self.runtime.try_send(RuntimeCommand::SavePassword {
                        profile_id: id,
                        password: form.password,
                    });
                }
            }
            PasswordPolicy::AlwaysAsk => {
                // Ensure no stale saved password remains in Credential Manager.
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::DeletePassword { profile_id: id });
            }
        }

        self.profile_form = None;
        self.active_field = ActiveField::None;
        self.notice = format!("Saved profile '{name}'");
        self.rebuild_schema_tree(cx);
        cx.notify();
    }

    /// Close the sessions of tabs that have nothing to lose, so that browsing a
    /// table does not block Disconnect. Nothing is closed when any tab of the
    /// connection holds a transaction, a running statement or staged edits.
    fn release_idle_sessions(&mut self, profile_id: &str) -> Result<(), String> {
        let mut idle = Vec::new();
        for tab in &self.editor_tabs {
            if tab.core.profile_id.as_deref() != Some(profile_id) {
                continue;
            }
            let Some(extras) = self.tab_extras.get(&tab.core.id.0) else {
                continue;
            };
            let reason = if extras.is_in_explicit_tx() {
                Some("an open transaction")
            } else if tab.core.result_tabs.iter().any(|r| {
                matches!(r.status, ResultTabStatus::Pending | ResultTabStatus::Running)
            }) {
                Some("a running query")
            } else if extras
                .grid_panel
                .edit
                .as_ref()
                .is_some_and(|ctrl| ctrl.pending_count() > 0)
            {
                Some("uncommitted edits")
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(format!(
                    "Cannot disconnect: tab '{}' has {reason}",
                    tab.core.title
                ));
            }
            if extras.session_core.session_connected {
                idle.push(tab.core.id.0);
            }
        }

        for tab_id in idle {
            let _ = self
                .runtime
                .try_send(RuntimeCommand::CloseTabSession { tab_id });
            if let Some(rt) = self.profile_mut(profile_id) {
                let _ = rt.close_tab_session(SessionId(tab_id));
            }
            if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                extras.session_core.session_connected = false;
            }
            // A result still streaming cannot fetch any further rows.
            if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                let streaming: Vec<u64> = tab
                    .core
                    .result_tabs
                    .iter()
                    .filter(|r| r.status == ResultTabStatus::Streaming)
                    .map(|r| r.id)
                    .collect();
                for result_id in streaming {
                    tab.core.on_query_cancelled(result_id);
                }
            }
        }
        Ok(())
    }

    fn delete_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        if let Err(reason) = self.release_idle_sessions(profile_id) {
            self.notice = reason.replace("disconnect", "delete");
            cx.notify();
            return;
        }
        if let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id)
            && !rt.core.active_session_ids.is_empty()
        {
            self.notice = format!(
                "Cannot delete '{}': {} active session(s) open (tabs or a running import/backup/export)",
                rt.profile.name,
                rt.core.active_session_ids.len()
            );
            cx.notify();
            return;
        }

        if let Some(rt) = self.profile_mut(profile_id)
            && rt.is_connected()
        {
            let _ = rt.request_disconnect();
            let _ = self.runtime.try_send(RuntimeCommand::DisconnectProfile {
                profile_id: profile_id.to_string(),
            });
        }

        self.profiles.retain(|p| p.profile.id != profile_id);
        // Browsing tabs of the connection go with it; queries keep their text.
        let doomed: Vec<u64> = self
            .editor_tabs
            .iter()
            .filter(|t| {
                t.core.profile_id.as_deref() == Some(profile_id)
                    && self.tab_kinds.contains_key(&t.core.id.0)
            })
            .map(|t| t.core.id.0)
            .collect();
        for tab_id in doomed {
            if let Some(index) = self.tab_index(tab_id) {
                self.remove_tab_at(index);
            }
        }
        self.collapsed_connections.remove(profile_id);
        for tab in &mut self.editor_tabs {
            if tab.core.profile_id.as_deref() == Some(profile_id) {
                tab.core.profile_id = None;
            }
        }
        if self.active_profile_id.as_deref() == Some(profile_id) {
            self.active_profile_id = self.profiles.first().map(|p| p.profile.id.clone());
        }
        let _ = self.runtime.try_send(RuntimeCommand::DeletePassword {
            profile_id: profile_id.to_string(),
        });
        self.persist_profiles();
        self.notice = "Profile deleted".into();
        self.rebuild_schema_tree(cx);
        cx.notify();
    }

    fn request_connect_profile(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((already_busy, ask_password_info)) = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| {
                let busy = rt.is_connected() || rt.connecting;
                let ask = (rt.profile.password_policy == PasswordPolicy::AlwaysAsk
                    && rt.profile.config.engine != DbEngine::Sqlite)
                    .then(|| (rt.profile.id.clone(), rt.profile.name.clone()));
                (busy, ask)
            })
        else {
            return;
        };
        if already_busy {
            return;
        }
        self.auto_bind_active_tab_if_needed(profile_id);

        // SQLite files have no password: its profiles default to `AlwaysAsk`, which must not
        // produce a password prompt.
        if let Some((pid, pname)) = ask_password_info {
            self.profile_form = None;
            self.password_prompt = Some(PasswordPromptState {
                profile_id: pid,
                profile_name: pname,
                password: String::new(),
            });
            self.active_field = ActiveField::PromptPassword;
            window.focus(&self.focus_handle);
            cx.notify();
            return;
        }

        self.start_profile_connect(profile_id, None, cx);
    }

    fn submit_password_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.password_prompt.take() else {
            return;
        };
        self.active_field = ActiveField::None;
        self.start_profile_connect(&prompt.profile_id, Some(prompt.password), cx);
    }

    fn start_profile_connect(
        &mut self,
        profile_id: &str,
        prompt_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        if !rt.core.app_started {
            let _ = rt.on_app_start();
        }
        rt.last_error = None;
        rt.reset_metadata_state();

        let connect_effects = rt.connect();
        if connect_effects
            .iter()
            .any(|e| matches!(e, ProfileEffect::StartSshHandshake))
        {
            // Q3 SshTunnel: the DB connection waits for TunnelEstablished.
            let name = rt.profile.name.clone();
            let settings = rt.profile.ssh.clone();
            let target = rt.profile.config.endpoint.clone();
            let (Some(settings), Some(target)) = (settings, target) else {
                let _ = rt.request_disconnect();
                rt.last_error = Some("SSH tunnel settings or DB endpoint missing".into());
                self.notice = format!("Cannot connect '{name}': SSH settings incomplete");
                cx.notify();
                return;
            };
            rt.connecting = true;
            self.pending_db_passwords
                .insert(profile_id.to_string(), prompt_password);
            self.active_profile_id = Some(profile_id.to_string());
            let _ = self.runtime.try_send(RuntimeCommand::OpenSshTunnel {
                profile_id: profile_id.to_string(),
                profile_name: name.clone(),
                settings,
                target,
            });
            self.notice = format!("Opening SSH tunnel for {name}...");
            cx.notify();
            return;
        }
        let effects = rt.open_metadata_conn();
        let should_open_meta = effects
            .iter()
            .any(|e| matches!(e, ProfileEffect::OpenDbConnection(ConnOwner::MetadataConn)));

        if should_open_meta {
            rt.connecting = true;
            let config = rt.profile.config.clone();
            let policy = rt.profile.password_policy;
            let name = rt.profile.name.clone();
            self.active_profile_id = Some(profile_id.to_string());
            let _ = self.runtime.try_send(RuntimeCommand::ConnectProfile {
                profile_id: profile_id.to_string(),
                config,
                prompt_password,
                policy,
            });
            self.notice = format!("Connecting to {name}...");
        }
        cx.notify();
    }

    fn request_disconnect_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        if let Err(reason) = self.release_idle_sessions(profile_id) {
            self.notice = reason;
            cx.notify();
            return;
        }
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        let name = rt.profile.name.clone();
        let effects = rt.request_disconnect();
        let closes_metadata = effects
            .iter()
            .any(|e| matches!(e, ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn)));
        for effect in effects {
            match effect {
                ProfileEffect::RejectDisconnect(active_sessions) => {
                    self.notice = format!(
                        "Cannot disconnect '{name}': {active_sessions} active session(s) open (tabs or a running import/backup/export)"
                    );
                }
                ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn) => {
                    let _ = self.runtime.try_send(RuntimeCommand::DisconnectProfile {
                        profile_id: profile_id.to_string(),
                    });
                    self.notice = format!("Disconnecting from {name}...");
                }
                ProfileEffect::CloseSshTunnel if !closes_metadata => {
                    // Tunnel up but metadata never opened: the runtime still
                    // has to close the tunnel and report ProfileDisconnected.
                    let _ = self.runtime.try_send(RuntimeCommand::DisconnectProfile {
                        profile_id: profile_id.to_string(),
                    });
                    self.notice = format!("Disconnecting from {name}...");
                }
                ProfileEffect::AbortSshHandshake => {
                    self.abort_pending_ssh(profile_id);
                    self.notice = format!("SSH connect to {name} cancelled");
                }
                _ => {}
            }
        }
        cx.notify();
    }

    // =========================================================================
    // Phase 5 — SSH tunnel (Q3) wiring
    // =========================================================================

    fn handle_ssh_form_action(
        &mut self,
        action: SshFormAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            SshFormAction::Focus(field) => {
                self.active_field = ActiveField::Ssh(field);
                window.focus(&self.focus_handle);
            }
            other => {
                if let Some(form) = &mut self.profile_form {
                    form.ssh.apply(other);
                    form.validation_error = None;
                    if let ActiveField::Ssh(field) = self.active_field {
                        self.active_field = form
                            .ssh
                            .sanitize_focus(Some(field))
                            .map_or(ActiveField::None, ActiveField::Ssh);
                    }
                }
            }
        }
        cx.notify();
    }

    fn handle_ssh_secret_action(&mut self, action: SshSecretPromptAction, cx: &mut Context<Self>) {
        let close = self
            .ssh_secret_prompts
            .front_mut()
            .is_some_and(|p| p.apply(action));
        if close {
            // Dropping an answered prompt is a no-op; dropping one that is
            // still pending cancels it.
            self.ssh_secret_prompts.pop_front();
            self.active_field = if self.ssh_secret_prompts.is_empty() {
                ActiveField::None
            } else {
                ActiveField::SshSecret
            };
        }
        cx.notify();
    }

    /// Host-key traffic from the verifier. The ENTRY hop is gated by the
    /// `Q3` core (`ReceiveHostKey` → `PromptHostFingerprint` / `ConfirmHostKey`
    /// / mismatch abort); jump hops go through the same mandatory modal.
    fn handle_ssh_host_key_request(&mut self, request: HostKeyUiRequest) {
        match request {
            HostKeyUiRequest::Prompt(req) => {
                if !req.is_entry_hop() {
                    self.host_key_modals
                        .push_back(HostKeyModalState::from_prompt(req));
                    return;
                }
                let effects = match self.profile_mut(&req.profile_id) {
                    Some(rt) => rt.step(q3_receive_host_key(&req.check.fingerprint)),
                    None => Vec::new(),
                };
                if effects
                    .iter()
                    .any(|e| matches!(e, ProfileEffect::PromptHostFingerprint(_)))
                {
                    self.host_key_modals
                        .push_back(HostKeyModalState::from_prompt(req));
                } else if effects
                    .iter()
                    .any(|e| matches!(e, ProfileEffect::ConfirmHostKey))
                {
                    let _ = req.reply.send(HostKeyVerdict::Accept);
                } else {
                    // Core refused (stale attempt or pinned mismatch): no bypass.
                    let _ = req.reply.send(HostKeyVerdict::Reject);
                }
            }
            HostKeyUiRequest::Mismatch(notice) => {
                if notice.check.hop_index == 0
                    && let Some(rt) = self.profile_mut(&notice.profile_id)
                {
                    rt.seed_pinned_fingerprint(notice.pinned.to_core());
                    let _ = rt.step(q3_receive_host_key(&notice.check.fingerprint));
                    rt.connecting = false;
                    rt.last_error = Some("SSH host key changed — connection refused".into());
                }
                self.notice = format!(
                    "Host key of {}:{} changed — connection refused",
                    notice.check.host, notice.check.port
                );
                self.host_key_modals
                    .push_back(HostKeyModalState::from_mismatch(notice));
            }
            HostKeyUiRequest::PersistFailed {
                host_key, message, ..
            } => {
                self.notice =
                    format!("Accepted host key for {host_key} could not be saved: {message}");
            }
            HostKeyUiRequest::EntryTrusted {
                profile_id,
                fingerprint,
            } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.seed_pinned_fingerprint(fingerprint.to_core());
                    let _ = rt.step(q3_receive_host_key(&fingerprint));
                }
            }
        }
    }

    fn resolve_host_key_modal(&mut self, action: HostKeyModalAction, cx: &mut Context<Self>) {
        let Some(mut modal) = self.host_key_modals.pop_front() else {
            return;
        };
        let mut action = action;
        if !modal.is_mismatch() && modal.hop_index == 0 {
            let input = if action == HostKeyModalAction::Accept {
                ProfileInput::AcceptHostKey
            } else {
                ProfileInput::RejectHostKey
            };
            let confirmed = self
                .profile_mut(&modal.profile_id)
                .map(|rt| rt.step(input))
                .is_some_and(|effects| effects.contains(&ProfileEffect::ConfirmHostKey));
            if action == HostKeyModalAction::Accept && !confirmed {
                action = HostKeyModalAction::Reject;
            }
        }
        let verdict = modal.resolve(action);
        if verdict == HostKeyVerdict::Reject && !modal.is_mismatch() {
            self.notice = format!("Host key of {} rejected", modal.endpoint());
        }
        cx.notify();
    }

    /// Drop every pending SSH modal of `profile_id` (dropping = Reject/cancel).
    fn abort_pending_ssh(&mut self, profile_id: &str) {
        self.host_key_modals
            .retain(|m| m.profile_id != profile_id || m.is_mismatch());
        let before = self.ssh_secret_prompts.len();
        self.ssh_secret_prompts
            .retain(|p| p.profile_id != profile_id);
        if self.ssh_secret_prompts.len() != before && self.ssh_secret_prompts.is_empty() {
            self.active_field = ActiveField::None;
        }
        self.pending_db_passwords.remove(profile_id);
        let _ = self.runtime.try_send(RuntimeCommand::CloseSshTunnel {
            profile_id: profile_id.to_string(),
        });
    }

    fn on_ssh_tunnel_established(
        &mut self,
        profile_id: &str,
        local_endpoint: &db_core::driver::Endpoint,
        elapsed_ms: f64,
    ) {
        let prompt_password = self.pending_db_passwords.remove(profile_id).flatten();
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        let _ = rt.step(ProfileInput::TunnelEstablished);
        if !rt.is_connected() {
            // Q3 ignored TunnelEstablished (host key not verified / aborted):
            // never use this tunnel.
            rt.connecting = false;
            let _ = self.runtime.try_send(RuntimeCommand::CloseSshTunnel {
                profile_id: profile_id.to_string(),
            });
            return;
        }
        let effects = rt.open_metadata_conn();
        let name = rt.profile.name.clone();
        if effects
            .iter()
            .any(|e| matches!(e, ProfileEffect::OpenDbConnection(ConnOwner::MetadataConn)))
        {
            let config = rt.profile.config.clone();
            let policy = rt.profile.password_policy;
            let _ = self.runtime.try_send(RuntimeCommand::ConnectProfile {
                profile_id: profile_id.to_string(),
                config,
                prompt_password,
                policy,
            });
        }
        self.notice = format!(
            "SSH tunnel for {name} ready on {local_endpoint} in {elapsed_ms:.0} ms — connecting..."
        );
    }

    fn on_ssh_tunnel_failed(&mut self, profile_id: &str, error: String) {
        self.host_key_modals
            .retain(|m| m.profile_id != profile_id || m.is_mismatch());
        self.pending_db_passwords.remove(profile_id);
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        rt.connecting = false;
        // ConnectingTunnel / AwaitingHostFingerprint → Disconnected (abort).
        let _ = rt.request_disconnect();
        if rt.last_error.is_none() {
            rt.last_error = Some(error.clone());
        }
        let name = rt.profile.name.clone();
        self.notice = format!("SSH tunnel for {name} failed: {error}");
    }

    fn on_ssh_tunnel_dropped(&mut self, profile_id: &str) {
        self.close_tool_views_for(profile_id);
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        let effects = rt.step(ProfileInput::TunnelNetworkDrop);
        rt.reset_metadata_state();
        rt.last_error = Some("SSH tunnel dropped".into());
        let name = rt.profile.name.clone();
        let mut lost = 0usize;
        for effect in effects {
            if let ProfileEffect::NotifyProfileDropped(sids) = effect {
                lost = sids.len();
                for SessionId(tab_id) in sids {
                    let _ = self
                        .runtime
                        .try_send(RuntimeCommand::CloseTabSession { tab_id });
                }
            }
        }
        // Release the dead tunnel entry once the sessions above are closed.
        let _ = self.runtime.try_send(RuntimeCommand::CloseSshTunnel {
            profile_id: profile_id.to_string(),
        });
        self.notice = format!(
            "SSH tunnel for {name} dropped — {lost} tab session(s) lost; reconnect to continue"
        );
    }

    fn sync_editor_schema_caches(&mut self, cx: &mut Context<Self>) {
        // The schema cache changed (or is about to be re-shared): drop memoised catalogs.
        self.autocomplete_catalogs.clear();
        let mut caches: std::collections::HashMap<String, Arc<SchemaCache>> =
            std::collections::HashMap::new();
        for rt in &self.profiles {
            if rt.is_connected() || rt.schema_cache.table_count() > 0 {
                caches.insert(rt.profile.id.clone(), Arc::new(rt.schema_cache.clone()));
            }
        }
        for tab in &self.editor_tabs {
            let cache = tab
                .core
                .profile_id
                .as_ref()
                .and_then(|pid| caches.get(pid).cloned());
            tab.editor.update(cx, |editor, cx| {
                editor.set_schema_cache(cache);
                cx.notify();
            });
        }
    }

    /// `Q1` Close-Tab Guard: closes immediately when idle/streaming, or prompts Commit/Rollback
    /// when an explicit user transaction is open (`InvNoCloseWithOpenTx`).
    fn close_editor_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.editor_tabs.len() {
            return;
        }
        let tab_id = self.editor_tabs[index].core.id.0;
        let tab_title = self.editor_tabs[index].core.title.clone();
        if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
            match request_close_tab(&mut extras.session_core) {
                CloseTabOutcome::PromptCommitOrRollback { .. } => {
                    let prompt =
                        CloseTabPromptState::from_session(tab_id, tab_title, &extras.session_core);
                    self.close_tab_prompt = Some((index, prompt));
                    self.notice =
                        "Open transaction: choose Commit or Rollback before closing tab".into();
                    cx.notify();
                    return;
                }
                CloseTabOutcome::CloseNow { .. } | CloseTabOutcome::Ignored => {}
            }
        }
        self.finalize_remove_editor_tab(index, RuntimeCommand::CloseTabSession { tab_id }, cx);
    }

    fn finalize_remove_editor_tab(
        &mut self,
        index: usize,
        close_cmd: RuntimeCommand,
        cx: &mut Context<Self>,
    ) {
        if index >= self.editor_tabs.len() {
            return;
        }
        self.remove_tab_at(index);
        let _ = self.runtime.try_send(close_cmd);
        cx.notify();
    }

    fn confirm_close_tab_commit(&mut self, cx: &mut Context<Self>) {
        let Some((index, prompt)) = self.close_tab_prompt.clone() else {
            return;
        };
        let Some(extras) = self.tab_extras.get_mut(&prompt.tab_id) else {
            self.close_tab_prompt = None;
            return;
        };
        match confirm_close_with_commit(&mut extras.session_core) {
            Ok(_) => {
                self.close_tab_prompt = None;
                self.finalize_remove_editor_tab(
                    index,
                    RuntimeCommand::CommitAndCloseTab {
                        tab_id: prompt.tab_id,
                    },
                    cx,
                );
            }
            Err(msg) => {
                self.notice = msg.into();
                cx.notify();
            }
        }
    }

    fn confirm_close_tab_rollback(&mut self, cx: &mut Context<Self>) {
        let Some((index, prompt)) = self.close_tab_prompt.take() else {
            return;
        };
        if let Some(extras) = self.tab_extras.get_mut(&prompt.tab_id) {
            let _ = confirm_close_with_rollback(&mut extras.session_core);
        }
        self.finalize_remove_editor_tab(
            index,
            RuntimeCommand::RollbackAndCloseTab {
                tab_id: prompt.tab_id,
            },
            cx,
        );
    }

    fn cancel_close_tab_modal(&mut self, cx: &mut Context<Self>) {
        if let Some((_, prompt)) = self.close_tab_prompt.take()
            && let Some(extras) = self.tab_extras.get_mut(&prompt.tab_id)
        {
            let _ = cancel_close_prompt(&mut extras.session_core);
        }
        cx.notify();
    }

    /// Record one execution. `params` is `Some` only when the profile's
    /// "save parameter values" toggle was on for the run; `QueryHistory::record`
    /// additionally strips it unless the (mirrored) per-connection flag is on.
    #[allow(clippy::too_many_arguments)]
    fn record_query_history(
        &mut self,
        profile_id: String,
        sql: String,
        params: Option<HistoryParamValues>,
        elapsed_ms: Option<f64>,
        row_count: Option<usize>,
        affected_rows: Option<u64>,
        error: Option<String>,
    ) {
        self.query_history.record(
            profile_id,
            sql,
            params,
            elapsed_ms,
            row_count,
            affected_rows,
            error,
        );
        let _ = self
            .runtime
            .try_send(RuntimeCommand::SaveQueryHistory(self.query_history.clone()));
    }

    fn sync_result_tab_to_grid(&mut self, tab_id: u64, result_idx: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) else {
            return;
        };
        tab.core.select_result_tab(result_idx);
        let Some(rtab) = tab.core.active_result() else {
            return;
        };
        let rtab_id = rtab.id;
        let columns = rtab.table.columns().to_vec();
        let pages = rtab.table.pages().to_vec();
        let eof = !matches!(
            rtab.status,
            ResultTabStatus::Running | ResultTabStatus::Streaming
        );
        if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
            extras.bound_result_tab_id = Some(rtab_id);
            extras.grid_panel.clear_edit_controller();
            let grid = extras.grid_state.clone();
            grid.update(cx, |g, cx| {
                g.set_schema(columns);
                for (i, page) in pages.iter().enumerate() {
                    g.push_page(page.clone(), eof && i + 1 == pages.len());
                }
                cx.notify();
            });
        }
        cx.notify();
    }

    fn handle_grid_action(&mut self, tab_id: u64, action: GridAction, cx: &mut Context<Self>) {
        // Working in the grid takes the keyboard away from any text field.
        if !matches!(action, GridAction::PrefetchNextPage) {
            self.active_field = ActiveField::None;
        }
        match action {
            GridAction::SelectCell { row, col } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id)
                    && extras.grid_panel.value_viewer.is_some()
                {
                    let grid = extras.grid_state.read(cx);
                    if let Some(col_meta) = grid.table().columns().get(col).cloned() {
                        let full = grid.cell_full_value(row, col);
                        let raw = grid.cell_raw_bytes(row, col);
                        extras
                            .grid_panel
                            .open_value_viewer(ValueViewerState::inspect(
                                row, col, &col_meta, full, raw,
                            ));
                    }
                }
                cx.notify();
            }
            GridAction::StartInlineEdit { row, col } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let grid_entity = extras.grid_state.clone();
                    let col_name = grid_entity
                        .read(cx)
                        .table()
                        .columns()
                        .get(col)
                        .map(|c| c.name.clone());
                    let allowed = col_name
                        .as_deref()
                        .zip(extras.grid_panel.edit.as_ref())
                        .is_some_and(|(name, ctrl)| {
                            ctrl.can_edit_column(name) && !ctrl.is_frozen()
                        });
                    if allowed {
                        let (initial, is_null) =
                            match grid_entity.read(cx).cell_full_value(row, col) {
                                Some(v) => (v, false),
                                None => (String::new(), true),
                            };
                        grid_entity.update(cx, |g, cx| {
                            g.start_inline_edit(row, col, initial, is_null);
                            cx.notify();
                        });
                    } else {
                        self.notice = "Column is read-only under current DB grants".into();
                    }
                }
                cx.notify();
            }
            GridAction::CommitInlineEdit { row, col, value } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let res = extras
                        .grid_panel
                        .edit
                        .as_mut()
                        .ok_or_else(|| "Grid is not bound to an editable table".to_string())
                        .and_then(|ctrl| ctrl.stage_update(row, col, value));
                    match res {
                        Ok(_) => {
                            let grid = extras.grid_state.clone();
                            grid.update(cx, |g, cx| {
                                extras.grid_panel.sync_overlay_to_grid(g);
                                cx.notify();
                            });
                            self.notice =
                                "Edit staged — click Review SQL before committing".into();
                        }
                        Err(err) => {
                            self.notice = err;
                        }
                    }
                }
                cx.notify();
            }
            GridAction::CancelInlineEdit => {
                if let Some(extras) = self.tab_extras.get(&tab_id) {
                    extras.grid_state.update(cx, |g, cx| {
                        g.cancel_inline_edit();
                        cx.notify();
                    });
                }
                cx.notify();
            }
            GridAction::NavigateForeignKey {
                target_schema,
                target_table,
                target_column,
                raw_value,
                ..
            } => match build_fk_navigation_query(
                // The engine of the connection this grid was loaded from.
                self.tab_index(tab_id)
                    .and_then(|i| self.editor_tabs[i].core.profile_id.as_deref())
                    .and_then(|pid| self.engine_of(pid))
                    .unwrap_or(DbEngine::Postgres),
                &target_schema,
                &target_table,
                &target_column,
                &raw_value,
            ) {
                Ok(nav) => {
                    let sql = nav.sql.clone();
                    let title = nav.title.clone();
                    if !self.active_is_query() {
                        // A table tab only ever shows its own table.
                        if let Some(profile_id) = self.context_profile_id() {
                            self.open_query_with_sql(profile_id, &sql, cx);
                            if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                                tab.core.title = title;
                            }
                            self.run_active_editor(RunScope::All, cx);
                        }
                    } else if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                        let rtab_id =
                            tab.core.result_tabs.iter().map(|r| r.id).max().unwrap_or(0) + 100;
                        let mut fk_tab = crate::editor_tab::QueryResultTab::new(
                            rtab_id,
                            tab.core.result_tabs.len(),
                            sql.clone(),
                        );
                        fk_tab.title = title;
                        tab.core.result_tabs.push(fk_tab);
                        tab.core.active_result_tab = tab.core.result_tabs.len() - 1;
                        self.dispatch_editor_statements(
                            ExecutionDispatch {
                                statements: vec![(rtab_id, sql)],
                                params: Vec::new(),
                            },
                            cx,
                        );
                    }
                }
                Err(err) => {
                    self.notice = format!("FK navigation error: {err}");
                }
            },
            GridAction::OpenValueViewer { row, col } => {
                if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
                    let grid = extras.grid_state.read(cx);
                    if let Some(col_meta) = grid.table().columns().get(col).cloned() {
                        let full = grid.cell_full_value(row, col);
                        let raw = grid.cell_raw_bytes(row, col);
                        extras
                            .grid_panel
                            .open_value_viewer(ValueViewerState::inspect(
                                row, col, &col_meta, full, raw,
                            ));
                    }
                }
                cx.notify();
            }
            GridAction::PrefetchNextPage => {
                if let Some(extras) = self.tab_extras.get(&tab_id)
                    && let Some(result_tab_id) = extras.bound_result_tab_id
                {
                    let _ = self.runtime.try_send(RuntimeCommand::FetchNextPage {
                        tab_id,
                        result_tab_id,
                    });
                }
            }
        }
    }

    fn handle_grid_toolbar_action(
        &mut self,
        tab_id: u64,
        action: GridPanelToolbarAction,
        cx: &mut Context<Self>,
    ) {
        let Some(extras) = self.tab_extras.get_mut(&tab_id) else {
            return;
        };
        let grid_entity = extras.grid_state.clone();
        match action {
            GridPanelToolbarAction::InsertRow => {
                if let Some(ctrl) = extras.grid_panel.edit.as_mut() {
                    match ctrl.stage_blank_insert() {
                        Ok(_) => {
                            grid_entity.update(cx, |g, cx| {
                                extras.grid_panel.sync_overlay_to_grid(g);
                                cx.notify();
                            });
                            self.notice =
                                "Draft row inserted — edit cells and Review SQL".into();
                        }
                        Err(err) => self.notice = err,
                    }
                }
            }
            GridPanelToolbarAction::DeleteSelectedRow => {
                if let Some((row, _)) = grid_entity.read(cx).selected_cell()
                    && let Some(ctrl) = extras.grid_panel.edit.as_mut()
                {
                    match ctrl.stage_delete(row) {
                        Ok(_) => {
                            grid_entity.update(cx, |g, cx| {
                                extras.grid_panel.sync_overlay_to_grid(g);
                                cx.notify();
                            });
                            self.notice = format!("Staged DELETE for row {}", row + 1);
                        }
                        Err(err) => self.notice = err,
                    }
                }
            }
            GridPanelToolbarAction::OpenReviewSql => match extras.grid_panel.open_review_sql() {
                Ok(_) => {
                    grid_entity.update(cx, |g, cx| {
                        extras.grid_panel.sync_overlay_to_grid(g);
                        cx.notify();
                    });
                    self.notice = "Reviewing SQL batch before commit".into();
                }
                Err(err) => self.notice = err,
            },
            GridPanelToolbarAction::RollbackLocal => match extras.grid_panel.rollback_local() {
                Ok(()) => {
                    grid_entity.update(cx, |g, cx| {
                        extras.grid_panel.sync_overlay_to_grid(g);
                        cx.notify();
                    });
                    self.notice = "Rolled back local edits to server state".into();
                }
                Err(err) => self.notice = err,
            },
            GridPanelToolbarAction::OpenValueViewer => {
                if let Some((row, col)) = grid_entity.read(cx).selected_cell() {
                    let grid = grid_entity.read(cx);
                    if let Some(col_meta) = grid.table().columns().get(col).cloned() {
                        let full = grid.cell_full_value(row, col);
                        let raw = grid.cell_raw_bytes(row, col);
                        extras
                            .grid_panel
                            .open_value_viewer(ValueViewerState::inspect(
                                row, col, &col_meta, full, raw,
                            ));
                    }
                }
            }
            GridPanelToolbarAction::CancelQuery => {
                if ui_kit::perf::enabled() {
                    self.perf_cancel_sent.insert(tab_id, Instant::now());
                }
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::CancelTabQuery { tab_id });
                self.notice = "Cancelling active query...".into();
            }
        }
        cx.notify();
    }

    fn confirm_grid_review_commit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(extras) = self.tab_extras.get_mut(&tab_id) else {
            return;
        };
        let result_tab_id = extras.bound_result_tab_id.unwrap_or(0);
        match extras.grid_panel.confirm_commit() {
            Ok(sql_batch) => {
                let _ = self.runtime.try_send(RuntimeCommand::CommitEditBatch {
                    tab_id,
                    result_tab_id,
                    sql_batch,
                });
                self.notice = "Committing reviewed SQL transaction...".into();
            }
            Err(err) => {
                self.notice = err;
            }
        }
        cx.notify();
    }

    fn close_grid_review_modal(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
            let _ = extras.grid_panel.close_review_sql();
            let grid = extras.grid_state.clone();
            grid.update(cx, |g, cx| {
                extras.grid_panel.sync_overlay_to_grid(g);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn catalog_for_profile(&mut self, profile_id: Option<&str>) -> Arc<SchemaCacheCatalog> {
        let Some(pid) = profile_id else {
            return Arc::new(SchemaCacheCatalog::default());
        };
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == pid) else {
            return Arc::new(SchemaCacheCatalog::default());
        };
        let signature = (
            rt.schema_cache.table_count(),
            rt.schema_cache.schema_count(),
        );
        if let Some((tables, schemas, catalog)) = self.autocomplete_catalogs.get(pid)
            && (*tables, *schemas) == signature
        {
            return Arc::clone(catalog);
        }
        let catalog = Arc::new(SchemaCacheCatalog::from_schema_cache(&rt.schema_cache));
        self.autocomplete_catalogs.insert(
            pid.to_string(),
            (signature.0, signature.1, Arc::clone(&catalog)),
        );
        catalog
    }

    fn refresh_active_autocomplete(&mut self, explicit: bool, cx: &mut Context<Self>) {
        let perf = ui_kit::perf::start();
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let profile_id = tab.core.profile_id.clone();
        let editor_entity = tab.editor.clone();
        let catalog = self.catalog_for_profile(profile_id.as_deref());
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            let editor_ref = editor_entity.read(cx);
            tab.core
                .autocomplete
                .refresh(editor_ref, catalog.as_ref(), explicit);
            self.autocomplete_scroll.scroll_to_item(0);
        }
        ui_kit::perf::finish("autocomplete_ms", perf);
        cx.notify();
    }

    /// A popup navigation key from the editor; `false` leaves it to the editor.
    fn handle_completion_key(&mut self, key: CompletionKey, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return false;
        };
        if !tab.core.autocomplete.is_open() {
            return false;
        }
        let editor_entity = tab.editor.clone();
        let used = editor_entity.update(cx, |editor, cx| {
            let used = tab.core.autocomplete.handle_key(key, editor);
            cx.notify();
            used
        });
        self.autocomplete_scroll
            .scroll_to_item(tab.core.autocomplete.selected);
        cx.notify();
        used
    }

    fn accept_active_autocomplete(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let editor_entity = tab.editor.clone();
        editor_entity.update(cx, |editor, cx| {
            tab.core.autocomplete.accept_index(index, editor);
            cx.notify();
        });
        cx.notify();
    }

    fn format_active_editor(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let editor_entity = tab.editor.clone();
        editor_entity.update(cx, |editor, cx| {
            tab.core.format_document(editor);
            cx.notify();
        });
        if let Some(msg) = tab.core.status_message.clone() {
            self.notice = msg;
        }
        cx.notify();
    }

    fn run_active_editor(&mut self, scope: RunScope, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let editor_entity = tab.editor.clone();
        let ctx = self.param_context_for_profile(tab.core.profile_id.as_deref());
        let dispatch = {
            let editor_ref = editor_entity.read(cx);
            self.editor_tabs[self.active_editor_tab]
                .core
                .start_execution(editor_ref, scope, ctx)
        };
        if let Some(dispatch) = dispatch {
            self.dispatch_editor_statements(dispatch, cx);
        } else {
            let core = &self.editor_tabs[self.active_editor_tab].core;
            if let Some(focus) = core.pending_param_form.as_ref().and_then(|f| f.focused) {
                self.active_field = ActiveField::ParamField(focus);
            }
            if let Some(msg) = core.status_message.clone() {
                self.notice = msg;
            }
        }
        cx.notify();
    }

    fn handle_param_form_action(
        &mut self,
        action: ParamFormAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let profile_id = tab.core.profile_id.clone();
        match action {
            ParamFormAction::Focus(id) => {
                if let Some(form) = tab.core.pending_param_form.as_mut() {
                    form.focus(id);
                    self.active_field = ActiveField::ParamField(id);
                    window.focus(&self.focus_handle);
                }
            }
            ParamFormAction::ToggleNull(idx) => {
                if let Some(form) = tab.core.pending_param_form.as_mut() {
                    form.toggle_null(idx);
                }
            }
            ParamFormAction::ToggleSaveParamValues => {
                let enabled = tab
                    .core
                    .pending_param_form
                    .as_mut()
                    .map(|f| f.toggle_save_param_values());
                if let (Some(enabled), Some(pid)) = (enabled, profile_id) {
                    self.set_save_param_values(&pid, enabled);
                }
            }
            ParamFormAction::Run => self.submit_param_form(cx),
            ParamFormAction::Cancel => {
                tab.core.cancel_param_form();
                if matches!(self.active_field, ActiveField::ParamField(_)) {
                    self.active_field = ActiveField::None;
                }
                self.notice = "Execution cancelled".into();
            }
        }
        cx.notify();
    }

    fn submit_param_form(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let dispatch = tab.core.submit_param_form();
        let form_closed = tab.core.pending_param_form.is_none();
        let msg = tab.core.status_message.clone();
        if form_closed && matches!(self.active_field, ActiveField::ParamField(_)) {
            self.active_field = ActiveField::None;
        }
        if let Some(dispatch) = dispatch {
            self.dispatch_editor_statements(dispatch, cx);
        } else if let Some(msg) = msg {
            self.notice = msg;
        }
        cx.notify();
    }

    fn confirm_unsafe_dml(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        if let Some(dispatch) = tab.core.confirm_unsafe_execution() {
            self.dispatch_editor_statements(dispatch, cx);
        }
        cx.notify();
    }

    fn cancel_unsafe_dml(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            tab.core.cancel_unsafe_execution();
            if let Some(msg) = tab.core.status_message.clone() {
                self.notice = msg;
            }
        }
        cx.notify();
    }

    fn auto_bind_active_tab_if_needed(&mut self, profile_id: &str) {
        let valid_ids: std::collections::HashSet<&str> = self
            .profiles
            .iter()
            .map(|p| p.profile.id.as_str())
            .collect();
        let is_query = self
            .editor_tabs
            .get(self.active_editor_tab)
            .is_some_and(|t| !self.tab_kinds.contains_key(&t.core.id.0));
        if !valid_ids.contains(profile_id) || !is_query {
            return;
        }
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            let needs_bind = match tab.core.profile_id.as_deref() {
                None => true,
                Some(pid) => !valid_ids.contains(pid),
            };
            if needs_bind {
                tab.core.profile_id = Some(profile_id.to_string());
                tab.core.needs_connection_picker = false;
            }
        }
    }

    fn dispatch_editor_statements(&mut self, dispatch: ExecutionDispatch, _cx: &mut Context<Self>) {
        let ExecutionDispatch { statements, params } = dispatch;
        if let Some(active_pid) = self.active_profile_id.clone() {
            self.auto_bind_active_tab_if_needed(&active_pid);
        }
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let tab_id = tab.core.id.0;
        let Some(profile_id) = tab.core.profile_id.clone() else {
            tab.core.needs_connection_picker = true;
            for (rtid, _) in &statements {
                tab.core.on_query_error(
                    *rtid,
                    "Select a connection profile before running SQL".into(),
                );
            }
            self.notice = "Select a connection for this SQL tab first".into();
            return;
        };
        let Some(profile) = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| rt.profile.clone())
        else {
            for (rtid, _) in &statements {
                tab.core.on_query_error(
                    *rtid,
                    format!("Connection profile '{profile_id}' not found"),
                );
            }
            self.notice = "Bound connection profile no longer exists".into();
            return;
        };

        if let Some(extras) = self.tab_extras.get_mut(&tab_id) {
            if statements
                .iter()
                .any(|(_, sql)| changes_name_resolution(sql))
            {
                extras.moved_names_on = Some(profile_id.clone());
            }
            extras.last_params = params.clone();
            extras.results_view = ResultsView::Results;
            extras.explain = None;
        }
        if statements.iter().any(|(_, sql)| changes_catalog(sql))
            && let Some(rt) = self.profile_mut(&profile_id)
        {
            rt.search_path_names = None;
        }
        let _ = self.runtime.try_send(RuntimeCommand::ExecuteStatements {
            tab_id,
            profile_id,
            config: profile.config,
            prompt_password: None,
            policy: profile.password_policy,
            statements,
            params,
        });
    }

    /// Run one `SELECT` result again in place. `false` when it is not safe or
    /// not possible to do so.
    fn reload_result(&mut self, tab_id: u64, result_tab_id: u64) -> bool {
        let params = self
            .tab_extras
            .get(&tab_id)
            .map(|e| e.last_params.clone())
            .unwrap_or_default();
        let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) else {
            return false;
        };
        let Some(profile) = tab.core.profile_id.as_deref().and_then(|pid| {
            self.profiles
                .iter()
                .find(|p| p.profile.id == pid)
                .map(|rt| rt.profile.clone())
        }) else {
            return false;
        };
        let Some(result) = tab
            .core
            .result_tabs
            .iter_mut()
            .find(|r| r.id == result_tab_id && is_plain_select(&r.sql))
        else {
            return false;
        };
        let sql = result.sql.clone();
        let title = std::mem::take(&mut result.title);
        *result = QueryResultTab::new(result_tab_id, result.statement_index, sql.clone());
        result.title = title;
        self.runtime.try_send(RuntimeCommand::ExecuteStatements {
            tab_id,
            profile_id: profile.id,
            config: profile.config,
            prompt_password: None,
            policy: profile.password_policy,
            statements: vec![(result_tab_id, sql)],
            params,
        })
    }

    fn bind_active_tab_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        let mut bindings_changed = false;
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            bindings_changed = tab.core.bind_profile(profile_id, &mut self.file_bindings);
        }
        if bindings_changed {
            let _ = self
                .runtime
                .try_send(RuntimeCommand::SaveFileBindings(self.file_bindings.clone()));
        }
        self.sync_editor_schema_caches(cx);
        cx.notify();
    }

    fn open_file_dialog(
        &mut self,
        mode: FilePathDialogMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_path = self
            .editor_tabs
            .get(self.active_editor_tab)
            .and_then(|t| t.core.file_path.as_ref())
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.file_dialog = Some(FilePathDialogState {
            mode,
            path: default_path,
        });
        self.active_field = ActiveField::SqlFilePath;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn save_active_sql_or_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        if let Some(path) = tab.core.file_path.clone() {
            let content = tab.editor.read(cx).text();
            let _ = self.runtime.try_send(RuntimeCommand::SaveSqlFile {
                tab_id: tab.core.id.0,
                path,
                content,
            });
            self.notice = "Saving .sql file...".into();
            cx.notify();
        } else {
            self.open_file_dialog(FilePathDialogMode::Save, window, cx);
        }
    }

    fn submit_file_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.file_dialog.clone() else {
            return;
        };
        let raw = dialog.path.trim();
        if raw.is_empty() {
            self.notice = "Enter a .sql file path".into();
            cx.notify();
            return;
        }
        let path = PathBuf::from(raw);
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let tab_id = tab.core.id.0;
        match dialog.mode {
            FilePathDialogMode::Open => {
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::OpenSqlFile { tab_id, path });
                self.notice = format!("Opening {raw}...");
            }
            FilePathDialogMode::Save => {
                let content = tab.editor.read(cx).text();
                let _ = self.runtime.try_send(RuntimeCommand::SaveSqlFile {
                    tab_id,
                    path,
                    content,
                });
                self.notice = format!("Saving {raw}...");
            }
        }
        self.file_dialog = None;
        self.active_field = ActiveField::None;
        cx.notify();
    }

    fn handle_editor_action(
        &mut self,
        action: SqlEditorAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_field = ActiveField::None;
        match action {
            SqlEditorAction::TextChanged => {
                self.refresh_active_autocomplete(false, cx);
            }
            SqlEditorAction::TriggerAutocomplete => {
                self.refresh_active_autocomplete(true, cx);
            }
            SqlEditorAction::CursorMoved => {
                if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                    tab.core.autocomplete.dismiss();
                }
                cx.notify();
            }
            SqlEditorAction::RunAtCursor => {
                self.run_editor_smart(cx);
            }
            SqlEditorAction::FormatDocument => {
                self.format_active_editor(cx);
            }
            SqlEditorAction::SaveFile => {
                self.save_active_sql_or_prompt(window, cx);
            }
        }
    }

    fn open_export_for_query_result(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let engine = self
            .editor_tabs
            .iter()
            .find(|t| t.core.id.0 == tab_id)
            .and_then(|t| t.core.profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
            .map(|rt| rt.profile.config.engine)
            .unwrap_or(DbEngine::Postgres);
        let table_hint = self
            .tab_extras
            .get(&tab_id)
            .and_then(|ex| ex.last_table_hint.clone());
        self.export_dialog = Some(ExportDialogState::for_query_result(engine, table_hint));
        self.active_field = ActiveField::ExportPath;
        cx.notify();
    }

    fn open_export_for_schema_table(
        &mut self,
        profile_id: &str,
        schema: String,
        table: String,
        cx: &mut Context<Self>,
    ) {
        let engine = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| rt.profile.config.engine)
            .unwrap_or(DbEngine::Postgres);
        self.export_dialog = Some(ExportDialogState::for_schema_table(engine, schema, table));
        self.export_profile_id = Some(profile_id.to_string());
        self.active_field = ActiveField::ExportPath;
        cx.notify();
    }

    fn handle_export_action(
        &mut self,
        action: ExportDialogAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ExportDialogAction::SetFormat(fmt) => {
                if let Some(dialog) = &mut self.export_dialog {
                    dialog.set_format(fmt);
                }
                cx.notify();
            }
            ExportDialogAction::ToggleBom => {
                if let Some(dialog) = &mut self.export_dialog {
                    dialog.include_bom = !dialog.include_bom;
                }
                cx.notify();
            }
            ExportDialogAction::FocusPath => {
                self.active_field = ActiveField::ExportPath;
                window.focus(&self.focus_handle);
                cx.notify();
            }
            ExportDialogAction::Xlsx(xlsx_action) => {
                if let Some(dialog) = &mut self.export_dialog
                    && !dialog.xlsx.apply(xlsx_action)
                {
                    self.active_field = ActiveField::ExportSheetName;
                    window.focus(&self.focus_handle);
                }
                cx.notify();
            }
            ExportDialogAction::Cancel => {
                self.export_dialog = None;
                if matches!(
                    self.active_field,
                    ActiveField::ExportPath | ActiveField::ExportSheetName
                ) {
                    self.active_field = ActiveField::None;
                }
                cx.notify();
            }
            ExportDialogAction::ConfirmExport => {
                let Some(dialog) = self.export_dialog.as_mut() else {
                    return;
                };
                let path_raw = dialog.output_path.trim().to_string();
                if path_raw.is_empty() {
                    dialog.error = Some("Output file path is required".into());
                    cx.notify();
                    return;
                }
                let path = PathBuf::from(path_raw);
                let options = dialog.to_export_options();
                let source = dialog.source.clone();
                dialog.exporting = true;
                dialog.error = None;
                dialog.last_stats = None;

                match source {
                    ExportSource::QueryResult => {
                        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
                            return;
                        };
                        let tab_id = tab.core.id.0;
                        let Some(extras) = self.tab_extras.get(&tab_id) else {
                            return;
                        };
                        let grid = extras.grid_state.read(cx);
                        let columns = grid.table().columns().to_vec();
                        let pages = grid.table().pages().to_vec();
                        let _ = self.runtime.try_send(RuntimeCommand::ExportQueryResult {
                            path,
                            columns,
                            pages,
                            options,
                        });
                        self.notice = "Exporting query result...".into();
                    }
                    ExportSource::Table { schema, table } => {
                        let profile_opt = self
                            .export_profile_id
                            .as_deref()
                            .and_then(|id| self.profiles.iter().find(|p| p.profile.id == id))
                            .map(|rt| rt.profile.clone());
                        let Some(profile) = profile_opt else {
                            if let Some(d) = &mut self.export_dialog {
                                d.exporting = false;
                                d.error =
                                    Some("No connected profile selected for table export".into());
                            }
                            cx.notify();
                            return;
                        };
                        let profile_id = profile.id.clone();
                        let sent = self.runtime.try_send(RuntimeCommand::ExportSchemaTable {
                            profile_id: profile.id,
                            config: profile.config,
                            // AlwaysAsk: the runtime reuses the password typed at connect.
                            prompt_password: None,
                            policy: profile.password_policy,
                            schema,
                            table,
                            path,
                            options,
                        });
                        if sent {
                            self.begin_job_session(JobKind::Export, &profile_id);
                            self.notice = "Streaming table export...".into();
                        } else {
                            if let Some(d) = &mut self.export_dialog {
                                d.exporting = false;
                                d.error = Some("Runtime busy — export not started".into());
                            }
                            self.notice = "Runtime busy — export not started".into();
                        }
                    }
                }
                cx.notify();
            }
        }
    }

    fn active_field_mut(&mut self) -> Option<&mut String> {
        match self.active_field {
            ActiveField::None | ActiveField::ErFilter => None,
            ActiveField::MonitorFilter => self.monitor_filter_mut(),
            ActiveField::TableFilter => {
                let tab_id = self.active_tab_id()?;
                self.table_tab_mut(tab_id).map(|t| &mut t.filter)
            }
            ActiveField::SchemaFilter => Some(&mut self.schema_filter),
            ActiveField::HistorySearch => Some(&mut self.history_search),
            ActiveField::PromptPassword => self.password_prompt.as_mut().map(|p| &mut p.password),
            ActiveField::SqlFilePath => self.file_dialog.as_mut().map(|d| &mut d.path),
            ActiveField::ExportPath => self.export_dialog.as_mut().map(|d| &mut d.output_path),
            ActiveField::ExportSheetName => {
                self.export_dialog.as_mut().map(|d| &mut d.xlsx.sheet_name)
            }
            ActiveField::FormName => self.profile_form.as_mut().map(|f| &mut f.name),
            ActiveField::FormHost => self.profile_form.as_mut().map(|f| &mut f.host),
            ActiveField::FormPort => self.profile_form.as_mut().map(|f| &mut f.port),
            ActiveField::FormDatabase => self.profile_form.as_mut().map(|f| &mut f.database),
            ActiveField::FormUsername => self.profile_form.as_mut().map(|f| &mut f.username),
            ActiveField::FormPassword => self.profile_form.as_mut().map(|f| &mut f.password),
            ActiveField::FormFilePath => self.profile_form.as_mut().map(|f| &mut f.file_path),
            ActiveField::Ssh(field) => self
                .profile_form
                .as_mut()
                .and_then(|f| f.ssh.field_mut(field)),
            ActiveField::SshSecret => self
                .ssh_secret_prompts
                .front_mut()
                .map(SshSecretPromptState::value_mut),
            ActiveField::ParamField(id) => self
                .editor_tabs
                .get_mut(self.active_editor_tab)
                .and_then(|t| t.core.pending_param_form.as_mut())
                .and_then(|f| f.field_text_mut(id)),
        }
    }

    /// A modal dialog covers the window; global shortcuts are off.
    fn modal_open(&self) -> bool {
        self.profile_form.is_some() || self.data_tools.dialog_open()
            || self.export_dialog.is_some()
            || self.password_prompt.is_some()
            || self.delete_confirm.is_some()
            || self.close_tab_prompt.is_some()
            || !self.ssh_secret_prompts.is_empty()
            || !self.host_key_modals.is_empty()
            || self
                .editor_tabs
                .get(self.active_editor_tab)
                .is_some_and(|tab| {
                    tab.core.pending_param_form.is_some()
                        || tab.core.pending_unsafe_confirm.is_some()
                        || self
                            .tab_extras
                            .get(&tab.core.id.0)
                            .is_some_and(|e| e.grid_panel.review_sql_open)
                })
    }

    /// Something covers the window: keys belong to it, not to the editor or grid
    /// behind it.
    fn dialog_open(&self) -> bool {
        self.modal_open() || self.palette.is_some() || self.menu.is_some()
    }

    /// Application-wide shortcuts. The editor and grid consume their own keys
    /// first.
    fn handle_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = event.keystroke.key.to_ascii_lowercase();
        let mods = &event.keystroke.modifiers;
        let primary = mods.control || mods.platform;
        let command = match (primary, mods.alt, mods.shift, key.as_str()) {
            (true, false, false, "k") => UiCommand::OpenPalette,
            (true, false, false, "b") => UiCommand::ToggleSidebar,
            (true, false, false, "e") => UiCommand::Explain,
            (true, false, false, "o") => UiCommand::OpenFile,
            (true, false, false, "s") => UiCommand::SaveFile,
            (true, false, _, "enter") => UiCommand::Run,
            (false, true, false, "n") => UiCommand::NewQuery { profile_id: None },
            (false, true, false, "x") => UiCommand::RunAll,
            (false, true, true, "f") => UiCommand::Format,
            _ => return false,
        };
        self.run_command(command, window, cx);
        true
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The mandatory host-key modal is modal: it swallows keys; Escape = Reject.
        if !self.host_key_modals.is_empty() {
            if event.keystroke.key.as_str() == "escape" {
                self.resolve_host_key_modal(HostKeyModalAction::Reject, cx);
            }
            return;
        }
        if self.handle_data_tool_key(event, cx) {
            return;
        }
        if self.palette.is_some() {
            self.handle_palette_key(event, window, cx);
            return;
        }
        if event.keystroke.key.as_str() == "escape"
            && (self.menu.is_some() || self.delete_confirm.is_some())
        {
            self.menu = None;
            self.delete_confirm = None;
            self.focus_editor = true;
            cx.notify();
            return;
        }
        if !self.modal_open() && self.handle_shortcut(event, window, cx) {
            return;
        }
        if self.active_field == ActiveField::None {
            return;
        }
        if self.active_field == ActiveField::ErFilter {
            self.handle_er_filter_key(event, cx);
            return;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;

        if self.active_field == ActiveField::SshSecret {
            match key {
                "escape" => {
                    self.handle_ssh_secret_action(SshSecretPromptAction::Cancel, cx);
                    return;
                }
                "enter" => {
                    self.handle_ssh_secret_action(SshSecretPromptAction::Submit, cx);
                    return;
                }
                _ => {}
            }
        }
        if let ActiveField::Ssh(field) = self.active_field {
            match key {
                "tab" => {
                    if let Some(form) = &self.profile_form {
                        self.active_field = form
                            .ssh
                            .next_field(Some(field))
                            .map_or(ActiveField::FormName, ActiveField::Ssh);
                    }
                    cx.notify();
                    return;
                }
                "v" if mods.control || mods.platform => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        let clean: String =
                            text.chars().filter(|&c| c != '\r' && c != '\n').collect();
                        if let Some(form) = &mut self.profile_form {
                            form.ssh.insert_text(field, &clean);
                        }
                        cx.notify();
                    }
                    return;
                }
                _ => {}
            }
        }

        match key {
            "escape" if matches!(self.active_field, ActiveField::ParamField(_)) => {
                if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                    tab.core.cancel_param_form();
                }
                self.active_field = ActiveField::None;
                self.notice = "Execution cancelled".into();
                cx.notify();
                return;
            }
            "enter" if matches!(self.active_field, ActiveField::ParamField(_)) => {
                self.submit_param_form(cx);
                return;
            }
            "tab" if matches!(self.active_field, ActiveField::ParamField(_)) => {
                if let Some(next) = self
                    .editor_tabs
                    .get_mut(self.active_editor_tab)
                    .and_then(|t| t.core.pending_param_form.as_mut())
                    .and_then(|f| f.focus_next())
                {
                    self.active_field = ActiveField::ParamField(next);
                }
                cx.notify();
                return;
            }
            "escape" => {
                if self.export_dialog.is_some() {
                    self.export_dialog = None;
                } else if self.file_dialog.is_some() {
                    self.file_dialog = None;
                } else if self.password_prompt.is_some() {
                    self.password_prompt = None;
                } else if self.profile_form.is_some() {
                    self.profile_form = None;
                } else if self.active_field == ActiveField::SchemaFilter {
                    self.schema_filter.clear();
                    self.rebuild_schema_tree(cx);
                }
                self.active_field = ActiveField::None;
                cx.notify();
                return;
            }
            "enter" => {
                if self.active_field == ActiveField::TableFilter {
                    if let Some(tab_id) = self.active_tab_id() {
                        self.load_table_data(tab_id, cx);
                    }
                    cx.notify();
                } else if self.active_field == ActiveField::SqlFilePath {
                    self.submit_file_dialog(cx);
                } else if self.active_field == ActiveField::PromptPassword {
                    self.submit_password_prompt(cx);
                } else if matches!(
                    self.active_field,
                    ActiveField::FormName
                        | ActiveField::FormHost
                        | ActiveField::FormPort
                        | ActiveField::FormDatabase
                        | ActiveField::FormUsername
                        | ActiveField::FormPassword
                        | ActiveField::FormFilePath
                        | ActiveField::Ssh(_)
                ) {
                    self.submit_profile_form(cx);
                }
                return;
            }
            "tab" => {
                self.field_all_selected = false;
                self.active_field = match self.active_field {
                    ActiveField::FormName => ActiveField::FormHost,
                    ActiveField::FormHost => ActiveField::FormPort,
                    ActiveField::FormPort => ActiveField::FormDatabase,
                    ActiveField::FormDatabase => ActiveField::FormUsername,
                    ActiveField::FormUsername => ActiveField::FormPassword,
                    ActiveField::FormPassword => ActiveField::FormName,
                    other => other,
                };
                cx.notify();
                return;
            }
            "a" if mods.control || mods.platform => {
                if self.active_field_mut().is_some_and(|b| !b.is_empty()) {
                    self.field_all_selected = true;
                    cx.notify();
                }
                return;
            }
            "c" if (mods.control || mods.platform) && self.field_all_selected => {
                if !matches!(
                    self.active_field,
                    ActiveField::FormPassword | ActiveField::PromptPassword | ActiveField::SshSecret
                ) && let Some(buf) = self.active_field_mut()
                {
                    let text = buf.clone();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                return;
            }
            "backspace" | "delete" => {
                let clear_all = std::mem::take(&mut self.field_all_selected);
                if let Some(buf) = self.active_field_mut() {
                    if clear_all {
                        buf.clear();
                    } else if key == "backspace" {
                        buf.pop();
                    }
                }
                if self.active_field == ActiveField::SchemaFilter {
                    self.rebuild_schema_tree(cx);
                }
                cx.notify();
                return;
            }
            "v" if mods.control || mods.platform => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    let clean: String = text.chars().filter(|&c| c != '\r' && c != '\n').collect();
                    let is_port = self.active_field == ActiveField::FormPort;
                    let clear_all = std::mem::take(&mut self.field_all_selected);
                    if let Some(buf) = self.active_field_mut() {
                        if clear_all {
                            buf.clear();
                        }
                        if is_port {
                            buf.extend(clean.chars().filter(char::is_ascii_digit));
                        } else {
                            buf.push_str(&clean);
                        }
                    }
                    if self.active_field == ActiveField::SchemaFilter {
                        self.rebuild_schema_tree(cx);
                    }
                    cx.notify();
                }
                return;
            }
            _ => {}
        }

        if mods.control || mods.alt || mods.platform {
            return;
        }

        let typed = typed_text(&event.keystroke);
        if let (ActiveField::Ssh(field), Some(key_char)) = (self.active_field, typed.as_ref()) {
            let clean: String = key_char.chars().filter(|c| !c.is_control()).collect();
            if let Some(form) = &mut self.profile_form
                && form.ssh.insert_text(field, &clean)
            {
                cx.notify();
            }
            return;
        }

        if let Some(ref key_char) = typed {
            let is_port = self.active_field == ActiveField::FormPort;
            let clear_all = std::mem::take(&mut self.field_all_selected);
            let mut changed = false;
            if let Some(buf) = self.active_field_mut() {
                if clear_all && key_char.chars().any(|ch| !ch.is_control() && (!is_port || ch.is_ascii_digit())) {
                    buf.clear();
                }
                for ch in key_char.chars() {
                    if ch.is_control() {
                        continue;
                    }
                    if is_port && !ch.is_ascii_digit() {
                        continue;
                    }
                    buf.push(ch);
                    changed = true;
                }
            }
            if changed {
                if self.active_field == ActiveField::SchemaFilter {
                    self.rebuild_schema_tree(cx);
                }
                cx.notify();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_button(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        bg: Hsla,
        bg_hover: Hsla,
        text_color: Hsla,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        div()
            .id(id.into())
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(t.radius_sm))
            .bg(bg)
            .hover(move |s| s.bg(bg_hover))
            .text_size(px(t.text_xs))
            .text_color(text_color)
            .cursor_pointer()
            .child(label.into())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _ev, window, cx| {
                    on_click(this, window, cx);
                }),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_input_field(
        &self,
        id: &'static str,
        label: &'static str,
        value: &str,
        placeholder: &'static str,
        masked: bool,
        field: ActiveField,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        let focused = self.active_field == field;
        let display = if value.is_empty() {
            placeholder.to_string()
        } else if masked {
            "•".repeat(value.chars().count())
        } else {
            value.to_string()
        };
        let text_color = if value.is_empty() {
            t.text_muted
        } else {
            t.text_primary
        };
        let border_color = if focused {
            t.border_focus
        } else {
            t.border_default
        };

        let selected = focused && self.field_all_selected && !value.is_empty();
        let caret = div()
            .flex_none()
            .w(px(1.5))
            .h(px(14.0))
            .bg(t.border_focus);

        let content = if value.is_empty() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .when(focused, |row| row.child(caret))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(t.text_muted)
                        .child(placeholder),
                )
        } else {
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(text_color)
                        .when(selected, |d| d.bg(t.bg_selected).rounded(px(2.0)).px(px(2.0)))
                        .child(display),
                )
                .when(focused && !selected, |row| row.child(caret))
        };

        div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(
                div()
                    .text_size(px(t.text_xs))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_secondary)
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .flex()
                    .flex_row()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .h(px(30.0))
                    .px(px(9.0))
                    .rounded(px(t.radius_sm))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(border_color)
                    .text_size(px(t.text_sm))
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, window, cx| {
                            this.active_field = field;
                            this.field_all_selected = false;
                            window.focus(&this.focus_handle);
                            cx.notify();
                        }),
                    )
                    .child(content),
            )
    }

    fn render_profile_form(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        let engine_name = engine_label(form.engine);
        let title = if form.editing_id.is_some() {
            format!("Edit {engine_name} Profile")
        } else {
            format!("New {engine_name} Profile")
        };

        let view_for_engine = cx.entity().clone();
        let engine_switcher = render_engine_switcher(form.engine, t, move |engine, _window, cx| {
            view_for_engine.update(cx, |this, cx| {
                if let Some(f) = &mut this.profile_form {
                    f.switch_engine(engine);
                }
                cx.notify();
            });
        });

        let mut body = div()
            .id("profile-form-scroll")
            .flex()
            .flex_col()
            .gap(px(10.0))
            .max_h(px(520.0))
            .overflow_y_scroll()
            .px(px(t.spacing_lg))
            .py(px(t.spacing_md))
            .child(engine_switcher)
            .child(self.render_input_field(
                "field-name",
                "Connection Name",
                &form.name,
                "Local Database",
                false,
                ActiveField::FormName,
                cx,
            ));

        if form.engine == DbEngine::Sqlite {
            body = body
                .child(self.render_input_field(
                    "field-sqlite-path",
                    "SQLite File Path (or :memory:)",
                    &form.file_path,
                    "C:\\data\\app.sqlite",
                    false,
                    ActiveField::FormFilePath,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(t.radius_sm))
                        .bg(t.bg_surface)
                        .border_1()
                        .border_color(t.border_subtle)
                        .child(
                            div()
                                .text_size(px(t.text_xs))
                                .text_color(t.text_secondary)
                                .child("Open Mode"),
                        )
                        .child(self.render_button(
                            "btn-toggle-sqlite-ro",
                            if form.read_only {
                                "Read-Only"
                            } else {
                                "Read-Write (auto RO if unwritable)"
                            },
                            t.bg_surface_elevated,
                            t.bg_hover,
                            t.text_primary,
                            |this, _window, cx| {
                                if let Some(f) = &mut this.profile_form {
                                    f.read_only = !f.read_only;
                                    cx.notify();
                                }
                            },
                            cx,
                        )),
                );
        } else {
            let port_ph = if form.engine == DbEngine::MySql {
                "3306"
            } else {
                "5432"
            };
            let user_ph = if form.engine == DbEngine::MySql {
                "root"
            } else {
                "postgres"
            };
            body = body
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().child(self.render_input_field(
                            "field-host",
                            "Host",
                            &form.host,
                            "localhost",
                            false,
                            ActiveField::FormHost,
                            cx,
                        )))
                        .child(div().w(px(96.0)).child(self.render_input_field(
                            "field-port",
                            "Port",
                            &form.port,
                            port_ph,
                            false,
                            ActiveField::FormPort,
                            cx,
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().child(self.render_input_field(
                            "field-db",
                            "Database",
                            &form.database,
                            "postgres",
                            false,
                            ActiveField::FormDatabase,
                            cx,
                        )))
                        .child(div().flex_1().min_w_0().child(self.render_input_field(
                            "field-user",
                            "Username",
                            &form.username,
                            user_ph,
                            false,
                            ActiveField::FormUsername,
                            cx,
                        ))),
                );

            if form.password_policy == PasswordPolicy::Save {
                body = body.child(self.render_input_field(
                    "field-password",
                    "Password (stored in Credential Manager)",
                    &form.password,
                    if form.editing_id.is_some() {
                        "(unchanged if blank)"
                    } else {
                        "Optional"
                    },
                    true,
                    ActiveField::FormPassword,
                    cx,
                ));
            }

            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t.radius_sm))
                            .bg(t.bg_surface)
                            .border_1()
                            .border_color(t.border_subtle)
                            .child(
                                div()
                                    .text_size(px(t.text_xs))
                                    .text_color(t.text_secondary)
                                    .child("SSL Mode"),
                            )
                            .child(self.render_button(
                                "btn-cycle-ssl",
                                ssl_mode_label(form.ssl_mode),
                                t.bg_surface_elevated,
                                t.bg_hover,
                                t.text_primary,
                                |this, _window, cx| {
                                    if let Some(f) = &mut this.profile_form {
                                        f.ssl_mode = next_ssl_mode(f.ssl_mode);
                                        cx.notify();
                                    }
                                },
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t.radius_sm))
                            .bg(t.bg_surface)
                            .border_1()
                            .border_color(t.border_subtle)
                            .child(
                                div()
                                    .text_size(px(t.text_xs))
                                    .text_color(t.text_secondary)
                                    .child("Password"),
                            )
                            .child(self.render_button(
                                "btn-toggle-policy",
                                form.password_policy.label(),
                                t.bg_surface_elevated,
                                t.bg_hover,
                                t.text_primary,
                                |this, _window, cx| {
                                    if let Some(f) = &mut this.profile_form {
                                        f.password_policy = f.password_policy.toggle();
                                        cx.notify();
                                    }
                                },
                                cx,
                            )),
                    ),
            );
        }

        if form.engine != DbEngine::Sqlite {
            let focused = match self.active_field {
                ActiveField::Ssh(field) => Some(field),
                _ => None,
            };
            let view_ssh = cx.entity().clone();
            body = body.child(render_ssh_profile_form(
                &form.ssh,
                focused,
                t,
                move |action, window, cx| {
                    view_ssh.update(cx, |this, cx| {
                        this.handle_ssh_form_action(action, window, cx);
                    });
                },
            ));
        }

        if let Some(ref err) = form.validation_error {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(t.radius_sm))
                    .bg(gpui::hsla(t.danger.h, t.danger.s, t.danger.l, 0.12))
                    .border_1()
                    .border_color(gpui::hsla(t.danger.h, t.danger.s, t.danger.l, 0.35))
                    .text_size(px(t.text_xs))
                    .text_color(t.danger)
                    .child(err.clone()),
            );
        }

        div()
            .id("profile-form-modal")
            .flex()
            .flex_col()
            .w(px(520.0))
            .max_h(px(680.0))
            .rounded(px(t.radius_md))
            .bg(t.bg_surface_elevated)
            .border_1()
            .border_color(t.border_strong)
            .child(
                // Modal header
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(t.spacing_lg))
                    .py(px(t.spacing_md))
                    .border_b_1()
                    .border_color(t.border_subtle)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(Icon::new(IconName::Database, t.accent).size(15.0))
                            .child(
                                div()
                                    .text_size(px(t.text_md))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text_primary)
                                    .child(title),
                            ),
                    )
                    .child(
                        icon_button("btn-form-close", IconName::Close, ButtonVariant::Ghost, t)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.profile_form = None;
                                this.active_field = ActiveField::None;
                                this.field_all_selected = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(body)
            .child(
                // Sticky modal footer
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .px(px(t.spacing_lg))
                    .py(px(t.spacing_md))
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .child(
                        ui_kit::button_base("btn-form-cancel", "Cancel", ButtonVariant::Ghost, t)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.profile_form = None;
                                this.active_field = ActiveField::None;
                                this.field_all_selected = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        ui_kit::button_base(
                            "btn-form-save",
                            "Save Connection",
                            ButtonVariant::Primary,
                            t,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.submit_profile_form(cx);
                        })),
                    ),
            )
    }

    fn render_file_path_bar(
        &self,
        dialog: &FilePathDialogState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        let action_label = match dialog.mode {
            FilePathDialogMode::Open => "Open",
            FilePathDialogMode::Save => "Save",
        };
        let prompt_label = match dialog.mode {
            FilePathDialogMode::Open => "Open .sql path:",
            FilePathDialogMode::Save => "Save .sql path:",
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .px(px(t.spacing_md))
            .py(px(t.spacing_xs + 2.0))
            .bg(t.bg_surface_elevated)
            .border_b_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(t.text_xs))
                    .text_color(t.text_secondary)
                    .child(prompt_label),
            )
            .child(div().flex_1().child(self.render_input_field(
                "input-sql-file-path",
                "",
                &dialog.path,
                "path/to/query.sql",
                false,
                ActiveField::SqlFilePath,
                cx,
            )))
            .child(self.render_button(
                "btn-sql-file-confirm",
                action_label,
                t.accent,
                t.accent_hover,
                t.text_primary,
                |this, _window, cx| this.submit_file_dialog(cx),
                cx,
            ))
            .child(self.render_button(
                "btn-sql-file-cancel",
                "Cancel",
                t.bg_surface,
                t.bg_hover,
                t.text_secondary,
                |this, _window, cx| {
                    this.file_dialog = None;
                    this.active_field = ActiveField::None;
                    cx.notify();
                },
                cx,
            ))
    }

}

trait FluentWhen: Sized {
    fn when(self, condition: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if condition { f(self) } else { self }
    }

    fn when_some<T>(self, option: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self {
        match option {
            Some(v) => f(self, v),
            None => self,
        }
    }
}

impl<E> FluentWhen for E {}

impl InvokeDbView {
    /// Keep the keyboard somewhere useful. A focused element that disappears
    /// (closed tab, dismissed overlay) would otherwise swallow every shortcut.
    fn settle_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open() {
            if !self.focus_handle.is_focused(window) {
                window.focus(&self.focus_handle);
            }
            return;
        }
        let tab = self.editor_tabs.get(self.active_editor_tab);
        let editor = tab.and_then(|t| t.editor.read(cx).focus_handle().cloned());
        if std::mem::take(&mut self.focus_editor) {
            let is_query = self.active_is_query() && self.active_field == ActiveField::None;
            match &editor {
                Some(handle) if is_query => window.focus(handle),
                _ => window.focus(&self.focus_handle),
            }
            return;
        }
        let grid = tab
            .and_then(|t| self.tab_extras.get(&t.core.id.0))
            .and_then(|e| e.grid_state.read(cx).focus_handle().cloned());
        let held = self.focus_handle.is_focused(window)
            || editor.is_some_and(|h| h.is_focused(window))
            || grid.is_some_and(|h| h.is_focused(window));
        if !held {
            window.focus(&self.focus_handle);
        }
    }
}

impl Render for InvokeDbView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.collect_notice(cx);
        self.settle_focus(window, cx);
        // Schedule post-first-paint hook ONCE so cold start (< 300 ms) performs zero blocking I/O.
        if !self.first_frame_scheduled {
            self.first_frame_scheduled = true;
            let entity = cx.entity().clone();
            window.on_next_frame(move |_window, cx| {
                entity.update(cx, |view, cx| {
                    view.on_first_frame_painted(cx);
                });
            });
        }

        let t = &self.tokens;

        let mut body_row = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .w_full();
        if self.sidebar_open {
            body_row = body_row.child(self.render_sidebar(cx));
        }
        body_row = body_row.child(self.render_workspace(cx));

        if self.history_open {
            let active_pid = self
                .editor_tabs
                .get(self.active_editor_tab)
                .and_then(|tab| tab.core.profile_id.clone())
                .or_else(|| self.active_profile_id.clone());
            let pid_for_toggle = active_pid.clone();
            let pid_for_clear = active_pid.clone();

            let v_focus = cx.entity().clone();
            let v_toggle = cx.entity().clone();
            let v_select = cx.entity().clone();
            let v_clear = cx.entity().clone();
            let v_close = cx.entity().clone();

            let history_drawer = render_history_panel(
                &self.query_history,
                active_pid.as_deref(),
                &self.history_search,
                self.active_field == ActiveField::HistorySearch,
                t,
                move |window, cx| {
                    v_focus.update(cx, |this, cx| {
                        this.active_field = ActiveField::HistorySearch;
                        window.focus(&this.focus_handle);
                        cx.notify();
                    });
                },
                move |_window, cx| {
                    if let Some(ref pid) = pid_for_toggle {
                        let pid = pid.clone();
                        v_toggle.update(cx, |this, cx| {
                            let enabled = !this.query_history.should_save_params(&pid);
                            this.set_save_param_values(&pid, enabled);
                            cx.notify();
                        });
                    }
                },
                move |sql, _window, cx| {
                    v_select.update(cx, |this, cx| {
                        if !this.active_is_query() {
                            this.open_new_editor_tab(cx);
                        }
                        if let Some(tab) = this.editor_tabs.get(this.active_editor_tab) {
                            tab.editor.update(cx, |ed, cx| {
                                ed.replace_all(&sql);
                                cx.notify();
                            });
                            this.notice = "Loaded query from history".into();
                        }
                        cx.notify();
                    });
                },
                move |_window, cx| {
                    if let Some(ref pid) = pid_for_clear {
                        let pid = pid.clone();
                        v_clear.update(cx, |this, cx| {
                            this.query_history.clear_profile(&pid);
                            let _ = this.runtime.try_send(RuntimeCommand::SaveQueryHistory(
                                this.query_history.clone(),
                            ));
                            cx.notify();
                        });
                    }
                },
                move |_window, cx| {
                    v_close.update(cx, |this, cx| {
                        this.history_open = false;
                        cx.notify();
                    });
                },
            );

            body_row = body_row.child(div().w(px(320.0)).h_full().child(history_drawer));
        }

        let mut root = div()
            .id("invoke-db-root")
            .relative()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg_app)
            .text_color(t.text_primary)
            .font_family(t.font_sans.clone())
            .text_size(px(t.text_md))
            .child(self.render_top_bar(cx))
            .child(body_row)
            .child(self.render_status_bar(cx));

        if let Some(ref form) = self.profile_form {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::hsla(0.0, 0.0, 0.0, 0.55))
                    .child(self.render_profile_form(form, cx)),
            );
        }

        if let Some(ref export_dialog) = self.export_dialog {
            let v_export = cx.entity().clone();
            let modal = render_export_modal(
                export_dialog,
                self.active_field == ActiveField::ExportPath,
                self.active_field == ActiveField::ExportSheetName,
                t,
                move |action, window, cx| {
                    v_export.update(cx, |this, cx| {
                        this.handle_export_action(action, window, cx);
                    });
                },
            );
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    // Clicks and scrolling must not reach the editor or grid behind.
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::hsla(0.0, 0.0, 0.0, 0.55))
                    .child(modal),
            );
        }

        if let Some(ref prompt) = self.password_prompt {
            root = root.child(self.render_password_prompt(prompt, cx));
        }
        root = root
            .children(self.render_delete_confirm(cx))
            .children(self.render_palette(cx))
            .children(self.render_menu(cx));

        for modal in self.render_data_tool_modals(cx) {
            root = root.child(modal);
        }

        if let Some((_, ref prompt)) = self.close_tab_prompt {
            let v_commit = cx.entity().clone();
            let v_rollback = cx.entity().clone();
            let v_cancel = cx.entity().clone();
            let modal = render_close_tab_prompt_modal(
                prompt,
                t,
                move |_window, cx| {
                    v_commit.update(cx, |this, cx| this.confirm_close_tab_commit(cx));
                },
                move |_window, cx| {
                    v_rollback.update(cx, |this, cx| this.confirm_close_tab_rollback(cx));
                },
                move |_window, cx| {
                    v_cancel.update(cx, |this, cx| this.cancel_close_tab_modal(cx));
                },
            );
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    // Clicks and scrolling must not reach the editor or grid behind.
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::hsla(0.0, 0.0, 0.0, 0.55))
                    .child(modal),
            );
        }

        // Phase 5 SSH modals (draw their own backdrop). Host-key verification
        // is the top-most layer: nothing else is clickable while it is open.
        if let Some(prompt) = self.ssh_secret_prompts.front() {
            let v_secret = cx.entity().clone();
            root = root.child(render_ssh_secret_prompt(
                prompt,
                self.active_field == ActiveField::SshSecret,
                t,
                move |action, window, cx| {
                    v_secret.update(cx, |this, cx| {
                        if action == SshSecretPromptAction::FocusInput {
                            this.active_field = ActiveField::SshSecret;
                            window.focus(&this.focus_handle);
                            cx.notify();
                        } else {
                            this.handle_ssh_secret_action(action, cx);
                        }
                    });
                },
            ));
        }
        root = root.children(self.render_toast(cx));
        if let Some(modal) = self.host_key_modals.front() {
            let v_host = cx.entity().clone();
            root = root.child(render_host_key_modal(
                modal,
                t,
                move |action, _window, cx| {
                    v_host.update(cx, |this, cx| this.resolve_host_key_modal(action, cx));
                },
            ));
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use super::is_plain_select;

    #[test]
    fn the_space_bar_types_a_space() {
        let space = gpui::Keystroke {
            key: "space".into(),
            ..Default::default()
        };
        assert_eq!(super::typed_text(&space).as_deref(), Some(" "));
        let enter = gpui::Keystroke {
            key: "enter".into(),
            ..Default::default()
        };
        assert_eq!(super::typed_text(&enter), None);
    }

    #[test]
    fn only_a_leading_select_may_be_repeated() {
        assert!(is_plain_select("select * from t"));
        assert!(is_plain_select("  -- note\n/* c */ SELECT id FROM t"));
        for sql in [
            "delete from t where id = 1 returning *",
            "update t set a = 1 returning *",
            "insert into t select * from u returning *",
            "with gone as (delete from t returning *) select * from gone",
            "",
        ] {
            assert!(!is_plain_select(sql), "{sql}");
        }
    }
}
