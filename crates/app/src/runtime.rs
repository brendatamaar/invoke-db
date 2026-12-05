//! Single-channel runtime bridge (`tokio <-> async_channel <-> GPUI`).
//!
//! All disk I/O (profiles JSON), Credential Manager calls, and Postgres network
//! I/O execute on a dedicated OS thread (`"invoke-db-tokio"`) running a
//! single-threaded Tokio runtime. The GPUI main thread only ever sends commands
//! via non-blocking [`AppRuntimeHandle::try_send`] and receives coalesced events
//! via `ev_rx.recv().await`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use async_channel::{Receiver, Sender};
use db_core::driver::{
    BoxFuture, CancelHandle, ConnectionConfig, Credentials, DbDriver, DbEngine, DbError, DbSession,
    MetadataSession, NamedParam, TextQueryOptions, TextResult,
};
use db_core::export::{
    ExportOptions, ExportStats, FileExporter, build_table_export_select_sql,
};
use db_core::backup::{
    BackupError, BackupEvent, BackupJob, BackupReport, CancelToken, ToolKind, run_job,
};
use db_core::import::{ImportFailure, ImportOutcome, ImportPreview, ImportReport, run_import_file};
use db_core::schema::{DatabaseInfo, ObjectKind, SchemaInfo, TableInfo};
use db_core::storage::{ColumnMeta, ResultPage};
use db_mysql::MysqlDriver;
use db_pg::{INITIAL_PAGE_ROWS, NEXT_PAGE_ROWS, PgDriver};
use db_sql::executable_statements;
use db_sqlite::SqliteDriver;

use crate::credentials::CredentialStore;
use crate::editor_tab::{
    SqlFileBindingStore, SqlFileBindings, read_sql_file, write_sql_file,
};
use crate::history::{QueryHistory, QueryHistoryStore};
use crate::backup_ui::{BackupRunSpec, DetectedTool, detect_tool_blocking};
use crate::import_ui::{ImportEvent, ImportJob, PreviewRequest};
use crate::profiles::{ConnectionProfile, PasswordPolicy, ProfileStore};
use crate::ssh_tunnels::{SharedTunnelRegistry, TunnelEntry, TunnelRegistry, lock_registry};
use crate::ssh_ui::{
    AppHostKeyVerifier, CredentialSshSecrets, HostKeyUiRequest, KnownHostsStore,
    SharedKnownHosts, SshProfileSettings, SshSecretPromptRequest, secret_kind_for_hop,
    shared_known_hosts,
};
use db_core::driver::Endpoint;
use db_transport::ssh::{SshError, SshTunnel, default_agent_provider};

/// Bounded capacity for UI -> Tokio commands.
pub const COMMAND_CHANNEL_CAPACITY: usize = 64;

/// Bounded capacity for Tokio -> UI events.
pub const EVENT_CHANNEL_CAPACITY: usize = 128;

/// Commands dispatched from the GPUI main thread to the background Tokio worker.
#[derive(Debug)]
pub enum RuntimeCommand {
    LoadProfiles,
    SaveProfiles(Vec<ConnectionProfile>),
    SavePassword {
        profile_id: String,
        password: String,
    },
    DeletePassword {
        profile_id: String,
    },
    ConnectProfile {
        profile_id: String,
        config: ConnectionConfig,
        prompt_password: Option<String>,
        policy: PasswordPolicy,
    },
    LoadSchemaTables {
        profile_id: String,
        schema: String,
    },
    LoadDdl {
        profile_id: String,
        schema: String,
        object_name: String,
        kind: ObjectKind,
    },
    DisconnectProfile {
        profile_id: String,
    },
    /// `Q3` `StartSshHandshake`: open the ONE shared SSH tunnel of a profile
    /// (host keys verified for every hop, no bypass) and an automatic local
    /// forward to `target`. DB connections are opened afterwards, only once
    /// the UI's `Q3` core reached `Connected`.
    OpenSshTunnel {
        profile_id: String,
        profile_name: String,
        settings: SshProfileSettings,
        target: Endpoint,
    },
    /// `Q3` `CloseSshTunnel` / `AbortSshHandshake`.
    CloseSshTunnel {
        profile_id: String,
    },
    /// Phase 7 tool query (EXPLAIN, session/lock monitor, cancel/terminate)
    /// on the profile's METADATA connection (counted by `Q3`, tunneled).
    /// Answered by [`RuntimeEvent::ToolQueryResult`] with the same
    /// `request_id`; the caller ignores stale ids.
    RunToolQuery {
        request_id: u64,
        profile_id: String,
        sql: String,
        opts: TextQueryOptions,
    },
    LoadFileBindings,
    SaveFileBindings(SqlFileBindings),
    OpenSqlFile {
        tab_id: u64,
        path: PathBuf,
    },
    SaveSqlFile {
        tab_id: u64,
        path: PathBuf,
        content: String,
    },
    /// Run `statements` (`(result_tab_id, sql)`) on the tab's session.
    ///
    /// `sql` has `${name}` already substituted. When `params` is non-empty each
    /// statement goes through `DbSession::execute_query_with_params` with the
    /// full binding list (drivers bind the `:name`s the statement uses and
    /// ignore the rest); otherwise `execute_query` is used unchanged.
    ExecuteStatements {
        tab_id: u64,
        profile_id: String,
        config: ConnectionConfig,
        prompt_password: Option<String>,
        policy: PasswordPolicy,
        statements: Vec<(u64, String)>,
        params: Vec<NamedParam>,
    },
    CloseTabSession {
        tab_id: u64,
    },
    FetchNextPage {
        tab_id: u64,
        result_tab_id: u64,
    },
    CancelTabQuery {
        tab_id: u64,
    },
    CommitEditBatch {
        tab_id: u64,
        result_tab_id: u64,
        sql_batch: String,
    },
    BeginTabTx {
        tab_id: u64,
    },
    CommitTabTx {
        tab_id: u64,
    },
    RollbackTabTx {
        tab_id: u64,
    },
    CommitAndCloseTab {
        tab_id: u64,
    },
    RollbackAndCloseTab {
        tab_id: u64,
    },
    LoadQueryHistory,
    SaveQueryHistory(QueryHistory),
    ExportQueryResult {
        path: PathBuf,
        columns: Vec<ColumnMeta>,
        pages: Vec<ResultPage>,
        options: ExportOptions,
    },
    ExportSchemaTable {
        profile_id: String,
        config: ConnectionConfig,
        prompt_password: Option<String>,
        policy: PasswordPolicy,
        schema: String,
        table: String,
        path: PathBuf,
        options: ExportOptions,
    },
    /// Read the first rows of an import file (blocking pool, never the worker).
    PreviewImport {
        request: PreviewRequest,
    },
    /// Run a CSV/JSON import on its own session and thread (Phase 8).
    RunImport {
        profile_id: String,
        config: ConnectionConfig,
        prompt_password: Option<String>,
        policy: PasswordPolicy,
        job: ImportJob,
    },
    /// Locate a backup client tool and probe its version (blocking pool).
    BackupDetectTool {
        kind: ToolKind,
        explicit: Option<PathBuf>,
        server_version: Option<String>,
    },
    /// Run `pg_dump` / `mysqldump` / restore on the blocking pool (Phase 8).
    /// The job's endpoint and password are filled in here (SSH local
    /// forward, credential store); the UI never sees the password.
    RunBackup {
        profile_id: String,
        config: ConnectionConfig,
        prompt_password: Option<String>,
        policy: PasswordPolicy,
        spec: BackupRunSpec,
        cancel: CancelToken,
    },
    Shutdown,
}

