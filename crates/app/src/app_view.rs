//! Linear-inspired, mouse-first GPUI desktop shell for Invoke DB (Phase 0 & Phase 1).
//!
//! Hard cold-start discipline (`< 300 ms`):
//! - Zero blocking I/O in [`InvokeDbView::new`] or the first `render()` pass.
//! - On the first render, schedules a one-shot `window.on_next_frame(...)` callback
//!   that records `cold_start_ms`, steps profiles with `Q3` `ProfileInput::AppStart`,
//!   and dispatches `RuntimeCommand::LoadProfiles` asynchronously to the Tokio thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use db_core::connection::{ConnOwner, ProfileEffect, ProfileState, SessionId};
use db_core::driver::SslMode;
use db_core::schema::{DatabaseInfo, ObjectKind, SchemaCache, TablePrivileges};
use gpui::{
    App, AppContext, ClipboardItem, Context, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    SqlEditorAction, SqlEditorElement, SqlEditorState, ThemeTokens, TreeAction,
    VirtualTreeElement, VirtualTreeState, theme,
};

use crate::credentials::{CredentialStore, default_credential_store};
use crate::editor_tab::{
    ConnectionOption, EditorTab, EditorTabCore, EditorTabId, EditorToolbarAction, RunScope,
    SchemaCacheCatalog, SqlFileBindings, render_autocomplete_popup,
    render_connection_picker_banner, render_editor_toolbar, render_result_tabs_panel,
    render_unsafe_dml_dialog,
};
use crate::profiles::{
    ConnectionProfile, PasswordPolicy, ProfileRuntimeState, ProfileStore, generate_profile_id,
};
use crate::runtime::{AppRuntimeHandle, RuntimeCommand, RuntimeEvent};
use crate::schema_tree::{
    FolderKind, NodeTarget, build_schema_tree, database_node_id, folder_node_id, parse_node_id,
    schema_node_id,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    SchemaFilter,
    PromptPassword,
    SqlFilePath,
    FormName,
    FormHost,
    FormPort,
    FormDatabase,
    FormUsername,
    FormPassword,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainViewMode {
    SqlEditor,
    DdlViewer,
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
    name: String,
    host: String,
    port: String,
    database: String,
    username: String,
    password: String,
    ssl_mode: SslMode,
    password_policy: PasswordPolicy,
    validation_error: Option<String>,
}

impl ProfileFormState {
    fn new_empty() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            host: "localhost".into(),
            port: "5432".into(),
            database: "postgres".into(),
            username: "postgres".into(),
            password: String::new(),
            ssl_mode: SslMode::Prefer,
            password_policy: PasswordPolicy::Save,
            validation_error: None,
        }
    }

    fn from_profile(profile: &ConnectionProfile) -> Self {
        let (host, port) = profile
            .config
            .endpoint
            .as_ref()
            .map(|ep| (ep.host.clone(), ep.port.to_string()))
            .unwrap_or_else(|| ("localhost".into(), "5432".into()));
        Self {
            editing_id: Some(profile.id.clone()),
            name: profile.name.clone(),
            host,
            port,
            database: profile.config.database.clone(),
            username: profile.config.username.clone(),
            password: String::new(),
            ssl_mode: profile.config.ssl_mode,
            password_policy: profile.password_policy,
            validation_error: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PasswordPromptState {
    profile_id: String,
    profile_name: String,
    password: String,
}

#[derive(Debug, Clone)]
struct DdlViewerState {
    profile_id: String,
    schema: String,
    object_name: String,
    kind: ObjectKind,
    ddl: Option<String>,
    loading: bool,
    error: Option<String>,
    elapsed_ms: Option<f64>,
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

fn object_kind_badge(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Table => "TABLE",
        ObjectKind::View => "VIEW",
        ObjectKind::MaterializedView => "MATVIEW",
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Procedure => "PROCEDURE",
    }
}

/// Root GPUI view for Invoke DB.
pub struct InvokeDbView {
    app_start: Instant,
    cold_start_ms: Option<f64>,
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
    profile_form: Option<ProfileFormState>,
    password_prompt: Option<PasswordPromptState>,
    ddl_viewer: Option<DdlViewerState>,

    main_mode: MainViewMode,
    editor_tabs: Vec<EditorTab>,
    active_editor_tab: usize,
    next_editor_tab_id: u64,
    file_bindings: SqlFileBindings,
    file_dialog: Option<FilePathDialogState>,

    status_message: String,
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

        Self {
            app_start,
            cold_start_ms: None,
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
            profile_form: None,
            password_prompt: None,
            ddl_viewer: None,
            main_mode: MainViewMode::SqlEditor,
            editor_tabs: vec![initial_tab],
            active_editor_tab: 0,
            next_editor_tab_id: 2,
            file_bindings: SqlFileBindings::new(),
            file_dialog: None,
            status_message: "Ready — no auto-connect on startup".into(),
        }
    }

    /// Invoked once AFTER the first frame has painted so cold-start stays `< 300 ms`.
    fn on_first_frame_painted(&mut self, cx: &mut Context<Self>) {
        if self.app_started {
            return;
        }
        let elapsed = self.app_start.elapsed().as_secs_f64() * 1000.0;
        self.cold_start_ms = Some(elapsed);
        self.app_started = true;

        // Step any in-memory profiles with Q3 AppStart (guarantees Disconnected, active_count == 0).
        for profile in &mut self.profiles {
            let _ = profile.on_app_start();
        }

        let _ = self.runtime.try_send(RuntimeCommand::LoadProfiles);
        let _ = self.runtime.try_send(RuntimeCommand::LoadFileBindings);
        self.status_message = format!("Ready ({elapsed:.1} ms cold start)");
        cx.notify();
    }

    fn total_active_connections(&self) -> usize {
        self.profiles
            .iter()
            .map(ProfileRuntimeState::active_connection_count)
            .sum()
    }

    fn active_profile(&self) -> Option<&ProfileRuntimeState> {
        let id = self.active_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.profile.id == id)
    }

    fn profile_mut(&mut self, profile_id: &str) -> Option<&mut ProfileRuntimeState> {
        self.profiles.iter_mut().find(|p| p.profile.id == profile_id)
    }

    fn rebuild_schema_tree(&mut self, cx: &mut Context<Self>) {
        let nodes = self
            .active_profile()
            .map(|p| build_schema_tree(p, &self.schema_filter))
            .unwrap_or_default();
        self.tree_state.update(cx, |state, cx| {
            state.set_nodes(nodes);
            cx.notify();
        });
    }

    fn handle_runtime_event(&mut self, event: RuntimeEvent, cx: &mut Context<Self>) {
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
                self.status_message = if self.profiles.is_empty() {
                    "No saved profiles yet — click '+ New Connection'".into()
                } else {
                    format!(
                        "Loaded {} profile(s) (disconnected — Q3 no auto-connect)",
                        self.profiles.len()
                    )
                };
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::ProfilesLoadFailed { error } => {
                self.status_message = format!("Failed to load profiles: {error}");
            }
            RuntimeEvent::ProfilesSaved => {}
            RuntimeEvent::ProfilesSaveFailed { error } => {
                self.status_message = format!("Failed to save profiles: {error}");
            }
            RuntimeEvent::PasswordSaved { .. } | RuntimeEvent::PasswordDeleted { .. } => {}
            RuntimeEvent::PasswordError { profile_id, error } => {
                self.status_message = format!("Credential error ({profile_id}): {error}");
            }
            RuntimeEvent::ProfileConnected {
                profile_id,
                elapsed_ms,
            } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.connecting = false;
                    rt.last_error = None;
                    let name = rt.profile.name.clone();
                    self.status_message =
                        format!("Connected to {name} in {elapsed_ms:.1} ms — loading catalog...");
                }
                self.active_profile_id = Some(profile_id.clone());
                // Auto-bind initial empty SQL tab if it has no connection yet.
                if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab)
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
                    let _ = rt.request_disconnect();
                    let _ = rt.teardown_complete();
                    rt.reset_metadata_state();
                }
                self.status_message = format!("Connect failed: {error}");
                self.rebuild_schema_tree(cx);
            }
            RuntimeEvent::ProfileDisconnected { profile_id } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.teardown_complete();
                    rt.reset_metadata_state();
                    let name = rt.profile.name.clone();
                    self.status_message = format!("Disconnected from {name}");
                }
                if self
                    .ddl_viewer
                    .as_ref()
                    .is_some_and(|d| d.profile_id == profile_id)
                {
                    self.ddl_viewer = None;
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
                if self.active_profile_id.as_deref() == Some(profile_id.as_str()) {
                    self.rebuild_schema_tree(cx);
                }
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
                    for schema in schemas {
                        if schema.name == "public" {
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
                if self.active_profile_id.as_deref() == Some(profile_id.as_str()) {
                    self.rebuild_schema_tree(cx);
                }
            }
            RuntimeEvent::TablesLoaded {
                profile_id,
                schema,
                tables,
                elapsed_ms,
            } => {
                let count = tables.len();
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.loading_schemas.remove(&schema);
                    rt.loaded_schemas.insert(schema.clone());
                    rt.schema_cache.upsert_tables_batch(tables);
                    self.status_message =
                        format!("Schema '{schema}': loaded {count} object(s) in {elapsed_ms:.1} ms");
                }
                if self.active_profile_id.as_deref() == Some(profile_id.as_str()) {
                    self.rebuild_schema_tree(cx);
                }
                self.sync_editor_schema_caches(cx);
            }
            RuntimeEvent::MetadataError { profile_id, error } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    rt.loading_schemas.clear();
                    rt.last_error = Some(error.clone());
                }
                self.status_message = format!("Metadata error: {error}");
                if self.active_profile_id.as_deref() == Some(profile_id.as_str()) {
                    self.rebuild_schema_tree(cx);
                }
            }
            RuntimeEvent::DdlLoaded {
                profile_id,
                schema,
                object_name,
                kind,
                ddl,
                elapsed_ms,
            } => {
                if let Some(viewer) = &mut self.ddl_viewer
                    && viewer.profile_id == profile_id
                    && viewer.schema == schema
                    && viewer.object_name == object_name
                {
                    viewer.kind = kind;
                    viewer.ddl = Some(ddl);
                    viewer.loading = false;
                    viewer.error = None;
                    viewer.elapsed_ms = Some(elapsed_ms);
                }
                self.status_message =
                    format!("Loaded DDL for {schema}.{object_name} in {elapsed_ms:.1} ms");
            }
            RuntimeEvent::DdlError {
                profile_id,
                schema,
                object_name,
                error,
            } => {
                if let Some(viewer) = &mut self.ddl_viewer
                    && viewer.profile_id == profile_id
                    && viewer.schema == schema
                    && viewer.object_name == object_name
                {
                    viewer.loading = false;
                    viewer.error = Some(error.clone());
                }
                self.status_message = format!("DDL error ({schema}.{object_name}): {error}");
            }
            RuntimeEvent::FileBindingsLoaded(bindings) => {
                self.file_bindings = bindings;
            }
            RuntimeEvent::FileBindingsSaved => {}
            RuntimeEvent::FileBindingsError { error } => {
                self.status_message = format!("SQL file bindings error: {error}");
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
                    self.status_message = format!("Opened {title_before}");
                    self.sync_editor_schema_caches(cx);
                }
            }
            RuntimeEvent::SqlFileSaved { tab_id, path } => {
                let mut bindings_changed = false;
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    let display = path.display().to_string();
                    tab.editor.update(cx, |editor, cx| {
                        bindings_changed =
                            tab.core.mark_file_saved(editor, path, &mut self.file_bindings);
                        cx.notify();
                    });
                    self.status_message = format!("Saved {display}");
                }
                if bindings_changed {
                    let _ = self
                        .runtime
                        .try_send(RuntimeCommand::SaveFileBindings(self.file_bindings.clone()));
                }
            }
            RuntimeEvent::SqlFileError { tab_id: _, error } => {
                self.status_message = error;
            }
            RuntimeEvent::TabSessionOpened { tab_id, profile_id } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.open_tab_session(SessionId(tab_id));
                }
            }
            RuntimeEvent::TabSessionClosed { tab_id, profile_id } => {
                if let Some(rt) = self.profile_mut(&profile_id) {
                    let _ = rt.close_tab_session(SessionId(tab_id));
                }
            }
            RuntimeEvent::QuerySchema {
                tab_id,
                result_tab_id,
                columns,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_schema(result_tab_id, columns);
                }
            }
            RuntimeEvent::QueryPage {
                tab_id,
                result_tab_id,
                page,
                eof,
                elapsed_ms,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core
                        .on_query_page(result_tab_id, page, eof, Some(elapsed_ms));
                }
            }
            RuntimeEvent::QueryAffectedRows {
                tab_id,
                result_tab_id,
                affected_rows,
                elapsed_ms,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core
                        .on_query_affected_rows(result_tab_id, affected_rows, Some(elapsed_ms));
                }
            }
            RuntimeEvent::QueryError {
                tab_id,
                result_tab_id,
                error,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_error(result_tab_id, error.clone());
                }
                self.status_message = format!("Query error: {error}");
            }
            RuntimeEvent::QueryCancelled {
                tab_id,
                result_tab_id,
            } => {
                if let Some(tab) = self.editor_tabs.iter_mut().find(|t| t.core.id.0 == tab_id) {
                    tab.core.on_query_cancelled(result_tab_id);
                }
                self.status_message = "Query cancelled".into();
            }
        }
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
        self.profile_form = Some(ProfileFormState::new_empty());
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
            self.profile_form = Some(ProfileFormState::from_profile(&rt.profile));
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
        let host = form.host.trim().to_string();
        let database = form.database.trim().to_string();
        let username = form.username.trim().to_string();

        if name.is_empty() {
            if let Some(f) = &mut self.profile_form {
                f.validation_error = Some("Profile name is required".into());
            }
            cx.notify();
            return;
        }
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

        let id = form.editing_id.unwrap_or_else(generate_profile_id);
        let profile = ConnectionProfile::new_postgres(
            id.clone(),
            name.clone(),
            host,
            port,
            database,
            username,
            form.ssl_mode,
            form.password_policy,
        );

        if let Some(existing) = self.profile_mut(&id) {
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
        self.status_message = format!("Saved profile '{name}'");
        self.rebuild_schema_tree(cx);
        cx.notify();
    }

    fn delete_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        if let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id)
            && !rt.core.active_session_ids.is_empty()
        {
            self.status_message = format!(
                "Cannot delete '{}': {} active tab session(s) open",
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
        if self.active_profile_id.as_deref() == Some(profile_id) {
            self.active_profile_id = self.profiles.first().map(|p| p.profile.id.clone());
            self.ddl_viewer = None;
        }
        let _ = self.runtime.try_send(RuntimeCommand::DeletePassword {
            profile_id: profile_id.to_string(),
        });
        self.persist_profiles();
        self.status_message = "Profile deleted".into();
        self.rebuild_schema_tree(cx);
        cx.notify();
    }

    fn request_connect_profile(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        if rt.is_connected() || rt.connecting {
            return;
        }

        if rt.profile.password_policy == PasswordPolicy::AlwaysAsk {
            self.profile_form = None;
            self.password_prompt = Some(PasswordPromptState {
                profile_id: rt.profile.id.clone(),
                profile_name: rt.profile.name.clone(),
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

        let _ = rt.connect();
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
            self.status_message = format!("Connecting to {name}...");
        }
        cx.notify();
    }

    fn request_disconnect_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        let Some(rt) = self.profile_mut(profile_id) else {
            return;
        };
        let name = rt.profile.name.clone();
        let effects = rt.request_disconnect();
        for effect in effects {
            match effect {
                ProfileEffect::RejectDisconnect(active_sessions) => {
                    self.status_message = format!(
                        "Cannot disconnect '{name}': {active_sessions} active tab session(s) open"
                    );
                }
                ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn) => {
                    let _ = self.runtime.try_send(RuntimeCommand::DisconnectProfile {
                        profile_id: profile_id.to_string(),
                    });
                    self.status_message = format!("Disconnecting from {name}...");
                }
                _ => {}
            }
        }
        cx.notify();
    }

    fn handle_tree_action(&mut self, action: TreeAction, cx: &mut Context<Self>) {
        let Some(profile_id) = self.active_profile_id.clone() else {
            return;
        };

        match action {
            TreeAction::Select(node_id) => {
                self.tree_state.update(cx, |s, cx| {
                    s.set_selected(Some(node_id.clone()));
                    cx.notify();
                });
                if let Some(NodeTarget::Object { schema, name, kind }) = parse_node_id(&node_id) {
                    self.open_ddl(&profile_id, schema, name, kind, cx);
                }
            }
            TreeAction::ToggleExpand(node_id) => {
                self.toggle_tree_node(&profile_id, node_id, cx);
            }
            TreeAction::Activate(node_id) => {
                self.tree_state.update(cx, |s, cx| {
                    s.set_selected(Some(node_id.clone()));
                    cx.notify();
                });
                match parse_node_id(&node_id) {
                    Some(NodeTarget::Object { schema, name, kind }) => {
                        self.open_ddl(&profile_id, schema, name, kind, cx);
                    }
                    Some(
                        NodeTarget::Database { .. }
                        | NodeTarget::Schema { .. }
                        | NodeTarget::Folder { .. },
                    ) => {
                        self.toggle_tree_node(&profile_id, node_id, cx);
                    }
                    _ => {}
                }
            }
        }
    }

    fn toggle_tree_node(&mut self, profile_id: &str, node_id: SharedString, cx: &mut Context<Self>) {
        let mut load_schema_cmd: Option<String> = None;

        if let Some(rt) = self.profile_mut(profile_id) {
            let now_expanded = if rt.expanded_nodes.contains(&node_id) {
                rt.expanded_nodes.remove(&node_id);
                false
            } else {
                rt.expanded_nodes.insert(node_id.clone());
                true
            };

            if now_expanded
                && let Some(NodeTarget::Schema { schema, .. }) = parse_node_id(&node_id)
                && !rt.loaded_schemas.contains(&schema)
                && !rt.loading_schemas.contains(&schema)
            {
                rt.loading_schemas.insert(schema.clone());
                load_schema_cmd = Some(schema);
            }
        }

        if let Some(schema) = load_schema_cmd {
            let _ = self.runtime.try_send(RuntimeCommand::LoadSchemaTables {
                profile_id: profile_id.to_string(),
                schema: schema.clone(),
            });
            self.status_message = format!("Loading tables for schema '{schema}'...");
        }

        self.rebuild_schema_tree(cx);
        cx.notify();
    }

    fn open_ddl(
        &mut self,
        profile_id: &str,
        schema: String,
        object_name: String,
        kind: ObjectKind,
        cx: &mut Context<Self>,
    ) {
        self.main_mode = MainViewMode::DdlViewer;
        self.ddl_viewer = Some(DdlViewerState {
            profile_id: profile_id.to_string(),
            schema: schema.clone(),
            object_name: object_name.clone(),
            kind,
            ddl: None,
            loading: true,
            error: None,
            elapsed_ms: None,
        });
        let _ = self.runtime.try_send(RuntimeCommand::LoadDdl {
            profile_id: profile_id.to_string(),
            schema: schema.clone(),
            object_name: object_name.clone(),
            kind,
        });
        self.status_message = format!("Loading DDL for {schema}.{object_name}...");
        cx.notify();
    }

    fn sync_editor_schema_caches(&mut self, cx: &mut Context<Self>) {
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

    fn open_new_editor_tab(&mut self, cx: &mut Context<Self>) {
        let id = EditorTabId(self.next_editor_tab_id);
        self.next_editor_tab_id += 1;
        let title = format!("Query {}", id.0);
        let bound = self.active_profile_id.clone();
        let editor = cx.new(|cx| SqlEditorState::new(cx.focus_handle(), ""));
        self.editor_tabs
            .push(EditorTab::new(EditorTabCore::new(id, title, bound), editor));
        self.active_editor_tab = self.editor_tabs.len() - 1;
        self.main_mode = MainViewMode::SqlEditor;
        self.sync_editor_schema_caches(cx);
        cx.notify();
    }

    fn close_editor_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.editor_tabs.len() <= 1 || index >= self.editor_tabs.len() {
            return;
        }
        let removed = self.editor_tabs.remove(index);
        let _ = self.runtime.try_send(RuntimeCommand::CloseTabSession {
            tab_id: removed.core.id.0,
        });
        if self.active_editor_tab >= self.editor_tabs.len() {
            self.active_editor_tab = self.editor_tabs.len().saturating_sub(1);
        }
        cx.notify();
    }

    fn catalog_for_profile(&self, profile_id: Option<&str>) -> SchemaCacheCatalog {
        profile_id
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
            .map(|rt| SchemaCacheCatalog::from_schema_cache(&rt.schema_cache))
            .unwrap_or_default()
    }

    fn refresh_active_autocomplete(&mut self, explicit: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let catalog = self.catalog_for_profile(tab.core.profile_id.as_deref());
        let editor_entity = tab.editor.clone();
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            let editor_ref = editor_entity.read(cx);
            tab.core.autocomplete.refresh(editor_ref, &catalog, explicit);
        }
        cx.notify();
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
            self.status_message = msg;
        }
        cx.notify();
    }

    fn run_active_editor(&mut self, scope: RunScope, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return;
        };
        let editor_entity = tab.editor.clone();
        let dispatch = {
            let editor_ref = editor_entity.read(cx);
            self.editor_tabs[self.active_editor_tab]
                .core
                .start_execution(editor_ref, scope)
        };
        if let Some(statements) = dispatch {
            self.dispatch_editor_statements(statements, cx);
        } else if let Some(msg) = self.editor_tabs[self.active_editor_tab]
            .core
            .status_message
            .clone()
        {
            self.status_message = msg;
        }
        cx.notify();
    }

    fn confirm_unsafe_dml(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        if let Some(statements) = tab.core.confirm_unsafe_execution() {
            self.dispatch_editor_statements(statements, cx);
        }
        cx.notify();
    }

    fn cancel_unsafe_dml(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
            tab.core.cancel_unsafe_execution();
            if let Some(msg) = tab.core.status_message.clone() {
                self.status_message = msg;
            }
        }
        cx.notify();
    }

    fn dispatch_editor_statements(
        &mut self,
        statements: Vec<(u64, String)>,
        _cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) else {
            return;
        };
        let tab_id = tab.core.id.0;
        let Some(profile_id) = tab.core.profile_id.clone() else {
            tab.core.needs_connection_picker = true;
            for (rtid, _) in &statements {
                tab.core
                    .on_query_error(*rtid, "Select a connection profile before running SQL".into());
            }
            self.status_message = "Select a connection for this SQL tab first".into();
            return;
        };
        let Some(profile) = self
            .profiles
            .iter()
            .find(|p| p.profile.id == profile_id)
            .map(|rt| rt.profile.clone())
        else {
            for (rtid, _) in &statements {
                tab.core
                    .on_query_error(*rtid, format!("Connection profile '{profile_id}' not found"));
            }
            self.status_message = "Bound connection profile no longer exists".into();
            return;
        };

        let stmt_count = statements.len();
        let _ = self.runtime.try_send(RuntimeCommand::ExecuteStatements {
            tab_id,
            profile_id,
            config: profile.config,
            prompt_password: None,
            policy: profile.password_policy,
            statements,
        });
        self.status_message = format!("Executing {stmt_count} statement(s)...");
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
            self.status_message = "Saving .sql file...".into();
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
            self.status_message = "Enter a .sql file path".into();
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
                self.status_message = format!("Opening {raw}...");
            }
            FilePathDialogMode::Save => {
                let content = tab.editor.read(cx).text();
                let _ = self.runtime.try_send(RuntimeCommand::SaveSqlFile {
                    tab_id,
                    path,
                    content,
                });
                self.status_message = format!("Saving {raw}...");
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
                self.run_active_editor(RunScope::AtCursor, cx);
            }
            SqlEditorAction::FormatDocument => {
                self.format_active_editor(cx);
            }
            SqlEditorAction::SaveFile => {
                self.save_active_sql_or_prompt(window, cx);
            }
        }
    }

    fn handle_toolbar_action(
        &mut self,
        action: EditorToolbarAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            EditorToolbarAction::RunAtCursor => self.run_active_editor(RunScope::AtCursor, cx),
            EditorToolbarAction::RunSelection => self.run_active_editor(RunScope::Selection, cx),
            EditorToolbarAction::RunAll => self.run_active_editor(RunScope::All, cx),
            EditorToolbarAction::FormatSql => self.format_active_editor(cx),
            EditorToolbarAction::OpenFile => {
                self.open_file_dialog(FilePathDialogMode::Open, window, cx)
            }
            EditorToolbarAction::SaveFile => self.save_active_sql_or_prompt(window, cx),
            EditorToolbarAction::PickConnection => {
                if let Some(tab) = self.editor_tabs.get_mut(self.active_editor_tab) {
                    tab.core.needs_connection_picker = !tab.core.needs_connection_picker;
                }
                cx.notify();
            }
        }
    }

    fn refresh_current_ddl(&mut self, cx: &mut Context<Self>) {
        let Some(viewer) = self.ddl_viewer.clone() else {
            return;
        };
        self.open_ddl(
            &viewer.profile_id,
            viewer.schema,
            viewer.object_name,
            viewer.kind,
            cx,
        );
    }

    fn copy_current_ddl(&mut self, cx: &mut Context<Self>) {
        if let Some(ddl) = self.ddl_viewer.as_ref().and_then(|v| v.ddl.as_ref()) {
            cx.write_to_clipboard(ClipboardItem::new_string(ddl.clone()));
            self.status_message = "DDL copied to clipboard".into();
            cx.notify();
        }
    }

    fn active_field_mut(&mut self) -> Option<&mut String> {
        match self.active_field {
            ActiveField::None => None,
            ActiveField::SchemaFilter => Some(&mut self.schema_filter),
            ActiveField::PromptPassword => self.password_prompt.as_mut().map(|p| &mut p.password),
            ActiveField::SqlFilePath => self.file_dialog.as_mut().map(|d| &mut d.path),
            ActiveField::FormName => self.profile_form.as_mut().map(|f| &mut f.name),
            ActiveField::FormHost => self.profile_form.as_mut().map(|f| &mut f.host),
            ActiveField::FormPort => self.profile_form.as_mut().map(|f| &mut f.port),
            ActiveField::FormDatabase => self.profile_form.as_mut().map(|f| &mut f.database),
            ActiveField::FormUsername => self.profile_form.as_mut().map(|f| &mut f.username),
            ActiveField::FormPassword => self.profile_form.as_mut().map(|f| &mut f.password),
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.active_field == ActiveField::None {
            return;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;

        match key {
            "escape" => {
                if self.file_dialog.is_some() {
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
                if self.active_field == ActiveField::SqlFilePath {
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
                ) {
                    self.submit_profile_form(cx);
                }
                return;
            }
            "tab" => {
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
            "backspace" => {
                if let Some(buf) = self.active_field_mut() {
                    buf.pop();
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
                    if let Some(buf) = self.active_field_mut() {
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

        if let Some(ref key_char) = event.keystroke.key_char {
            let is_port = self.active_field == ActiveField::FormPort;
            let mut changed = false;
            if let Some(buf) = self.active_field_mut() {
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

        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .text_size(px(t.text_xs))
                    .text_color(t.text_secondary)
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .w_full()
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(t.radius_sm))
                    .bg(t.bg_input)
                    .border_1()
                    .border_color(border_color)
                    .text_size(px(t.text_sm))
                    .text_color(text_color)
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, window, cx| {
                            this.active_field = field;
                            window.focus(&this.focus_handle);
                            cx.notify();
                        }),
                    )
                    .child(if focused {
                        format!("{display}|")
                    } else {
                        display
                    }),
            )
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tokens;
        let total_conns = self.total_active_connections();
        let active_summary = match self.active_profile() {
            Some(rt) => {
                let state_txt = match rt.core.profile_state {
                    ProfileState::Connected if rt.connecting => "Connecting",
                    ProfileState::Connected => "Connected",
                    ProfileState::Closing => "Closing",
                    ProfileState::Dropped => "Dropped",
                    _ => "Disconnected",
                };
                format!("{} · {state_txt}", rt.profile.name)
            }
            None => "No profile selected".into(),
        };

        let cold_pill = match self.cold_start_ms {
            Some(ms) => format!("Cold: {ms:.1} ms"),
            None => "Cold: --".into(),
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .h(px(t.header_height))
            .px(px(t.spacing_md))
            .bg(t.bg_surface)
            .border_b_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .text_size(px(t.text_md))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .child("Invoke DB"),
            )
            .child(
                div()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(t.radius_sm))
                    .bg(t.bg_surface_elevated)
                    .border_1()
                    .border_color(t.border_subtle)
                    .text_size(px(t.text_xs))
                    .text_color(t.text_secondary)
                    .child(active_summary),
            )
            .child(
                div()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(t.radius_sm))
                    .bg(if total_conns > 0 {
                        t.accent_muted
                    } else {
                        t.bg_surface_elevated
                    })
                    .text_size(px(t.text_xs))
                    .text_color(if total_conns > 0 {
                        t.text_primary
                    } else {
                        t.text_muted
                    })
                    .child(format!("Active conns: {total_conns}")),
            )
            .child(
                div().ml_auto().flex().flex_row().items_center().gap(px(8.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(t.radius_sm))
                            .bg(t.bg_input)
                            .border_1()
                            .border_color(t.border_subtle)
                            .text_size(px(t.text_xs))
                            .text_color(t.text_muted)
                            .child(cold_pill),
                    )
                    .child(self.render_button(
                        "btn-new-sql-tab",
                        "+ New SQL",
                        t.bg_surface_elevated,
                        t.bg_hover,
                        t.text_primary,
                        |this, _window, cx| this.open_new_editor_tab(cx),
                        cx,
                    ))
                    .child(self.render_button(
                        "btn-new-connection",
                        "+ New Connection",
                        t.accent,
                        t.accent_hover,
                        t.text_primary,
                        |this, window, cx| this.open_new_profile_form(window, cx),
                        cx,
                    )),
            )
    }

    fn render_profile_form(&self, form: &ProfileFormState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tokens;
        let title = if form.editing_id.is_some() {
            "Edit Postgres Profile"
        } else {
            "New Postgres Profile"
        };

        let mut container = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(t.spacing_sm))
            .mx(px(t.spacing_sm))
            .my(px(t.spacing_xs))
            .rounded(px(t.radius_md))
            .bg(t.bg_surface)
            .border_1()
            .border_color(t.border_default)
            .child(
                div()
                    .text_size(px(t.text_sm))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .child(title),
            )
            .child(self.render_input_field(
                "field-name",
                "Name",
                &form.name,
                "Local Postgres",
                false,
                ActiveField::FormName,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.render_input_field(
                        "field-host",
                        "Host",
                        &form.host,
                        "localhost",
                        false,
                        ActiveField::FormHost,
                        cx,
                    )))
                    .child(div().w(px(74.0)).child(self.render_input_field(
                        "field-port",
                        "Port",
                        &form.port,
                        "5432",
                        false,
                        ActiveField::FormPort,
                        cx,
                    ))),
            )
            .child(self.render_input_field(
                "field-db",
                "Database",
                &form.database,
                "postgres",
                false,
                ActiveField::FormDatabase,
                cx,
            ))
            .child(self.render_input_field(
                "field-user",
                "Username",
                &form.username,
                "postgres",
                false,
                ActiveField::FormUsername,
                cx,
            ));

        if form.password_policy == PasswordPolicy::Save {
            container = container.child(self.render_input_field(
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

        container = container
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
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
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(t.text_xs))
                            .text_color(t.text_secondary)
                            .child("Password Policy"),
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
            );

        if let Some(ref err) = form.validation_error {
            container = container.child(
                div()
                    .text_size(px(t.text_xs))
                    .text_color(t.danger)
                    .child(err.clone()),
            );
        }

        container.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(6.0))
                .pt(px(4.0))
                .child(self.render_button(
                    "btn-form-cancel",
                    "Cancel",
                    t.bg_surface_elevated,
                    t.bg_hover,
                    t.text_secondary,
                    |this, _window, cx| {
                        this.profile_form = None;
                        this.active_field = ActiveField::None;
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.render_button(
                    "btn-form-save",
                    "Save",
                    t.accent,
                    t.accent_hover,
                    t.text_primary,
                    |this, _window, cx| this.submit_profile_form(cx),
                    cx,
                )),
        )
    }

    fn render_password_prompt(
        &self,
        prompt: &PasswordPromptState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(t.spacing_sm))
            .mx(px(t.spacing_sm))
            .my(px(t.spacing_xs))
            .rounded(px(t.radius_md))
            .bg(t.bg_surface)
            .border_1()
            .border_color(t.warning)
            .child(
                div()
                    .text_size(px(t.text_xs))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .child(format!("Password for {}", prompt.profile_name)),
            )
            .child(self.render_input_field(
                "field-prompt-pw",
                "Always Ask (not saved to disk)",
                &prompt.password,
                "Enter password...",
                true,
                ActiveField::PromptPassword,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.0))
                    .child(self.render_button(
                        "btn-prompt-cancel",
                        "Cancel",
                        t.bg_surface_elevated,
                        t.bg_hover,
                        t.text_secondary,
                        |this, _window, cx| {
                            this.password_prompt = None;
                            this.active_field = ActiveField::None;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.render_button(
                        "btn-prompt-connect",
                        "Connect",
                        t.accent,
                        t.accent_hover,
                        t.text_primary,
                        |this, _window, cx| this.submit_password_prompt(cx),
                        cx,
                    )),
            )
    }

    fn render_connection_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tokens;
        let mut list = div().flex().flex_col().gap(px(4.0)).px(px(t.spacing_sm));

        if self.profiles.is_empty() {
            return list.child(
                div()
                    .p(px(t.spacing_sm))
                    .rounded(px(t.radius_sm))
                    .bg(t.bg_surface)
                    .text_size(px(t.text_xs))
                    .text_color(t.text_muted)
                    .child("No connections saved. Click '+ New Connection' to add PostgreSQL."),
            );
        }

        for rt in &self.profiles {
            let pid = rt.profile.id.clone();
            let is_active = self.active_profile_id.as_deref() == Some(pid.as_str());
            let connected = rt.is_connected();
            let active_conns = rt.active_connection_count();
            let dot_color = if rt.connecting || rt.core.profile_state == ProfileState::Closing {
                t.warning
            } else if connected {
                t.success
            } else if rt.last_error.is_some() || rt.core.profile_state == ProfileState::Dropped {
                t.danger
            } else {
                t.text_disabled
            };

            let row_bg = if is_active {
                t.bg_selected
            } else {
                t.bg_surface
            };
            let pid_select = pid.clone();
            let pid_toggle = pid.clone();
            let pid_edit = pid.clone();
            let pid_delete = pid.clone();

            let mut card = div()
                .id(SharedString::from(format!("profile-row-{pid}")))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(t.radius_md))
                .bg(row_bg)
                .border_1()
                .border_color(if is_active {
                    t.border_focus
                } else {
                    t.border_subtle
                })
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _window, cx| {
                        this.active_profile_id = Some(pid_select.clone());
                        this.rebuild_schema_tree(cx);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().w(px(8.0)).h(px(8.0)).rounded(px(4.0)).bg(dot_color))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(t.text_sm))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_primary)
                                .child(rt.profile.name.clone()),
                        )
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(t.radius_sm))
                                .bg(t.bg_input)
                                .text_size(px(t.text_xs))
                                .text_color(if active_conns > 0 {
                                    t.success
                                } else {
                                    t.text_muted
                                })
                                .child(format!("{active_conns} conn")),
                        ),
                )
                .child(
                    div()
                        .text_size(px(t.text_xs))
                        .text_color(t.text_muted)
                        .child(rt.profile.endpoint_display()),
                );

            if let Some(ref err) = rt.last_error {
                card = card.child(
                    div()
                        .text_size(px(t.text_xs))
                        .text_color(t.danger)
                        .child(err.clone()),
                );
            }

            let connect_label = if rt.connecting {
                "Connecting..."
            } else if connected {
                "Disconnect"
            } else {
                "Connect"
            };

            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .pt(px(2.0))
                    .child(self.render_button(
                        format!("btn-conn-{pid}"),
                        connect_label,
                        if connected {
                            t.bg_surface_elevated
                        } else {
                            t.accent
                        },
                        if connected {
                            t.bg_hover
                        } else {
                            t.accent_hover
                        },
                        t.text_primary,
                        move |this, window, cx| {
                            if connected {
                                this.request_disconnect_profile(&pid_toggle, cx);
                            } else {
                                this.request_connect_profile(&pid_toggle, window, cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.render_button(
                        format!("btn-edit-{pid}"),
                        "Edit",
                        t.bg_surface_elevated,
                        t.bg_hover,
                        t.text_secondary,
                        move |this, window, cx| this.open_edit_profile_form(&pid_edit, window, cx),
                        cx,
                    ))
                    .child(self.render_button(
                        format!("btn-del-{pid}"),
                        "Delete",
                        t.bg_surface_elevated,
                        t.danger,
                        t.text_secondary,
                        move |this, _window, cx| this.delete_profile(&pid_delete, cx),
                        cx,
                    )),
            );

            list = list.child(card);
        }

        list
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tokens;
        let view_entity: Entity<Self> = cx.entity().clone();
        let filter_focused = self.active_field == ActiveField::SchemaFilter;
        let filter_display = if self.schema_filter.is_empty() {
            "Filter tables, views, functions...".to_string()
        } else {
            self.schema_filter.clone()
        };

        let table_count = self
            .active_profile()
            .map(|p| p.schema_cache.table_count())
            .unwrap_or(0);

        let mut sidebar = div()
            .flex()
            .flex_col()
            .w(px(t.sidebar_width))
            .h_full()
            .bg(t.bg_sidebar)
            .border_r_1()
            .border_color(t.border_subtle);

        // Connection Manager header
        sidebar = sidebar.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(t.spacing_md))
                .py(px(t.spacing_sm))
                .child(
                    div()
                        .text_size(px(t.text_xs))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text_muted)
                        .child("CONNECTIONS"),
                )
                .child(
                    div()
                        .text_size(px(t.text_xs))
                        .text_color(t.text_muted)
                        .child(format!("{}", self.profiles.len())),
                ),
        );

        if let Some(ref form) = self.profile_form {
            sidebar = sidebar.child(self.render_profile_form(form, cx));
        }

        if let Some(ref prompt) = self.password_prompt {
            sidebar = sidebar.child(self.render_password_prompt(prompt, cx));
        }

        sidebar = sidebar.child(
            div()
                .id("connection-list-scroll")
                .max_h(px(260.0))
                .overflow_y_scroll()
                .pb(px(t.spacing_sm))
                .child(self.render_connection_list(cx)),
        );

        // Divider + Schema Browser header
        sidebar = sidebar
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(t.spacing_md))
                    .py(px(t.spacing_sm))
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .child(
                        div()
                            .text_size(px(t.text_xs))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_muted)
                            .child("SCHEMA BROWSER"),
                    )
                    .child(
                        div()
                            .text_size(px(t.text_xs))
                            .text_color(t.text_muted)
                            .child(format!("{table_count} cached")),
                    ),
            )
            // Filter box
            .child(
                div()
                    .px(px(t.spacing_sm))
                    .pb(px(t.spacing_sm))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(t.radius_sm))
                            .bg(t.bg_input)
                            .border_1()
                            .border_color(if filter_focused {
                                t.border_focus
                            } else {
                                t.border_default
                            })
                            .child(
                                div()
                                    .id("schema-filter-input")
                                    .flex_1()
                                    .text_size(px(t.text_xs))
                                    .text_color(if self.schema_filter.is_empty() {
                                        t.text_muted
                                    } else {
                                        t.text_primary
                                    })
                                    .cursor_text()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, window, cx| {
                                            this.active_field = ActiveField::SchemaFilter;
                                            window.focus(&this.focus_handle);
                                            cx.notify();
                                        }),
                                    )
                                    .child(if filter_focused {
                                        format!("{filter_display}|")
                                    } else {
                                        filter_display
                                    }),
                            )
                            .when(!self.schema_filter.is_empty(), |row| {
                                row.child(self.render_button(
                                    "btn-clear-filter",
                                    "×",
                                    t.bg_surface_elevated,
                                    t.bg_hover,
                                    t.text_secondary,
                                    |this, _window, cx| {
                                        this.schema_filter.clear();
                                        this.rebuild_schema_tree(cx);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                            }),
                    ),
            )
            // VirtualTreeElement for 10,000+ tables
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .size_full()
                    .child(VirtualTreeElement::new(
                        "schema-virtual-tree",
                        self.tree_state.clone(),
                        move |action, _window, cx: &mut App| {
                            view_entity.update(cx, |this, cx| {
                                this.handle_tree_action(action, cx);
                            });
                        },
                    )),
            );

        sidebar
    }

    fn render_privilege_badge(&self, label: &'static str, allowed: bool) -> impl IntoElement {
        let t = &self.tokens;
        div()
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(t.radius_sm))
            .bg(if allowed {
                t.bg_surface_elevated
            } else {
                t.bg_input
            })
            .border_1()
            .border_color(if allowed { t.success } else { t.border_subtle })
            .text_size(px(t.text_xs))
            .text_color(if allowed {
                t.success
            } else {
                t.text_disabled
            })
            .child(label)
    }

    fn render_file_path_bar(&self, dialog: &FilePathDialogState, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(
                div().flex_1().child(self.render_input_field(
                    "input-sql-file-path",
                    "",
                    &dialog.path,
                    "path/to/query.sql",
                    false,
                    ActiveField::SqlFilePath,
                    cx,
                )),
            )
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

    fn render_sql_editor_workspace(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tokens;
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return div().flex_1().bg(t.bg_app).into_any_element();
        };

        // Editor tab strip
        let mut tab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .h(px(30.0))
            .px(px(t.spacing_sm))
            .bg(t.bg_sidebar)
            .border_b_1()
            .border_color(t.border_subtle);

        for (idx, item) in self.editor_tabs.iter().enumerate() {
            let is_active = idx == self.active_editor_tab;
            let dirty = item.editor.read(cx).is_dirty();
            let title = if dirty {
                format!("{} •", item.core.title)
            } else {
                item.core.title.clone()
            };
            let bg = if is_active { t.bg_app } else { t.bg_sidebar };
            let text_col = if is_active {
                t.text_primary
            } else {
                t.text_muted
            };
            let can_close = self.editor_tabs.len() > 1;
            let mut pill = div()
                .id(("sql-tab", item.core.id.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(26.0))
                .px(px(10.0))
                .rounded_t(px(t.radius_sm))
                .bg(bg)
                .text_size(px(t.text_xs))
                .text_color(text_col)
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _window, cx| {
                        this.active_editor_tab = idx;
                        this.main_mode = MainViewMode::SqlEditor;
                        cx.notify();
                    }),
                )
                .child(title);
            if can_close {
                pill = pill.child(
                    div()
                        .id(("sql-tab-close", item.core.id.0))
                        .px(px(3.0))
                        .text_color(t.text_muted)
                        .hover(|s| s.text_color(t.text_primary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _window, cx| {
                                this.close_editor_tab(idx, cx);
                            }),
                        )
                        .child("×"),
                );
            }
            tab_bar = tab_bar.child(pill);
        }

        if self.ddl_viewer.is_some() {
            tab_bar = tab_bar.child(div().ml_auto().child(self.render_button(
                "btn-switch-ddl",
                "View DDL",
                t.bg_surface_elevated,
                t.bg_hover,
                t.text_secondary,
                |this, _window, cx| {
                    this.main_mode = MainViewMode::DdlViewer;
                    cx.notify();
                },
                cx,
            )));
        }

        let editor_read = tab.editor.read(cx);
        let has_selection = !editor_read.selection_range().is_empty();
        let is_dirty = editor_read.is_dirty();
        let cursor_pos = editor_read.cursor_screen_position();

        let bound_label = tab.core.profile_id.as_deref().and_then(|pid| {
            self.profiles
                .iter()
                .find(|p| p.profile.id == pid)
                .map(|p| p.profile.name.as_str())
        });

        let view_for_toolbar = cx.entity().clone();
        let toolbar = render_editor_toolbar(
            &tab.core,
            bound_label,
            has_selection,
            is_dirty,
            t,
            move |action, window, cx| {
                view_for_toolbar.update(cx, |this, cx| {
                    this.handle_toolbar_action(action, window, cx);
                });
            },
        );

        let conn_options: Vec<ConnectionOption> = self
            .profiles
            .iter()
            .map(|rt| ConnectionOption {
                id: rt.profile.id.clone(),
                label: rt.profile.name.clone(),
                connected: rt.is_connected(),
            })
            .collect();
        let view_for_picker = cx.entity().clone();
        let conn_banner = render_connection_picker_banner(
            &tab.core,
            &conn_options,
            t,
            move |pid, _window, cx| {
                view_for_picker.update(cx, |this, cx| {
                    this.bind_active_tab_profile(pid, cx);
                });
            },
        );

        let view_for_editor = cx.entity().clone();
        let editor_el = SqlEditorElement::new(
            ("sql-editor", tab.core.id.0),
            tab.editor.clone(),
            move |action, window, cx| {
                view_for_editor.update(cx, |this, cx| {
                    this.handle_editor_action(action, window, cx);
                });
            },
        );

        let mut editor_pane = div()
            .relative()
            .flex()
            .flex_1()
            .min_h(px(180.0))
            .w_full()
            .bg(t.bg_app)
            .child(editor_el);

        if tab.core.autocomplete.is_open() {
            let view_for_ac = cx.entity().clone();
            let popup = render_autocomplete_popup(
                &tab.core.autocomplete,
                t,
                move |idx, _window, cx| {
                    view_for_ac.update(cx, |this, cx| {
                        this.accept_active_autocomplete(idx, cx);
                    });
                },
            );
            let popup_top = cursor_pos.map_or(px(36.0), |p| px((f32::from(p.y) + 22.0).max(24.0)));
            let popup_left = cursor_pos.map_or(px(64.0), |p| px(f32::from(p.x).max(48.0)));
            editor_pane = editor_pane.child(
                div()
                    .absolute()
                    .top(popup_top)
                    .left(popup_left)
                    .child(popup),
            );
        }

        let view_for_results = cx.entity().clone();
        let results_panel = render_result_tabs_panel(&tab.core, t, move |idx, _window, cx| {
            view_for_results.update(cx, |this, cx| {
                if let Some(tab) = this.editor_tabs.get_mut(this.active_editor_tab) {
                    tab.core.select_result_tab(idx);
                }
                cx.notify();
            });
        });

        let mut workspace = div()
            .relative()
            .flex()
            .flex_1()
            .flex_col()
            .min_w(px(0.0))
            .h_full()
            .bg(t.bg_app)
            .child(tab_bar)
            .child(toolbar)
            .when_some(self.file_dialog.as_ref(), |col, dialog| {
                col.child(self.render_file_path_bar(dialog, cx))
            })
            .child(conn_banner)
            .child(editor_pane)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(240.0))
                    .w_full()
                    .child(results_panel),
            );

        if let Some(ref unsafe_dialog) = tab.core.pending_unsafe_confirm {
            let view_confirm = cx.entity().clone();
            let view_cancel = cx.entity().clone();
            let modal = render_unsafe_dml_dialog(
                unsafe_dialog,
                t,
                move |_window, cx| {
                    view_confirm.update(cx, |this, cx| this.confirm_unsafe_dml(cx));
                },
                move |_window, cx| {
                    view_cancel.update(cx, |this, cx| this.cancel_unsafe_dml(cx));
                },
            );
            workspace = workspace.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::hsla(0.0, 0.0, 0.0, 0.55))
                    .child(modal),
            );
        }

        workspace.into_any_element()
    }

    fn render_main_content(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.main_mode == MainViewMode::SqlEditor || self.ddl_viewer.is_none() {
            return self.render_sql_editor_workspace(cx).into_any_element();
        }
        let t = &self.tokens;
        let Some(ref viewer) = self.ddl_viewer else {
            return self.render_sql_editor_workspace(cx).into_any_element();
        };

        let privileges: Option<TablePrivileges> = self
            .profiles
            .iter()
            .find(|p| p.profile.id == viewer.profile_id)
            .and_then(|p| p.schema_cache.table_privileges(&viewer.schema, &viewer.object_name));

        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .px(px(t.spacing_lg))
            .py(px(t.spacing_md))
            .bg(t.bg_surface)
            .border_b_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(t.radius_sm))
                    .bg(t.accent_muted)
                    .text_size(px(t.text_xs))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .child(object_kind_badge(viewer.kind)),
            )
            .child(
                div()
                    .text_size(px(t.text_md))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_primary)
                    .child(format!("{}.{}", viewer.schema, viewer.object_name)),
            );

        if let Some(privs) = privileges {
            header = header.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .ml(px(8.0))
                    .child(self.render_privilege_badge("SELECT", privs.can_select))
                    .child(self.render_privilege_badge("INSERT", privs.can_insert))
                    .child(self.render_privilege_badge("UPDATE", privs.can_update))
                    .child(self.render_privilege_badge("DELETE", privs.can_delete)),
            );
        }

        header = header.child(
            div()
                .ml_auto()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .when_some(viewer.elapsed_ms, |row, ms| {
                    row.child(
                        div()
                            .text_size(px(t.text_xs))
                            .text_color(t.text_muted)
                            .child(format!("{ms:.1} ms")),
                    )
                })
                .child(self.render_button(
                    "btn-back-to-editor",
                    "← SQL Editor",
                    t.bg_surface_elevated,
                    t.bg_hover,
                    t.text_secondary,
                    |this, _window, cx| {
                        this.main_mode = MainViewMode::SqlEditor;
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.render_button(
                    "btn-refresh-ddl",
                    "Refresh DDL",
                    t.bg_surface_elevated,
                    t.bg_hover,
                    t.text_primary,
                    |this, _window, cx| this.refresh_current_ddl(cx),
                    cx,
                ))
                .child(self.render_button(
                    "btn-copy-ddl",
                    "Copy DDL",
                    t.accent,
                    t.accent_hover,
                    t.text_primary,
                    |this, _window, cx| this.copy_current_ddl(cx),
                    cx,
                )),
        );

        let body = if viewer.loading {
            div()
                .p(px(t.spacing_lg))
                .text_size(px(t.text_sm))
                .text_color(t.text_muted)
                .child("Loading DDL from pg_catalog...")
                .into_any_element()
        } else if let Some(ref err) = viewer.error {
            div()
                .p(px(t.spacing_lg))
                .text_size(px(t.text_sm))
                .text_color(t.danger)
                .child(format!("Failed to load DDL: {err}"))
                .into_any_element()
        } else if let Some(ref ddl) = viewer.ddl {
            let mut lines_div = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .p(px(t.spacing_md))
                .rounded(px(t.radius_md))
                .bg(t.bg_input)
                .border_1()
                .border_color(t.border_subtle)
                .font_family(t.font_mono.clone())
                .text_size(px(t.text_sm));

            for (idx, line) in ddl.lines().enumerate() {
                lines_div = lines_div.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(12.0))
                        .child(
                            div()
                                .w(px(36.0))
                                .text_color(t.text_disabled)
                                .child(format!("{:>4}", idx + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_color(t.text_primary)
                                .child(if line.is_empty() {
                                    " ".to_string()
                                } else {
                                    line.to_string()
                                }),
                        ),
                );
            }

            div()
                .id("ddl-code-scroll")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .p(px(t.spacing_lg))
                .child(lines_div)
                .into_any_element()
        } else {
            div()
                .p(px(t.spacing_lg))
                .text_size(px(t.text_sm))
                .text_color(t.text_muted)
                .child("No DDL returned.")
                .into_any_element()
        };

        div()
            .flex()
            .flex_1()
            .flex_col()
            .min_w(px(0.0))
            .h_full()
            .bg(t.bg_app)
            .child(header)
            .child(body)
            .into_any_element()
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

impl Render for InvokeDbView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        div()
            .id("invoke-db-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                this.handle_key_down(ev, cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg_app)
            .text_color(t.text_primary)
            .font_family(t.font_sans.clone())
            .child(self.render_top_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .size_full()
                    .child(self.render_sidebar(cx))
                    .child(self.render_main_content(cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(px(24.0))
                    .px(px(t.spacing_md))
                    .bg(t.bg_surface)
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .text_size(px(t.text_xs))
                    .text_color(t.text_secondary)
                    .child(self.status_message.clone())
                    .child(
                        div()
                            .text_color(t.text_muted)
                            .child("PostgreSQL · Phase 2"),
                    ),
            )
    }
}
