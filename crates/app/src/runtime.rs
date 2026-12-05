//! Single-channel runtime bridge (`tokio <-> async_channel <-> GPUI`).
//!
//! All disk I/O (profiles JSON), Credential Manager calls, and Postgres network
//! I/O execute on a dedicated OS thread (`"invoke-db-tokio"`) running a
//! single-threaded Tokio runtime. The GPUI main thread only ever sends commands
//! via non-blocking [`AppRuntimeHandle::try_send`] and receives coalesced events
//! via `ev_rx.recv().await`.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use async_channel::{Receiver, Sender};
use db_core::driver::{ConnectionConfig, Credentials, DbDriver, MetadataSession};
use db_core::schema::{DatabaseInfo, ObjectKind, SchemaInfo, TableInfo};
use db_pg::PgDriver;

use crate::credentials::CredentialStore;
use crate::profiles::{ConnectionProfile, PasswordPolicy, ProfileStore};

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
}

/// Handle held by the GPUI main thread to communicate with the background Tokio runtime.
pub struct AppRuntimeHandle {
    pub cmd_tx: Sender<RuntimeCommand>,
    pub ev_rx: Receiver<RuntimeEvent>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AppRuntimeHandle {
    /// Spawn the background Tokio thread backed by [`PgDriver`].
    pub fn spawn(cred_store: Arc<dyn CredentialStore>, profile_store: ProfileStore) -> Self {
        Self::spawn_with_driver(cred_store, profile_store, Arc::new(PgDriver::new()))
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
    let mut metadata_sessions: HashMap<String, Box<dyn MetadataSession>> = HashMap::new();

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
                if !emit(&ev_tx, RuntimeEvent::ProfileDisconnected { profile_id }).await {
                    break;
                }
            }
            RuntimeCommand::Shutdown => {
                metadata_sessions.clear();
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use db_core::driver::{BoxFuture, DbEngine, DbError, DbSession, SslMode};
    use db_core::schema::{ColumnInfo, TablePrivileges};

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
            _creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn DbSession>, DbError>> {
            Box::pin(async { Err(DbError::Unsupported("not used".into())) })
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
}