/// Events emitted by the background Tokio worker back to the GPUI foreground loop.
#[derive(Debug)]
pub enum RuntimeEvent {
    ProfilesLoaded(Vec<ConnectionProfile>),
    ProfilesLoadFailed {
        error: String,
    },
    ProfilesSaved,
    ProfilesSaveFailed {
        error: String,
    },
    PasswordSaved {
        profile_id: String,
    },
    PasswordDeleted {
        profile_id: String,
    },
    PasswordError {
        profile_id: String,
        error: String,
    },
    ProfileConnected {
        profile_id: String,
        elapsed_ms: f64,
    },
    ProfileConnectFailed {
        profile_id: String,
        error: String,
    },
    ProfileDisconnected {
        profile_id: String,
    },
    /// Host-key verification traffic for the modal / `Q3` core.
    SshHostKey(HostKeyUiRequest),
    /// Password / passphrase prompt for an SSH hop.
    SshSecretPrompt(SshSecretPromptRequest),
    /// Every hop verified + authenticated; local forward listening.
    SshTunnelEstablished {
        profile_id: String,
        local_endpoint: Endpoint,
        elapsed_ms: f64,
    },
    SshTunnelFailed {
        profile_id: String,
        error: String,
    },
    /// Involuntary loss of the SSH connection (`Q3` `TunnelNetworkDrop`).
    SshTunnelDropped {
        profile_id: String,
    },
    SshTunnelClosed {
        profile_id: String,
    },
    ToolQueryResult {
        request_id: u64,
        profile_id: String,
        result: Result<TextResult, String>,
        elapsed_ms: f64,
    },
    DatabasesLoaded {
        profile_id: String,
        databases: Vec<DatabaseInfo>,
    },
    SchemasLoaded {
        profile_id: String,
        database: String,
        schemas: Vec<SchemaInfo>,
    },
    TablesLoaded {
        profile_id: String,
        schema: String,
        tables: Vec<TableInfo>,
        elapsed_ms: f64,
    },
    MetadataError {
        profile_id: String,
        error: String,
    },
    DdlLoaded {
        profile_id: String,
        schema: String,
        object_name: String,
        kind: ObjectKind,
        ddl: String,
        elapsed_ms: f64,
    },
    DdlError {
        profile_id: String,
        schema: String,
        object_name: String,
        error: String,
    },
    FileBindingsLoaded(SqlFileBindings),
    FileBindingsSaved,
    FileBindingsError {
        error: String,
    },
    SqlFileOpened {
        tab_id: u64,
        path: PathBuf,
        content: String,
    },
    SqlFileSaved {
        tab_id: u64,
        path: PathBuf,
    },
    SqlFileError {
        tab_id: u64,
        error: String,
    },
    TabSessionOpened {
        tab_id: u64,
        profile_id: String,
    },
    TabSessionClosed {
        tab_id: u64,
        profile_id: String,
    },
    QuerySchema {
        tab_id: u64,
        result_tab_id: u64,
        columns: Vec<ColumnMeta>,
    },
    QueryPage {
        tab_id: u64,
        result_tab_id: u64,
        page: ResultPage,
        eof: bool,
        elapsed_ms: f64,
    },
    QueryAffectedRows {
        tab_id: u64,
        result_tab_id: u64,
        affected_rows: u64,
        elapsed_ms: f64,
    },
    QueryError {
        tab_id: u64,
        result_tab_id: u64,
        error: String,
    },
    QueryCancelled {
        tab_id: u64,
        result_tab_id: u64,
    },
    EditCommitSucceeded {
        tab_id: u64,
        result_tab_id: u64,
    },
    EditCommitPermissionDenied {
        tab_id: u64,
        result_tab_id: u64,
        message: String,
    },
    EditCommitFailed {
        tab_id: u64,
        result_tab_id: u64,
        message: String,
    },
    TabTxUpdated {
        tab_id: u64,
        in_tx: bool,
        message: String,
    },
    QueryHistoryLoaded(QueryHistory),
    QueryHistorySaved,
    QueryHistoryError {
        error: String,
    },
    ExportCompleted {
        path: PathBuf,
        stats: ExportStats,
    },
    ExportFailed {
        error: String,
    },
    ImportPreviewLoaded {
        request: PreviewRequest,
        result: Result<ImportPreview, String>,
    },
    Import {
        profile_id: String,
        event: ImportEvent,
    },
    BackupToolDetected {
        kind: ToolKind,
        result: Result<DetectedTool, String>,
    },
    Backup {
        profile_id: String,
        event: BackupEvent,
    },
    BackupFinished {
        profile_id: String,
        result: Result<BackupReport, BackupError>,
    },
}

/// Multi-engine driver dispatcher routing `DbEngine::{Postgres, MySql, Sqlite}`
/// to `db-pg`, `db-mysql`, and `db-sqlite`.
#[derive(Clone, Default)]
pub struct MultiEngineDriver {
    pg: PgDriver,
    mysql: MysqlDriver,
    sqlite: SqliteDriver,
}

impl MultiEngineDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DbDriver for MultiEngineDriver {
    fn engine(&self) -> DbEngine {
        DbEngine::Postgres
    }

    fn open_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
        match config.engine {
            DbEngine::Postgres => self.pg.open_session(config, creds),
            DbEngine::MySql => self.mysql.open_session(config, creds),
            DbEngine::Sqlite => self.sqlite.open_session(config, creds),
        }
    }

    fn open_metadata_session<'a>(
        &'a self,
        config: &'a ConnectionConfig,
        creds: &'a Credentials,
    ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
        match config.engine {
            DbEngine::Postgres => self.pg.open_metadata_session(config, creds),
            DbEngine::MySql => self.mysql.open_metadata_session(config, creds),
            DbEngine::Sqlite => self.sqlite.open_metadata_session(config, creds),
        }
    }
}

/// Handle held by the GPUI main thread to communicate with the background Tokio runtime.
pub struct AppRuntimeHandle {
    pub cmd_tx: Sender<RuntimeCommand>,
    pub ev_rx: Receiver<RuntimeEvent>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AppRuntimeHandle {
    /// Spawn the background Tokio thread backed by [`MultiEngineDriver`] (Postgres, MySQL, SQLite).
    pub fn spawn(cred_store: Arc<dyn CredentialStore>, profile_store: ProfileStore) -> Self {
        Self::spawn_with_driver(
            cred_store,
            profile_store,
            Arc::new(MultiEngineDriver::new()),
        )
    }

    /// Spawn the background Tokio thread with an injected [`DbDriver`] (used in tests).
    pub fn spawn_with_driver(
        cred_store: Arc<dyn CredentialStore>,
        profile_store: ProfileStore,
        driver: Arc<dyn DbDriver>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = async_channel::bounded::<RuntimeCommand>(COMMAND_CHANNEL_CAPACITY);
        let (ev_tx, ev_rx) = async_channel::bounded::<RuntimeEvent>(EVENT_CHANNEL_CAPACITY);

        let handle = thread::Builder::new()
            .name("invoke-db-tokio".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build invoke-db tokio runtime");
                rt.block_on(worker_main(cmd_rx, ev_tx, cred_store, profile_store, driver));
            })
            .expect("failed to spawn invoke-db-tokio thread");

        Self {
            cmd_tx,
            ev_rx,
            thread: Some(handle),
        }
    }

    /// Non-blocking send from the UI thread into the bounded command channel.
    pub fn try_send(&self, cmd: RuntimeCommand) -> bool {
        self.cmd_tx.try_send(cmd).is_ok()
    }

    /// Gracefully request worker shutdown and join the background OS thread.
    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send_blocking(RuntimeCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AppRuntimeHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Shutdown);
    }
}

async fn emit(ev_tx: &Sender<RuntimeEvent>, event: RuntimeEvent) -> bool {
    ev_tx.send(event).await.is_ok()
}

fn pick_initial_schema(schemas: &[SchemaInfo]) -> Option<String> {
    if let Some(public) = schemas.iter().find(|s| s.name == "public") {
        return Some(public.name.clone());
    }
    schemas
        .iter()
        .find(|s| !s.name.starts_with("pg_") && s.name != "information_schema")
        .or_else(|| schemas.first())
        .map(|s| s.name.clone())
}

async fn worker_main(
    cmd_rx: Receiver<RuntimeCommand>,
    ev_tx: Sender<RuntimeEvent>,
    cred_store: Arc<dyn CredentialStore>,
    profile_store: ProfileStore,
    driver: Arc<dyn DbDriver>,
) {
    let binding_store = SqlFileBindingStore::with_path(
        profile_store.path().with_file_name("sql_file_bindings.json"),
    );
    let history_store = QueryHistoryStore::with_path(
        profile_store.path().with_file_name("query_history.json"),
    );
    let mut metadata_sessions: HashMap<String, Box<dyn MetadataSession>> = HashMap::new();
    let mut tab_sessions: HashMap<u64, (String, Box<dyn DbSession>)> = HashMap::new();
    let mut tab_cancels: HashMap<u64, Arc<dyn CancelHandle>> = HashMap::new();

    // --- Phase 5: SSH tunnels -------------------------------------------------
    let tunnels: SharedTunnelRegistry = Arc::new(std::sync::Mutex::new(TunnelRegistry::new()));
    // Loaded lazily here (worker thread, after the first frame). A corrupt file
    // is an error, never "empty": that would turn a mismatch into a prompt.
    let known_hosts: Result<SharedKnownHosts, String> =
        KnownHostsStore::load(KnownHostsStore::path_next_to(profile_store.path()))
            .map(shared_known_hosts)
            .map_err(|e| e.to_string());
    let (host_key_tx, host_key_rx) = async_channel::unbounded::<HostKeyUiRequest>();
    let (secret_tx, secret_rx) = async_channel::unbounded::<SshSecretPromptRequest>();
    {
        let host_ev_tx = ev_tx.clone();
        tokio::spawn(async move {
            while let Ok(req) = host_key_rx.recv().await {
                if host_ev_tx.send(RuntimeEvent::SshHostKey(req)).await.is_err() {
                    break;
                }
            }
        });
        let secret_ev_tx = ev_tx.clone();
        tokio::spawn(async move {
            while let Ok(req) = secret_rx.recv().await {
                if secret_ev_tx.send(RuntimeEvent::SshSecretPrompt(req)).await.is_err() {
                    break;
                }
            }
        });
    }

    while let Ok(cmd) = cmd_rx.recv().await {
        match cmd {
            RuntimeCommand::LoadProfiles => {
                let ev = match profile_store.load() {
                    Ok(profiles) => RuntimeEvent::ProfilesLoaded(profiles),
                    Err(err) => RuntimeEvent::ProfilesLoadFailed {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::SaveProfiles(profiles) => {
                let ev = match profile_store.save(&profiles) {
                    Ok(()) => RuntimeEvent::ProfilesSaved,
                    Err(err) => RuntimeEvent::ProfilesSaveFailed {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::SavePassword {
                profile_id,
                password,
            } => {
                let ev = match cred_store.set_password(&profile_id, &password) {
                    Ok(()) => RuntimeEvent::PasswordSaved { profile_id },
                    Err(err) => RuntimeEvent::PasswordError {
                        profile_id,
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::DeletePassword { profile_id } => {
                let ev = match cred_store.delete_password(&profile_id) {
                    Ok(()) => RuntimeEvent::PasswordDeleted { profile_id },
                    Err(err) => RuntimeEvent::PasswordError {
                        profile_id,
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::ConnectProfile {
                profile_id,
                config,
                prompt_password,
                policy,
            } => {
                let password = match (prompt_password, policy) {
                    (Some(pw), _) => Some(pw),
                    (None, PasswordPolicy::Save) => match cred_store.get_password(&profile_id) {
                        Ok(pw) => pw,
                        Err(err) => {
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::ProfileConnectFailed {
                                    profile_id,
                                    error: format!("Credential lookup failed: {err}"),
                                },
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                    },
                    (None, PasswordPolicy::AlwaysAsk) => None,
                };

                let resolved = lock_registry(&tunnels).resolve(&profile_id, config);
                let config = match resolved {
                    Ok(config) => config,
                    Err(error) => {
                        if !emit(&ev_tx, RuntimeEvent::ProfileConnectFailed { profile_id, error })
                            .await
                        {
                            break;
                        }
                        continue;
                    }
                };
                let creds = Credentials { password };
                let started = Instant::now();
                let mut session = match driver.open_metadata_session(&config, &creds).await {
                    Ok(session) => session,
                    Err(err) => {
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::ProfileConnectFailed {
                                profile_id,
                                error: err.to_string(),
                            },
                        )
                        .await
                        {
                            break;
                        }
                        continue;
                    }
                };

                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                if !emit(
                    &ev_tx,
                    RuntimeEvent::ProfileConnected {
                        profile_id: profile_id.clone(),
                        elapsed_ms,
                    },
                )
                .await
                {
                    break;
                }

                // Incrementally load databases -> schemas -> initial schema tables.
                let mut target_db = config.database.clone();
                match session.load_databases().await {
                    Ok(databases) => {
                        if target_db.is_empty()
                            && let Some(first) = databases.first()
                        {
                            target_db = first.name.clone();
                        }
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::DatabasesLoaded {
                                profile_id: profile_id.clone(),
                                databases,
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::MetadataError {
                                profile_id: profile_id.clone(),
                                error: format!("Failed to load databases: {err}"),
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                }

                if !target_db.is_empty() {
                    match session.load_schemas(&target_db).await {
                        Ok(schemas) => {
                            let initial_schema = pick_initial_schema(&schemas);
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::SchemasLoaded {
                                    profile_id: profile_id.clone(),
                                    database: target_db.clone(),
                                    schemas,
                                },
                            )
                            .await
                            {
                                break;
                            }

                            if let Some(schema_name) = initial_schema {
                                let t_tbl = Instant::now();
                                match session.load_tables(&schema_name).await {
                                    Ok(tables) => {
                                        let tbl_ms = t_tbl.elapsed().as_secs_f64() * 1000.0;
                                        if !emit(
                                            &ev_tx,
                                            RuntimeEvent::TablesLoaded {
                                                profile_id: profile_id.clone(),
                                                schema: schema_name,
                                                tables,
                                                elapsed_ms: tbl_ms,
                                            },
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        if !emit(
                                            &ev_tx,
                                            RuntimeEvent::MetadataError {
                                                profile_id: profile_id.clone(),
                                                error: format!(
                                                    "Failed to load tables for {schema_name}: {err}"
                                                ),
                                            },
                                        )
                                        .await
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::MetadataError {
                                    profile_id: profile_id.clone(),
                                    error: format!("Failed to load schemas: {err}"),
                                },
                            )
                            .await
                            {
                                break;
                            }
                        }
                    }
                }

                metadata_sessions.insert(profile_id, session);
            }
            RuntimeCommand::LoadSchemaTables { profile_id, schema } => {
                let Some(session) = metadata_sessions.get_mut(&profile_id) else {
                    if !emit(
                        &ev_tx,
                        RuntimeEvent::MetadataError {
                            profile_id,
                            error: "Profile metadata session is not connected".into(),
                        },
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                };

                let t0 = Instant::now();
                let ev = match session.load_tables(&schema).await {
                    Ok(tables) => RuntimeEvent::TablesLoaded {
                        profile_id,
                        schema,
                        tables,
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    },
                    Err(err) => RuntimeEvent::MetadataError {
                        profile_id,
                        error: format!("Failed to load schema '{schema}': {err}"),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::LoadDdl {
                profile_id,
                schema,
                object_name,
                kind,
            } => {
                let Some(session) = metadata_sessions.get_mut(&profile_id) else {
                    if !emit(
                        &ev_tx,
                        RuntimeEvent::DdlError {
                            profile_id,
                            schema,
                            object_name,
                            error: "Profile metadata session is not connected".into(),
                        },
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                };

                let t0 = Instant::now();
                let ev = match session.load_ddl(&schema, &object_name, kind).await {
                    Ok(ddl) => RuntimeEvent::DdlLoaded {
                        profile_id,
                        schema,
                        object_name,
                        kind,
                        ddl,
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    },
                    Err(err) => RuntimeEvent::DdlError {
                        profile_id,
                        schema,
                        object_name,
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::DisconnectProfile { profile_id } => {
                metadata_sessions.remove(&profile_id);
                // Q3 InvNoCloseTunnelWithActiveSessions: only tear the tunnel
                // down once no tab session of this profile is left.
                if !tab_sessions.values().any(|(pid, _)| pid == &profile_id) {
                    close_tunnel(&tunnels, &profile_id).await;
                }
                if !emit(&ev_tx, RuntimeEvent::ProfileDisconnected { profile_id }).await {
                    break;
                }
            }
            RuntimeCommand::LoadFileBindings => {
                let ev = match binding_store.load() {
                    Ok(bindings) => RuntimeEvent::FileBindingsLoaded(bindings),
                    Err(err) => RuntimeEvent::FileBindingsError {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::SaveFileBindings(bindings) => {
                let ev = match binding_store.save(&bindings) {
                    Ok(()) => RuntimeEvent::FileBindingsSaved,
                    Err(err) => RuntimeEvent::FileBindingsError {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::OpenSqlFile { tab_id, path } => {
                let ev = match read_sql_file(&path) {
                    Ok(content) => RuntimeEvent::SqlFileOpened {
                        tab_id,
                        path,
                        content,
                    },
                    Err(err) => RuntimeEvent::SqlFileError {
                        tab_id,
                        error: format!("Failed to open {}: {err}", path.display()),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::SaveSqlFile {
                tab_id,
                path,
                content,
            } => {
                let ev = match write_sql_file(&path, &content) {
                    Ok(()) => RuntimeEvent::SqlFileSaved { tab_id, path },
                    Err(err) => RuntimeEvent::SqlFileError {
                        tab_id,
                        error: format!("Failed to save {}: {err}", path.display()),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::ExecuteStatements {
                tab_id,
                profile_id,
                config,
                prompt_password,
                policy,
                statements,
                params,
            } => {
                // Close prior tab session if bound profile changed.
                let needs_open = match tab_sessions.get(&tab_id) {
                    Some((existing_pid, _)) if existing_pid == &profile_id => false,
                    Some(_) => {
                        if let Some((old_pid, old_session)) = tab_sessions.remove(&tab_id) {
                            let _ = old_session.close().await;
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::TabSessionClosed {
                                    tab_id,
                                    profile_id: old_pid,
                                },
                            )
                            .await
                            {
                                break;
                            }
                        }
                        true
                    }
                    None => true,
                };

                if needs_open {
                    let password = match (prompt_password, policy) {
                        (Some(pw), _) => Some(pw),
                        (None, PasswordPolicy::Save) => match cred_store.get_password(&profile_id) {
                            Ok(pw) => pw,
                            Err(err) => {
                                let mut broken = false;
                                for (result_tab_id, _) in statements {
                                    if !emit(
                                        &ev_tx,
                                        RuntimeEvent::QueryError {
                                            tab_id,
                                            result_tab_id,
                                            error: format!("Credential lookup failed: {err}"),
                                        },
                                    )
                                    .await
                                    {
                                        broken = true;
                                        break;
                                    }
                                }
                                if broken {
                                    break;
                                }
                                continue;
                            }
                        },
                        (None, PasswordPolicy::AlwaysAsk) => None,
                    };

                    let resolved = lock_registry(&tunnels).resolve(&profile_id, config);
                let config = match resolved {
                        Ok(config) => config,
                        Err(error) => {
                            let mut broken = false;
                            for (result_tab_id, _) in statements {
                                if !emit(
                                    &ev_tx,
                                    RuntimeEvent::QueryError {
                                        tab_id,
                                        result_tab_id,
                                        error: error.clone(),
                                    },
                                )
                                .await
                                {
                                    broken = true;
                                    break;
                                }
                            }
                            if broken {
                                break;
                            }
                            continue;
                        }
                    };
                    let creds = Credentials { password };
                    match driver.open_session(&config, &creds).await {
                        Ok(session) => {
                            let cancel = session.cancel_handle();
                            tab_cancels.insert(tab_id, cancel);
                            tab_sessions.insert(tab_id, (profile_id.clone(), session));
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::TabSessionOpened {
                                    tab_id,
                                    profile_id: profile_id.clone(),
                                },
                            )
                            .await
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let mut broken = false;
                            let err_msg = err.to_string();
                            for (result_tab_id, _) in statements {
                                if !emit(
                                    &ev_tx,
                                    RuntimeEvent::QueryError {
                                        tab_id,
                                        result_tab_id,
                                        error: err_msg.clone(),
                                    },
                                )
                                .await
                                {
                                    broken = true;
                                    break;
                                }
                            }
                            if broken {
                                break;
                            }
                            continue;
                        }
                    }
                }

                let mut channel_closed = false;
                for (result_tab_id, sql) in statements {
                    let Some((_, session)) = tab_sessions.get_mut(&tab_id) else {
                        break;
                    };
                    let started = Instant::now();
                    let outcome = if params.is_empty() {
                        session.execute_query(&sql, INITIAL_PAGE_ROWS).await
                    } else {
                        session
                            .execute_query_with_params(&sql, &params, INITIAL_PAGE_ROWS)
                            .await
                    };
                    match outcome {
                        Ok(result) => {
                            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                            if let Some(schema) = result.schema
                                && !emit(
                                    &ev_tx,
                                    RuntimeEvent::QuerySchema {
                                        tab_id,
                                        result_tab_id,
                                        columns: schema.columns,
                                    },
                                )
                                .await
                            {
                                channel_closed = true;
                                break;
                            }
                            if let Some(batch) = result.first_page {
                                if !emit(
                                    &ev_tx,
                                    RuntimeEvent::QueryPage {
                                        tab_id,
                                        result_tab_id,
                                        page: batch.page,
                                        eof: batch.eof,
                                        elapsed_ms,
                                    },
                                )
                                .await
                                {
                                    channel_closed = true;
                                    break;
                                }
                            } else if let Some(affected_rows) = result.affected_rows
                                && !emit(
                                    &ev_tx,
                                    RuntimeEvent::QueryAffectedRows {
                                        tab_id,
                                        result_tab_id,
                                        affected_rows,
                                        elapsed_ms,
                                    },
                                )
                                .await
                            {
                                channel_closed = true;
                                break;
                            }
                        }
                        Err(DbError::Cancelled) => {
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::QueryCancelled {
                                    tab_id,
                                    result_tab_id,
                                },
                            )
                            .await
                            {
                                channel_closed = true;
                                break;
                            }
                        }
                        Err(err) => {
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::QueryError {
                                    tab_id,
                                    result_tab_id,
                                    error: err.to_string(),
                                },
                            )
                            .await
                            {
                                channel_closed = true;
                                break;
                            }
                        }
                    }
                }
                if channel_closed {
                    break;
                }
            }
            RuntimeCommand::CloseTabSession { tab_id } => {
                tab_cancels.remove(&tab_id);
                if let Some((profile_id, session)) = tab_sessions.remove(&tab_id) {
                    let _ = session.close().await;
                    if !emit(&ev_tx, RuntimeEvent::TabSessionClosed { tab_id, profile_id }).await {
                        break;
                    }
                }
            }
            RuntimeCommand::FetchNextPage {
                tab_id,
                result_tab_id,
            } => {
                let Some((_, session)) = tab_sessions.get_mut(&tab_id) else {
                    continue;
                };
                let started = Instant::now();
                match session.fetch_next_page(NEXT_PAGE_ROWS).await {
                    Ok(batch) => {
                        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::QueryPage {
                                tab_id,
                                result_tab_id,
                                page: batch.page,
                                eof: batch.eof,
                                elapsed_ms,
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(DbError::Cancelled) => {
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::QueryCancelled {
                                tab_id,
                                result_tab_id,
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::QueryError {
                                tab_id,
                                result_tab_id,
                                error: err.to_string(),
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                }
            }
            RuntimeCommand::CancelTabQuery { tab_id } => {
                if let Some(cancel) = tab_cancels.get(&tab_id).cloned() {
                    tokio::spawn(async move {
                        let _ = cancel.cancel().await;
                    });
                }
            }
            RuntimeCommand::CommitEditBatch {
                tab_id,
                result_tab_id,
                sql_batch,
            } => {
                let Some((_, session)) = tab_sessions.get_mut(&tab_id) else {
                    if !emit(
                        &ev_tx,
                        RuntimeEvent::EditCommitFailed {
                            tab_id,
                            result_tab_id,
                            message: "No active database session for this tab".into(),
                        },
                    )
                    .await
                    {
                        break;
                    }
                    continue;
                };

                if let Err(err) = session.begin_tx().await {
                    let ev = match err {
                        DbError::PermissionDenied(msg) => RuntimeEvent::EditCommitPermissionDenied {
                            tab_id,
                            result_tab_id,
                            message: msg,
                        },
                        other => RuntimeEvent::EditCommitFailed {
                            tab_id,
                            result_tab_id,
                            message: other.to_string(),
                        },
                    };
                    if !emit(&ev_tx, ev).await {
                        break;
                    }
                    continue;
                }

                let mut failed: Option<DbError> = None;
                for span in executable_statements(&sql_batch) {
                    let stmt_sql = span.trimmed_text(&sql_batch);
                    let upper = stmt_sql.to_ascii_uppercase();
                    if upper == "BEGIN" || upper == "COMMIT" || upper.is_empty() {
                        continue;
                    }
                    if let Err(err) = session.execute_query(stmt_sql, INITIAL_PAGE_ROWS).await {
                        failed = Some(err);
                        break;
                    }
                }

                let ev = if let Some(err) = failed {
                    let _ = session.rollback_tx().await;
                    match err {
                        DbError::PermissionDenied(msg) => RuntimeEvent::EditCommitPermissionDenied {
                            tab_id,
                            result_tab_id,
                            message: msg,
                        },
                        other => RuntimeEvent::EditCommitFailed {
                            tab_id,
                            result_tab_id,
                            message: other.to_string(),
                        },
                    }
                } else {
                    match session.commit_tx().await {
                        Ok(()) => RuntimeEvent::EditCommitSucceeded {
                            tab_id,
                            result_tab_id,
                        },
                        Err(DbError::PermissionDenied(msg)) => {
                            let _ = session.rollback_tx().await;
                            RuntimeEvent::EditCommitPermissionDenied {
                                tab_id,
                                result_tab_id,
                                message: msg,
                            }
                        }
                        Err(other) => {
                            let _ = session.rollback_tx().await;
                            RuntimeEvent::EditCommitFailed {
                                tab_id,
                                result_tab_id,
                                message: other.to_string(),
                            }
                        }
                    }
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::BeginTabTx { tab_id } => {
                if let Some((_, session)) = tab_sessions.get_mut(&tab_id) {
                    let ev = match session.begin_tx().await {
                        Ok(()) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: true,
                            message: "Explicit transaction started".into(),
                        },
                        Err(err) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: false,
                            message: format!("BEGIN failed: {err}"),
                        },
                    };
                    if !emit(&ev_tx, ev).await {
                        break;
                    }
                }
            }
            RuntimeCommand::CommitTabTx { tab_id } => {
                if let Some((_, session)) = tab_sessions.get_mut(&tab_id) {
                    let ev = match session.commit_tx().await {
                        Ok(()) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: false,
                            message: "Transaction committed".into(),
                        },
                        Err(err) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: true,
                            message: format!("COMMIT failed: {err}"),
                        },
                    };
                    if !emit(&ev_tx, ev).await {
                        break;
                    }
                }
            }
            RuntimeCommand::RollbackTabTx { tab_id } => {
                if let Some((_, session)) = tab_sessions.get_mut(&tab_id) {
                    let ev = match session.rollback_tx().await {
                        Ok(()) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: false,
                            message: "Transaction rolled back".into(),
                        },
                        Err(err) => RuntimeEvent::TabTxUpdated {
                            tab_id,
                            in_tx: false,
                            message: format!("ROLLBACK error: {err}"),
                        },
                    };
                    if !emit(&ev_tx, ev).await {
                        break;
                    }
                }
            }
            RuntimeCommand::CommitAndCloseTab { tab_id } => {
                tab_cancels.remove(&tab_id);
                if let Some((profile_id, mut session)) = tab_sessions.remove(&tab_id) {
                    let _ = session.commit_tx().await;
                    let _ = session.close().await;
                    if !emit(&ev_tx, RuntimeEvent::TabSessionClosed { tab_id, profile_id }).await {
                        break;
                    }
                }
            }
            RuntimeCommand::RollbackAndCloseTab { tab_id } => {
                tab_cancels.remove(&tab_id);
                if let Some((profile_id, mut session)) = tab_sessions.remove(&tab_id) {
                    let _ = session.rollback_tx().await;
                    let _ = session.close().await;
                    if !emit(&ev_tx, RuntimeEvent::TabSessionClosed { tab_id, profile_id }).await {
                        break;
                    }
                }
            }
            RuntimeCommand::LoadQueryHistory => {
                let ev = match history_store.load() {
                    Ok(history) => RuntimeEvent::QueryHistoryLoaded(history),
                    Err(err) => RuntimeEvent::QueryHistoryError {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::SaveQueryHistory(history) => {
                let ev = match history_store.save(&history) {
                    Ok(()) => RuntimeEvent::QueryHistorySaved,
                    Err(err) => RuntimeEvent::QueryHistoryError {
                        error: err.to_string(),
                    },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::ExportQueryResult {
                path,
                columns,
                pages,
                options,
            } => {
                let ev = match export_pages_to_file(&path, columns, &pages, options) {
                    Ok(stats) => RuntimeEvent::ExportCompleted { path, stats },
                    Err(error) => RuntimeEvent::ExportFailed { error },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::ExportSchemaTable {
                profile_id,
                config,
                prompt_password,
                policy,
                schema,
                table,
                path,
                options,
            } => {
                let password = match (prompt_password, policy) {
                    (Some(pw), _) => Some(pw),
                    (None, PasswordPolicy::Save) => match cred_store.get_password(&profile_id) {
                        Ok(pw) => pw,
                        Err(err) => {
                            if !emit(
                                &ev_tx,
                                RuntimeEvent::ExportFailed {
                                    error: format!("Credential lookup failed: {err}"),
                                },
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                    },
                    (None, PasswordPolicy::AlwaysAsk) => None,
                };
                let creds = Credentials { password };
                let schema_opt = (!schema.trim().is_empty()).then_some(schema.as_str());
                let select_sql = match build_table_export_select_sql(config.engine, schema_opt, &table) {
                    Ok(sql) => sql,
                    Err(err) => {
                        if !emit(
                            &ev_tx,
                            RuntimeEvent::ExportFailed {
                                error: err.to_string(),
                            },
                        )
                        .await
                        {
                            break;
                        }
                        continue;
                    }
                };

                let resolved = lock_registry(&tunnels).resolve(&profile_id, config);
                let config = match resolved {
                    Ok(config) => config,
                    Err(error) => {
                        if !emit(&ev_tx, RuntimeEvent::ExportFailed { error }).await {
                            break;
                        }
                        continue;
                    }
                };
                let res = stream_table_export_to_file(
                    &driver,
                    &config,
                    &creds,
                    &select_sql,
                    &path,
                    options,
                )
                .await;
                let ev = match res {
                    Ok(stats) => RuntimeEvent::ExportCompleted { path, stats },
                    Err(error) => RuntimeEvent::ExportFailed { error },
                };
                if !emit(&ev_tx, ev).await {
                    break;
                }
            }
            RuntimeCommand::OpenSshTunnel {
                profile_id,
                profile_name,
                settings,
                target,
            } => {
                let known_hosts = match &known_hosts {
                    Ok(store) => store.clone(),
                    Err(error) => {
                        let error = format!("known_hosts.json is unreadable: {error}");
                        if !emit(&ev_tx, RuntimeEvent::SshTunnelFailed { profile_id, error }).await {
                            break;
                        }
                        continue;
                    }
                };
                // Never two tunnels for one profile (InvSingleSharedTunnelPerProfile).
                close_tunnel(&tunnels, &profile_id).await;
                // Runs as its own task so the worker stays responsive while the
                // user answers the host-key / secret prompts.
                tokio::spawn(open_ssh_tunnel_task(
                    profile_id,
                    profile_name,
                    settings,
                    target,
                    SshTaskDeps {
                        tunnels: tunnels.clone(),
                        known_hosts,
                        cred_store: cred_store.clone(),
                        host_key_tx: host_key_tx.clone(),
                        secret_tx: secret_tx.clone(),
                        ev_tx: ev_tx.clone(),
                    },
                ));
            }
            RuntimeCommand::RunToolQuery {
                request_id,
                profile_id,
                sql,
                opts,
            } => {
                let started = Instant::now();
                let result = match metadata_sessions.get_mut(&profile_id) {
                    Some(session) => session
                        .query_text(&sql, opts)
                        .await
                        .map_err(|e| e.to_string()),
                    None => Err("Profile is not connected (no metadata connection)".to_string()),
                };
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                if !emit(
                    &ev_tx,
                    RuntimeEvent::ToolQueryResult {
                        request_id,
                        profile_id,
                        result,
                        elapsed_ms,
                    },
                )
                .await
                {
                    break;
                }
            }
            RuntimeCommand::CloseSshTunnel { profile_id } => {
                if tab_sessions.values().any(|(pid, _)| pid == &profile_id) {
                    // Refuse: Q3 never closes a tunnel under active sessions.
                    continue;
                }
                metadata_sessions.remove(&profile_id);
                if close_tunnel(&tunnels, &profile_id).await
                    && !emit(&ev_tx, RuntimeEvent::SshTunnelClosed { profile_id }).await
                {
                    break;
                }
            }
            RuntimeCommand::PreviewImport { request } => {
                let ev_tx = ev_tx.clone();
                tokio::spawn(async move {
                    let req = request.clone();
                    let result = tokio::task::spawn_blocking(move || req.run())
                        .await
                        .unwrap_or_else(|e| Err(format!("preview task failed: {e}")));
                    let _ = ev_tx
                        .send(RuntimeEvent::ImportPreviewLoaded { request, result })
                        .await;
                });
            }
            RuntimeCommand::RunImport {
                profile_id,
                config,
                prompt_password,
                policy,
                job,
            } => {
                let prepared = match lookup_password(&cred_store, &profile_id, prompt_password, policy)
                {
                    Ok(password) => {
                        let resolved = lock_registry(&tunnels).resolve(&profile_id, config);
                        resolved.map(|config| (config, Credentials { password }))
                    }
                    Err(error) => Err(error),
                };
                match prepared {
                    Ok((config, creds)) => {
                        spawn_import_thread(driver.clone(), config, creds, profile_id, job, ev_tx.clone());
                    }
                    Err(error) => {
                        let report = import_failed_before_start(error);
                        let ev = RuntimeEvent::Import {
                            profile_id,
                            event: ImportEvent::Finished(report),
                        };
                        if !emit(&ev_tx, ev).await {
                            break;
                        }
                    }
                }
            }
            RuntimeCommand::BackupDetectTool {
                kind,
                explicit,
                server_version,
            } => {
                let ev_tx = ev_tx.clone();
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        detect_tool_blocking(kind, explicit.as_deref(), server_version.as_deref())
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("tool detection failed: {e}")));
                    let _ = ev_tx
                        .send(RuntimeEvent::BackupToolDetected { kind, result })
                        .await;
                });
            }
            RuntimeCommand::RunBackup {
                profile_id,
                config,
                prompt_password,
                policy,
                mut spec,
                cancel,
            } => {
                let prepared = lookup_password(&cred_store, &profile_id, prompt_password, policy)
                    .and_then(|password| {
                        let config = lock_registry(&tunnels).resolve(&profile_id, config)?;
                        Ok((config, password))
                    });
                match prepared.and_then(|(config, password)| {
                    route_backup_job(&mut spec.job, &config, password)
                }) {
                    Ok(()) => {
                        let ev_tx = ev_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let pid = profile_id.clone();
                            let tx = ev_tx.clone();
                            let result =
                                run_job(&spec.job, &spec.program, spec.flavor, &cancel, |event| {
                                    let ev = RuntimeEvent::Backup {
                                        profile_id: pid.clone(),
                                        event,
                                    };
                                    // Logs must not be lost; progress is advisory.
                                    if matches!(ev, RuntimeEvent::Backup { event: BackupEvent::Log(_), .. }) {
                                        let _ = tx.send_blocking(ev);
                                    } else {
                                        let _ = tx.try_send(ev);
                                    }
                                });
                            let _ = ev_tx.send_blocking(RuntimeEvent::BackupFinished {
                                profile_id,
                                result,
                            });
                        });
                    }
                    Err(error) => {
                        let ev = RuntimeEvent::BackupFinished {
                            profile_id,
                            result: Err(BackupError::InvalidRequest(error)),
                        };
                        if !emit(&ev_tx, ev).await {
                            break;
                        }
                    }
                }
            }
            RuntimeCommand::Shutdown => {
                tab_cancels.clear();
                for (_, (_, session)) in tab_sessions.drain() {
                    let _ = session.close().await;
                }
                metadata_sessions.clear();
                let ids: Vec<String> = {
                    let reg = lock_registry(&tunnels);
                    reg.profile_ids().map(str::to_string).collect()
                };
                for id in ids {
                    close_tunnel(&tunnels, &id).await;
                }
                break;
            }
        }
    }
}

/// Remove and close the profile's tunnel. Returns `true` if one existed.
async fn close_tunnel(tunnels: &SharedTunnelRegistry, profile_id: &str) -> bool {
    let entry = lock_registry(tunnels).remove(profile_id);
    match entry {
        Some(entry) => {
            // Wait for the listener to drop so the port is released before
            // ProfileDisconnected / SshTunnelClosed is reported.
            entry.forward.close_and_wait().await;
            let _ = entry.tunnel.close().await;
            true
        }
        None => false,
    }
}

struct SshTaskDeps {
    tunnels: SharedTunnelRegistry,
    known_hosts: SharedKnownHosts,
    cred_store: Arc<dyn CredentialStore>,
    host_key_tx: Sender<HostKeyUiRequest>,
    secret_tx: Sender<SshSecretPromptRequest>,
    ev_tx: Sender<RuntimeEvent>,
}

/// How often a live tunnel is checked for an involuntary drop.
const TUNNEL_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

async fn open_ssh_tunnel_task(
    profile_id: String,
    profile_name: String,
    settings: SshProfileSettings,
    target: Endpoint,
    deps: SshTaskDeps,
) {
    let started = Instant::now();
    let config = settings.tunnel.clone();
    let secrets = CredentialSshSecrets::new(
        profile_id.clone(),
        profile_name.clone(),
        deps.cred_store.clone(),
        settings.secret_policies.clone(),
        deps.secret_tx.clone(),
    );
    let verifier = AppHostKeyVerifier::new(
        profile_id.clone(),
        profile_name,
        config.hops.len(),
        deps.known_hosts.clone(),
        deps.host_key_tx.clone(),
    );
    let result = SshTunnel::connect(
        config.clone(),
        secrets.clone().into_shared(),
        verifier.into_shared(),
        default_agent_provider(),
    )
    .await;

    let tunnel = match result {
        Ok(tunnel) => tunnel,
        Err(err) => {
            // A rejected saved secret must not be retried forever.
            if let SshError::AuthFailed { hop_index, .. } = &err
                && let Some(hop) = config.hops.get(*hop_index)
                && let Some(kind) = secret_kind_for_hop(hop)
            {
                let _ = secrets.forget(hop, kind);
            }
            let _ = deps
                .ev_tx
                .send(RuntimeEvent::SshTunnelFailed {
                    profile_id,
                    error: err.to_string(),
                })
                .await;
            return;
        }
    };

    let forward = match tunnel.local_forward(&target).await {
        Ok(forward) => forward,
        Err(err) => {
            let _ = tunnel.close().await;
            let _ = deps
                .ev_tx
                .send(RuntimeEvent::SshTunnelFailed {
                    profile_id,
                    error: format!("local port forward failed: {err}"),
                })
                .await;
            return;
        }
    };
    let local_endpoint = forward.local_endpoint.clone();
    lock_registry(&deps.tunnels).insert(
        profile_id.clone(),
        TunnelEntry {
            tunnel: tunnel.clone(),
            forward,
        },
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if deps
        .ev_tx
        .send(RuntimeEvent::SshTunnelEstablished {
            profile_id: profile_id.clone(),
            local_endpoint,
            elapsed_ms,
        })
        .await
        .is_err()
    {
        return;
    }

    // Watch for an involuntary drop until the entry is replaced or closed.
    loop {
        tokio::time::sleep(TUNNEL_WATCH_INTERVAL).await;
        let dropped = {
            let reg = lock_registry(&deps.tunnels);
            if !reg.holds(&profile_id, &tunnel) {
                return;
            }
            reg.get(&profile_id).is_some_and(|e| !e.is_live())
        };
        if dropped {
            // Keep the (dead) entry registered: resolve() fails closed until
            // the UI acknowledges with CloseSshTunnel / DisconnectProfile.
            let _ = deps
                .ev_tx
                .send(RuntimeEvent::SshTunnelDropped { profile_id })
                .await;
            return;
        }
    }
}

/// Point a backup/restore job at the resolved endpoint (direct or the SSH
/// tunnel's local forward) and attach the password.
fn route_backup_job(
    job: &mut BackupJob,
    config: &ConnectionConfig,
    password: Option<String>,
) -> Result<(), String> {
    let target = match job {
        BackupJob::Backup(req) => &mut req.target,
        BackupJob::Restore(req) => &mut req.target,
    };
    let endpoint = config
        .endpoint
        .as_ref()
        .ok_or_else(|| "Profile has no host/port".to_string())?;
    target.host = endpoint.host.clone();
    target.port = endpoint.port;
    target.password = password.filter(|p| !p.is_empty());
    Ok(())
}

/// Report for an import that failed before any row was sent (connect, credentials,
/// tunnel); nothing was written.
fn import_failed_before_start(message: String) -> ImportReport {
    ImportReport {
        outcome: ImportOutcome::Failed(ImportFailure::Database {
            message,
            first_row: None,
            last_row: None,
        }),
        rows_read: 0,
        rows_inserted: 0,
        rows_skipped: 0,
        batches: 0,
        errors: Vec::new(),
        errors_total: 0,
        deleted_existing: None,
        warnings: Vec::new(),
        rollback_error: None,
        elapsed_ms: 0,
    }
}

/// Stored / prompted DB password for a profile.
fn lookup_password(
    cred_store: &Arc<dyn CredentialStore>,
    profile_id: &str,
    prompt_password: Option<String>,
    policy: PasswordPolicy,
) -> Result<Option<String>, String> {
    match (prompt_password, policy) {
        (Some(pw), _) => Ok(Some(pw)),
        (None, PasswordPolicy::Save) => cred_store
            .get_password(profile_id)
            .map_err(|e| format!("Credential lookup failed: {e}")),
        (None, PasswordPolicy::AlwaysAsk) => Ok(None),
    }
}

/// Imports read the file synchronously, so they get their own thread and
/// runtime instead of blocking the sequential worker loop.
fn spawn_import_thread(
    driver: Arc<dyn DbDriver>,
    config: ConnectionConfig,
    creds: Credentials,
    profile_id: String,
    job: ImportJob,
    ev_tx: async_channel::Sender<RuntimeEvent>,
) {
    let spawned = thread::Builder::new()
        .name("invoke-db-import".into())
        .spawn({
            let ev_tx = ev_tx.clone();
            let profile_id = profile_id.clone();
            move || {
                let finish = |report: ImportReport| {
                    let _ = ev_tx.send_blocking(RuntimeEvent::Import {
                        profile_id: profile_id.clone(),
                        event: ImportEvent::Finished(report),
                    });
                };
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => return finish(import_failed_before_start(e.to_string())),
                };
                rt.block_on(async {
                    let mut session = match driver.open_session(&config, &creds).await {
                        Ok(session) => session,
                        Err(e) => return finish(import_failed_before_start(e.to_string())),
                    };
                    let progress_tx = ev_tx.clone();
                    let progress_pid = profile_id.clone();
                    let mut on_progress = move |p| {
                        // Progress is advisory: drop it when the UI is behind.
                        let _ = progress_tx.try_send(RuntimeEvent::Import {
                            profile_id: progress_pid.clone(),
                            event: ImportEvent::Progress(p),
                        });
                    };
                    let report =
                        run_import_file(&mut *session, &job.plan, &job.cancel, &mut on_progress)
                            .await;
                    let discard = report.rollback_error.is_some();
                    finish(report);
                    if !discard {
                        let _ = session.close().await;
                    }
                });
            }
        });
    if let Err(e) = spawned {
        let _ = ev_tx.try_send(RuntimeEvent::Import {
            profile_id,
            event: ImportEvent::Finished(import_failed_before_start(e.to_string())),
        });
    }
}

fn export_pages_to_file(
    path: &std::path::Path,
    columns: Vec<ColumnMeta>,
    pages: &[ResultPage],
    options: ExportOptions,
) -> Result<ExportStats, String> {
    let mut exporter = FileExporter::create(path, columns, options)
        .map_err(|e| format!("Failed to create {}: {e}", path.display()))?;
    for page in pages {
        exporter.write_page(page).map_err(|e| e.to_string())?;
    }
    exporter.finish().map_err(|e| e.to_string())
}

async fn stream_table_export_to_file(
    driver: &Arc<dyn DbDriver>,
    config: &ConnectionConfig,
    creds: &Credentials,
    select_sql: &str,
    path: &std::path::Path,
    options: ExportOptions,
) -> Result<ExportStats, String> {
    let mut session = driver
        .open_session(config, creds)
        .await
        .map_err(|e| e.to_string())?;
    let first = session
        .execute_query(select_sql, INITIAL_PAGE_ROWS)
        .await
        .map_err(|e| e.to_string())?;
    let columns = first.schema.map(|s| s.columns).unwrap_or_default();

    let mut exporter = FileExporter::create(path, columns, options)
        .map_err(|e| format!("Failed to create {}: {e}", path.display()))?;

    let mut eof = true;
    if let Some(batch) = first.first_page {
        exporter.write_page(&batch.page).map_err(|e| e.to_string())?;
        eof = batch.eof;
    }

    while !eof {
        let next = session
            .fetch_next_page(NEXT_PAGE_ROWS)
            .await
            .map_err(|e| e.to_string())?;
        exporter.write_page(&next.page).map_err(|e| e.to_string())?;
        eof = next.eof;
    }

    let _ = session.close().await;
    exporter.finish().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use db_core::driver::{
        BoxFuture, CancelHandle, DbEngine, DbError, DbSession, PageBatch, QuerySchema, SslMode,
        StatementResult,
    };
    use db_core::schema::{ColumnInfo, TablePrivileges};
    use db_core::storage::ColumnData;

    use crate::credentials::InMemoryCredStore;
    use crate::profiles::generate_profile_id;

    struct FakeMetadataSession;

    impl MetadataSession for FakeMetadataSession {
        fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
            Box::pin(async {
                Ok(vec![DatabaseInfo {
                    name: "appdb".into(),
                    schemas: Vec::new(),
                }])
            })
        }

        fn load_schemas<'a>(
            &'a mut self,
            _database: &'a str,
        ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
            Box::pin(async {
                Ok(vec![SchemaInfo {
                    name: "public".into(),
                    tables: Vec::new(),
                    views: Vec::new(),
                    functions: Vec::new(),
                }])
            })
        }

        fn load_tables<'a>(
            &'a mut self,
            schema: &'a str,
        ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
            let schema = schema.to_string();
            Box::pin(async move {
                Ok(vec![TableInfo {
                    schema,
                    name: "users".into(),
                    kind: ObjectKind::Table,
                    columns: vec![ColumnInfo {
                        name: "id".into(),
                        data_type: "bigint".into(),
                        nullable: false,
                        default_expr: None,
                        is_primary_key: true,
                        ordinal: 1,
                        privileges: None,
                    }],
                    foreign_keys: Vec::new(),
                    privileges: TablePrivileges::all(),
                    estimated_rows: Some(10),
                }])
            })
        }

        fn load_ddl<'a>(
            &'a mut self,
            schema: &'a str,
            object_name: &'a str,
            _kind: ObjectKind,
        ) -> BoxFuture<'a, Result<String, DbError>> {
            let ddl = format!("CREATE TABLE \"{schema}\".\"{object_name}\" (id bigint PRIMARY KEY);");
            Box::pin(async move { Ok(ddl) })
        }
    }

    struct NoopCancel;

    impl CancelHandle for NoopCancel {
        fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct FakeDbSession;

    impl DbSession for FakeDbSession {
        fn engine(&self) -> DbEngine {
            DbEngine::Postgres
        }

        fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
            Arc::new(NoopCancel)
        }

        fn execute_query<'a>(
            &'a mut self,
            sql: &'a str,
            _initial_page_size: usize,
        ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
            let trimmed = sql.trim().to_ascii_uppercase();
            Box::pin(async move {
                if trimmed.starts_with("SELECT") {
                    let mut col = ColumnData::new_int64(1);
                    col.push_i64(Some(42));
                    Ok(StatementResult {
                        affected_rows: None,
                        schema: Some(QuerySchema {
                            columns: vec![ColumnMeta {
                                name: "val".into(),
                                type_name: "int8".into(),
                                type_oid: 20,
                            }],
                        }),
                        first_page: Some(PageBatch {
                            page: ResultPage {
                                row_count: 1,
                                columns: vec![col],
                            },
                            eof: true,
                        }),
                    })
                } else {
                    Ok(StatementResult {
                        affected_rows: Some(3),
                        schema: None,
                        first_page: None,
                    })
                }
            })
        }

        fn fetch_next_page<'a>(
            &'a mut self,
            _page_size: usize,
        ) -> BoxFuture<'a, Result<PageBatch, DbError>> {
            Box::pin(async {
                Ok(PageBatch {
                    page: ResultPage::default(),
                    eof: true,
                })
            })
        }

        fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }

        fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }

        fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }

        fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }

        fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }

        fn close<'a>(self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct FakeDriver {
        expected_password: Option<String>,
    }

    impl DbDriver for FakeDriver {
        fn engine(&self) -> DbEngine {
            DbEngine::Postgres
        }

        fn open_session<'a>(
            &'a self,
            _config: &'a ConnectionConfig,
            creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
            let expected = self.expected_password.clone();
            let got = creds.password.clone();
            Box::pin(async move {
                if got == expected {
                    Ok(Box::new(FakeDbSession) as Box<dyn DbSession>)
                } else {
                    Err(DbError::AuthenticationFailed)
                }
            })
        }

        fn open_metadata_session<'a>(
            &'a self,
            _config: &'a ConnectionConfig,
            creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
            let expected = self.expected_password.clone();
            let got = creds.password.clone();
            Box::pin(async move {
                if got == expected {
                    Ok(Box::new(FakeMetadataSession) as Box<dyn MetadataSession>)
                } else {
                    Err(DbError::AuthenticationFailed)
                }
            })
        }
    }

    fn temp_store_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "invoke-db-rt-{tag}-{}-{}.json",
            std::process::id(),
            generate_profile_id()
        ))
    }

    #[test]
    fn runtime_load_profiles_save_password_connect_ddl_and_shutdown() {
        let path = temp_store_path("roundtrip");
        let store = ProfileStore::new(&path);
        let profile = ConnectionProfile::new_postgres(
            "prof-1",
            "Test PG",
            "localhost",
            5432,
            "appdb",
            "postgres",
            SslMode::Disable,
            PasswordPolicy::Save,
        );
        store.save(std::slice::from_ref(&profile)).unwrap();

        let creds = Arc::new(InMemoryCredStore::new());
        let driver = Arc::new(FakeDriver {
            expected_password: Some("hunter2".into()),
        });
        let mut rt = AppRuntimeHandle::spawn_with_driver(creds.clone(), store, driver);

        // 1. LoadProfiles off main thread
        assert!(rt.try_send(RuntimeCommand::LoadProfiles));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::ProfilesLoaded(loaded) => assert_eq!(loaded, vec![profile.clone()]),
            other => panic!("expected ProfilesLoaded, got {other:?}"),
        }

        // 2. SavePassword off main thread and confirm stored in CredentialStore
        assert!(rt.try_send(RuntimeCommand::SavePassword {
            profile_id: "prof-1".into(),
            password: "hunter2".into(),
        }));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::PasswordSaved { profile_id } => assert_eq!(profile_id, "prof-1"),
            other => panic!("expected PasswordSaved, got {other:?}"),
        }
        assert_eq!(
            creds.get_password("prof-1").unwrap().as_deref(),
            Some("hunter2")
        );

        // 3. ConnectProfile resolves saved password from cred_store & loads incremental metadata
        assert!(rt.try_send(RuntimeCommand::ConnectProfile {
            profile_id: "prof-1".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::Save,
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::ProfileConnected { ref profile_id, .. } if profile_id == "prof-1"
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::DatabasesLoaded { ref databases, .. } if databases.len() == 1
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::SchemasLoaded { ref database, ref schemas, .. }
                if database == "appdb" && schemas.len() == 1
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::TablesLoaded { ref schema, ref tables, .. }
                if schema == "public" && tables.len() == 1 && tables[0].name == "users"
        ));

        // 4. LoadDdl returns DDL for selected table
        assert!(rt.try_send(RuntimeCommand::LoadDdl {
            profile_id: "prof-1".into(),
            schema: "public".into(),
            object_name: "users".into(),
            kind: ObjectKind::Table,
        }));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::DdlLoaded { ddl, .. } => {
                assert!(ddl.contains("CREATE TABLE \"public\".\"users\""));
            }
            other => panic!("expected DdlLoaded, got {other:?}"),
        }

        // 5. DisconnectProfile cleans up session
        assert!(rt.try_send(RuntimeCommand::DisconnectProfile {
            profile_id: "prof-1".into(),
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::ProfileDisconnected { ref profile_id } if profile_id == "prof-1"
        ));

        // 6. Clean Shutdown joins the Tokio thread
        rt.shutdown();

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn runtime_executes_multi_statement_and_sql_file_bindings() {
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-rt-p2-{}-{}",
            std::process::id(),
            generate_profile_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("profiles.json");
        let sql_path = dir.join("report.sql");

        let store = ProfileStore::new(&store_path);
        let profile = ConnectionProfile::new_postgres(
            "prof-p2",
            "Analytics",
            "localhost",
            5432,
            "appdb",
            "postgres",
            SslMode::Disable,
            PasswordPolicy::Save,
        );

        let creds = Arc::new(InMemoryCredStore::new());
        creds.set_password("prof-p2", "pw").unwrap();
        let driver = Arc::new(FakeDriver {
            expected_password: Some("pw".into()),
        });
        let mut rt = AppRuntimeHandle::spawn_with_driver(creds, store, driver);

        // Save and open .sql file off main thread
        assert!(rt.try_send(RuntimeCommand::SaveSqlFile {
            tab_id: 1,
            path: sql_path.clone(),
            content: "SELECT 42; UPDATE users SET active = true WHERE id = 1;".into(),
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::SqlFileSaved { tab_id: 1, .. }
        ));

        assert!(rt.try_send(RuntimeCommand::OpenSqlFile {
            tab_id: 1,
            path: sql_path.clone(),
        }));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::SqlFileOpened {
                tab_id: 1, content, ..
            } => assert!(content.contains("SELECT 42")),
            other => panic!("expected SqlFileOpened, got {other:?}"),
        }

        // Save and reload file bindings
        let mut bindings = SqlFileBindings::new();
        bindings.set(&sql_path, "prof-p2");
        assert!(rt.try_send(RuntimeCommand::SaveFileBindings(bindings.clone())));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::FileBindingsSaved
        ));
        assert!(rt.try_send(RuntimeCommand::LoadFileBindings));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::FileBindingsLoaded(loaded) => {
                assert_eq!(loaded.get(&sql_path), Some("prof-p2"));
            }
            other => panic!("expected FileBindingsLoaded, got {other:?}"),
        }

        // Execute 2 statements -> lazy TabSessionOpened + separate result tab events
        assert!(rt.try_send(RuntimeCommand::ExecuteStatements {
            tab_id: 1,
            profile_id: "prof-p2".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::Save,
            params: Vec::new(),
            statements: vec![
                (10, "SELECT 42".into()),
                (11, "UPDATE users SET active = true WHERE id = 1".into()),
            ],
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::TabSessionOpened { tab_id: 1, ref profile_id } if profile_id == "prof-p2"
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QuerySchema { tab_id: 1, result_tab_id: 10, ref columns } if columns.len() == 1
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryPage { tab_id: 1, result_tab_id: 10, ref page, eof: true, .. } if page.row_count == 1
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryAffectedRows { tab_id: 1, result_tab_id: 11, affected_rows: 3, .. }
        ));

        // Close tab session
        assert!(rt.try_send(RuntimeCommand::CloseTabSession { tab_id: 1 }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::TabSessionClosed { tab_id: 1, ref profile_id } if profile_id == "prof-p2"
        ));

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_engine_runtime_connects_sqlite_and_streams_table_export_with_bom() {
        let dir = std::env::temp_dir().join(format!(
            "invoke-db-rt-sqlite-export-{}-{}",
            std::process::id(),
            generate_profile_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("profiles.json");
        let db_path = dir.join("sample.sqlite");
        let csv_path = dir.join("items.csv");

        let profile = ConnectionProfile::new_sqlite(
            "sqlite-1",
            "Local SQLite",
            db_path.to_string_lossy().into_owned(),
            false,
        );
        let store = ProfileStore::new(&store_path);
        let creds = Arc::new(InMemoryCredStore::new());
        let mut rt = AppRuntimeHandle::spawn(creds, store);

        // Seed table via ExecuteStatements routed through MultiEngineDriver -> SqliteDriver
        assert!(rt.try_send(RuntimeCommand::ExecuteStatements {
            tab_id: 7,
            profile_id: "sqlite-1".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
            params: Vec::new(),
            statements: vec![
                (1, "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)".into()),
                (2, "INSERT INTO items (id, label) VALUES (1, 'Alpha'), (2, 'Beta, \"Quoted\"')".into()),
            ],
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::TabSessionOpened { tab_id: 7, .. }
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryAffectedRows { tab_id: 7, result_tab_id: 1, .. }
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryAffectedRows { tab_id: 7, result_tab_id: 2, affected_rows: 2, .. }
        ));

        // Stream-export the SQLite table directly to CSV with UTF-8 BOM
        let mut opts =
            ExportOptions::for_format(db_core::export::ExportFormat::Csv, DbEngine::Sqlite);
        opts.include_bom = true;
        assert!(rt.try_send(RuntimeCommand::ExportSchemaTable {
            profile_id: "sqlite-1".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
            schema: "main".into(),
            table: "items".into(),
            path: csv_path.clone(),
            options: opts,
        }));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::ExportCompleted { stats, .. } => {
                assert_eq!(stats.rows_written, 2);
                let bytes = fs::read(&csv_path).unwrap();
                assert!(bytes.starts_with(db_core::export::UTF8_BOM));
                let text = std::str::from_utf8(&bytes[3..]).unwrap();
                assert!(text.contains("id,label"));
                assert!(text.contains("1,Alpha"));
                assert!(text.contains("2,\"Beta, \"\"Quoted\"\"\""));
            }
            other => panic!("expected ExportCompleted, got {other:?}"),
        }

        // Phase 8: the same table streamed to an .xlsx workbook.
        let xlsx_path = dir.join("items.xlsx");
        let mut xlsx_opts =
            ExportOptions::for_format(db_core::export::ExportFormat::Xlsx, DbEngine::Sqlite);
        xlsx_opts.table_name = Some("items".into());
        assert!(rt.try_send(RuntimeCommand::ExportSchemaTable {
            profile_id: "sqlite-1".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
            schema: "main".into(),
            table: "items".into(),
            path: xlsx_path.clone(),
            options: xlsx_opts,
        }));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::ExportCompleted { stats, .. } => {
                assert_eq!(stats.rows_written, 2);
                let bytes = fs::read(&xlsx_path).unwrap();
                assert!(bytes.starts_with(b"PK"), "xlsx is a zip package");
                assert_eq!(stats.bytes_written, bytes.len());
            }
            other => panic!("expected ExportCompleted, got {other:?}"),
        }

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_statements_with_params_binds_through_sqlite_driver() {
        use db_core::driver::ParamValue;

        let dir = std::env::temp_dir().join(format!(
            "invoke-db-rt-params-{}-{}",
            std::process::id(),
            generate_profile_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let profile = ConnectionProfile::new_sqlite(
            "sqlite-p",
            "Params SQLite",
            dir.join("p.sqlite").to_string_lossy().into_owned(),
            false,
        );
        let store = ProfileStore::new(dir.join("profiles.json"));
        let mut rt = AppRuntimeHandle::spawn(Arc::new(InMemoryCredStore::new()), store);
        let text = |s: &str| ParamValue::Text(s.to_string());

        assert!(rt.try_send(RuntimeCommand::ExecuteStatements {
            tab_id: 9,
            profile_id: "sqlite-p".into(),
            config: profile.config.clone(),
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
            statements: vec![
                (1, "CREATE TABLE t (id INTEGER, label TEXT)".into()),
                (
                    2,
                    "INSERT INTO t VALUES (:id, :label), (:id + 1, ':label')".into()
                ),
                (
                    3,
                    "SELECT count(*) FROM t WHERE id = :id AND label IS NOT :nothing".into()
                ),
                (4, "SELECT :missing".into()),
            ],
            params: vec![
                ("id".into(), text("41")),
                ("label".into(), text("x")),
                ("nothing".into(), ParamValue::Null),
            ],
        }));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::TabSessionOpened { tab_id: 9, .. }
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryAffectedRows {
                result_tab_id: 1,
                ..
            }
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QueryAffectedRows {
                result_tab_id: 2,
                affected_rows: 2,
                ..
            }
        ));
        assert!(matches!(
            rt.ev_rx.recv_blocking().unwrap(),
            RuntimeEvent::QuerySchema {
                result_tab_id: 3,
                ..
            }
        ));
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::QueryPage {
                result_tab_id: 3,
                page,
                eof: true,
                ..
            } => {
                assert_eq!(page.row_count, 1);
                let mut cell = String::new();
                page.columns[0].format_cell(0, 64, &mut cell);
                assert_eq!(cell, "1", "`id = :id` matched the INTEGER column");
            }
            other => panic!("expected QueryPage, got {other:?}"),
        }
        match rt.ev_rx.recv_blocking().unwrap() {
            RuntimeEvent::QueryError {
                result_tab_id: 4,
                error,
                ..
            } => assert!(error.contains(":missing"), "{error}"),
            other => panic!("expected QueryError, got {other:?}"),
        }

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
