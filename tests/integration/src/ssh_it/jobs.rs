//! Live: import / backup / table export through the app runtime over an SSH
//! tunnel (`Q3` job sessions), for `AlwaysAsk` profiles.
//!
//! The profile points at a host name only the SSH server can reach, so a job
//! that skipped the tunnel would fail. Each job is held on a table lock while
//! the profile is disconnected, which makes "the job is still running" a fact
//! rather than a race. Needs `DATABASE_URL` + `IDB_PG_DUMP` / `MYSQL_URL` +
//! `IDB_MYSQLDUMP`; the SSH server is in-process.

use super::*;

use db_core::driver::{ConnectionConfig, Credentials, DbDriver, DbEngine, DbSession};
use db_core::export::{ExportFormat, ExportOptions};
use invoke_db_app::backup_ui::{
    BackupDialogAction, BackupDialogEffect, BackupDialogState, BackupField, BackupMode,
};
use invoke_db_app::credentials::InMemoryCredStore;
use invoke_db_app::import_ui::{ImportDialogAction, ImportDialogState, ImportEffect, ImportEvent};
use invoke_db_app::profiles::{PasswordPolicy, ProfileStore};
use invoke_db_app::runtime::{AppRuntimeHandle, RuntimeCommand, RuntimeEvent};
use invoke_db_app::ssh_ui::{HostKeyUiRequest, SshProfileSettings, SshSecretPolicy};

const PROFILE: &str = "p-jobs";
/// `.invalid` never resolves (RFC 2606): reachable only through the SSH server.
const TUNNEL_ONLY_HOST: &str = "db.only-via-ssh.invalid";

async fn next_event(rt: &AppRuntimeHandle) -> RuntimeEvent {
    tokio::time::timeout(Duration::from_secs(60), rt.ev_rx.recv())
        .await
        .expect("runtime event timeout")
        .expect("runtime channel closed")
}

fn is_job_end(event: &RuntimeEvent) -> bool {
    matches!(
        event,
        RuntimeEvent::ExportCompleted { .. }
            | RuntimeEvent::ExportFailed { .. }
            | RuntimeEvent::BackupFinished { .. }
            | RuntimeEvent::Import {
                event: ImportEvent::Finished(_),
                ..
            }
    )
}

async fn exec(session: &mut Box<dyn DbSession>, sql: &str) {
    session
        .execute_query(sql, 100)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

struct Fixture {
    label: &'static str,
    rt: AppRuntimeHandle,
    server: TestSshServer,
    /// Direct (not tunneled) connection used to lock the table.
    admin: Box<dyn DbSession>,
    config: ConnectionConfig,
    password: String,
    local: Endpoint,
    table: String,
}

impl Fixture {
    async fn connect_profile(&self) {
        assert!(self.rt.try_send(RuntimeCommand::ConnectProfile {
            profile_id: PROFILE.into(),
            config: self.config.clone(),
            prompt_password: Some(self.password.clone()),
            policy: PasswordPolicy::AlwaysAsk,
        }));
        loop {
            match next_event(&self.rt).await {
                RuntimeEvent::ProfileConnected { .. } => break,
                RuntimeEvent::ProfileConnectFailed { error, .. } => {
                    panic!("[{}] connect: {error}", self.label)
                }
                _ => {}
            }
        }
    }

    async fn lock_table(&mut self) {
        let sql = match self.config.engine {
            DbEngine::Postgres => {
                exec(&mut self.admin, "BEGIN").await;
                format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", self.table)
            }
            _ => format!("LOCK TABLES {} WRITE", self.table),
        };
        exec(&mut self.admin, &sql).await;
    }

    async fn unlock_table(&mut self) {
        let sql = match self.config.engine {
            DbEngine::Postgres => "ROLLBACK",
            _ => "UNLOCK TABLES",
        };
        exec(&mut self.admin, sql).await;
    }

    /// The job just sent is blocked on the lock: ask to close the tunnel and
    /// disconnect, and prove neither tears the tunnel down under the job.
    async fn disconnect_under_job(&self, channels_before: usize) {
        assert!(self.rt.try_send(RuntimeCommand::CloseSshTunnel {
            profile_id: PROFILE.into(),
        }));
        assert!(self.rt.try_send(RuntimeCommand::DisconnectProfile {
            profile_id: PROFILE.into(),
        }));
        loop {
            let event = next_event(&self.rt).await;
            assert!(
                !is_job_end(&event),
                "[{}] job ended while locked: {event:?}",
                self.label
            );
            match event {
                RuntimeEvent::ProfileDisconnected { .. } => break,
                RuntimeEvent::SshTunnelClosed { .. } => {
                    panic!("[{}] tunnel closed under a running job", self.label)
                }
                _ => {}
            }
        }
        wait_until("job opens its own SSH channel", || {
            self.server.channels.load(Ordering::Acquire) > channels_before
        })
        .await;
        assert!(
            TcpStream::connect((self.local.host.as_str(), self.local.port))
                .await
                .is_ok(),
            "[{}] local forward must stay up while a job runs",
            self.label
        );
    }

    fn channels(&self) -> usize {
        self.server.channels.load(Ordering::Acquire)
    }

    fn export_command(&self, schema: &str, path: &std::path::Path) -> RuntimeCommand {
        RuntimeCommand::ExportSchemaTable {
            profile_id: PROFILE.into(),
            config: self.config.clone(),
            // No password here: it must come from the in-memory session secret.
            prompt_password: None,
            policy: PasswordPolicy::AlwaysAsk,
            schema: schema.into(),
            table: self.table.clone(),
            path: path.to_path_buf(),
            options: ExportOptions::for_format(ExportFormat::Csv, self.config.engine),
        }
    }
}

async fn exercise(
    label: &'static str,
    driver: &dyn DbDriver,
    config: ConnectionConfig,
    creds: Credentials,
    schema: String,
) {
    let real = config.endpoint.clone().expect("DB endpoint");
    let target = Endpoint::new(TUNNEL_ONLY_HOST, real.port);
    let server = start_ssh_server_with_alias(
        ServerAuth {
            password: Some(PASSWORD.into()),
            ..Default::default()
        },
        Some((target.clone(), real)),
    )
    .await;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let table = format!("idb_ssh_job_{}", nanos % 1_000_000_000);
    let dir = std::env::temp_dir().join(format!("invoke-db-sshjobs-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();

    let mut admin = driver.open_session(&config, &creds).await.expect("admin");
    exec(
        &mut admin,
        &format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, name VARCHAR(40) NOT NULL)"),
    )
    .await;
    exec(
        &mut admin,
        &format!("INSERT INTO {table} VALUES (1, 'a'), (2, 'b'), (3, 'c')"),
    )
    .await;

    let rt = AppRuntimeHandle::spawn(
        Arc::new(InMemoryCredStore::new()),
        ProfileStore::new(dir.join("profiles.json")),
    );
    assert!(rt.try_send(RuntimeCommand::OpenSshTunnel {
        profile_id: PROFILE.into(),
        profile_name: format!("Jobs {label}"),
        settings: SshProfileSettings {
            tunnel: super::config(vec![server.hop(SshAuthMethod::Password)]),
            secret_policies: vec![SshSecretPolicy::AlwaysAsk],
        },
        target: target.clone(),
    }));
    let local = loop {
        match next_event(&rt).await {
            RuntimeEvent::SshHostKey(HostKeyUiRequest::Prompt(req)) => {
                req.reply.send(HostKeyVerdict::Accept).unwrap();
            }
            RuntimeEvent::SshSecretPrompt(req) => {
                req.reply.send(Some(PASSWORD.into())).unwrap();
            }
            RuntimeEvent::SshTunnelEstablished { local_endpoint, .. } => break local_endpoint,
            other => panic!("[{label}] unexpected event {other:?}"),
        }
    };

    let mut db_config = config.clone();
    db_config.endpoint = Some(target);
    let mut fx = Fixture {
        label,
        rt,
        server,
        admin,
        config: db_config,
        password: creds.password.clone().expect("URL password"),
        local,
        table,
    };

    // ---- Table export (twice: the second starts after the disconnect) ----
    fx.connect_profile().await;
    let first = dir.join("first.csv");
    let second = dir.join("second.csv");
    fx.lock_table().await;
    let before = fx.channels();
    assert!(fx.rt.try_send(fx.export_command(&schema, &first)));
    fx.disconnect_under_job(before).await;
    // Metadata connection is gone; the running job keeps the typed password.
    assert!(fx.rt.try_send(fx.export_command(&schema, &second)));
    fx.unlock_table().await;
    let mut done = 0;
    while done < 2 {
        match next_event(&fx.rt).await {
            RuntimeEvent::ExportCompleted { stats, .. } => {
                assert_eq!(stats.rows_written, 3, "[{label}] exported rows");
                done += 1;
            }
            RuntimeEvent::ExportFailed { error, .. } => panic!("[{label}] export: {error}"),
            _ => {}
        }
    }

    // ---- Import -----------------------------------------------------------
    fx.connect_profile().await;
    assert!(fx.rt.try_send(RuntimeCommand::LoadSchemaTables {
        profile_id: PROFILE.into(),
        schema: schema.clone(),
    }));
    let info = loop {
        match next_event(&fx.rt).await {
            RuntimeEvent::TablesLoaded { tables, .. } => {
                if let Some(t) = tables.into_iter().find(|t| t.name == fx.table) {
                    break t;
                }
            }
            RuntimeEvent::MetadataError { error, .. } => panic!("[{label}] {error}"),
            _ => {}
        }
    };
    let csv = dir.join("in.csv");
    std::fs::write(&csv, "id,name\n4,from-import-d\n5,from-import-e\n").unwrap();
    let mut dialog = ImportDialogState::for_table(label, fx.config.engine, &info);
    dialog.path = csv.to_string_lossy().into_owned();
    let ImportEffect::LoadPreview(request) = dialog.apply(ImportDialogAction::LoadPreview) else {
        panic!("preview request expected");
    };
    assert!(fx.rt.try_send(RuntimeCommand::PreviewImport { request }));
    loop {
        if let RuntimeEvent::ImportPreviewLoaded { result, .. } = next_event(&fx.rt).await {
            dialog.apply_preview(result);
            break;
        }
    }
    let ImportEffect::Start(job) = dialog.apply(ImportDialogAction::Start) else {
        panic!("start expected: {:?}", dialog.error);
    };
    fx.lock_table().await;
    let before = fx.channels();
    assert!(fx.rt.try_send(RuntimeCommand::RunImport {
        profile_id: PROFILE.into(),
        config: fx.config.clone(),
        prompt_password: None,
        policy: PasswordPolicy::AlwaysAsk,
        job: *job,
    }));
    fx.disconnect_under_job(before).await;
    fx.unlock_table().await;
    loop {
        if let RuntimeEvent::Import { event, .. } = next_event(&fx.rt).await {
            let finished = matches!(event, ImportEvent::Finished(_));
            dialog.apply_event(event);
            if finished {
                break;
            }
        }
    }
    let report = dialog.report().expect("report");
    assert!(report.committed(), "[{label}] {report:?}");
    assert_eq!(report.rows_inserted, 2, "[{label}]");

    // ---- Backup (real client tool through the forward) --------------------
    fx.connect_profile().await;
    let dump = dir.join("dump.sql");
    let mut backup = BackupDialogState::new(
        label,
        &fx.config,
        BackupMode::Backup,
        std::time::SystemTime::now(),
    );
    backup.set_field(BackupField::OutputPath, dump.to_string_lossy());
    let included = match fx.config.engine {
        DbEngine::Postgres => format!("{schema}.{}", fx.table),
        _ => fx.table.clone(),
    };
    backup.set_field(BackupField::IncludeTables, included);
    let mut effect = backup.initial_effect();
    if effect.is_none() {
        effect = backup.handle_action(BackupDialogAction::DetectTool);
    }
    let Some(BackupDialogEffect::DetectTool {
        kind,
        explicit,
        server_version,
    }) = effect
    else {
        panic!("[{label}] tool detection expected");
    };
    assert!(fx.rt.try_send(RuntimeCommand::BackupDetectTool {
        kind,
        explicit,
        server_version,
    }));
    loop {
        if let RuntimeEvent::BackupToolDetected { kind, result } = next_event(&fx.rt).await {
            backup.apply_tool_detected(kind, result);
            break;
        }
    }
    assert_eq!(
        backup.handle_action(BackupDialogAction::Start),
        Some(BackupDialogEffect::Start),
        "[{label}] {:?}",
        backup.error
    );
    let spec = backup
        .prepare_run(&fx.config, &Credentials::default())
        .expect("run spec");
    fx.lock_table().await;
    let before = fx.channels();
    assert!(fx.rt.try_send(RuntimeCommand::RunBackup {
        profile_id: PROFILE.into(),
        config: fx.config.clone(),
        prompt_password: None,
        policy: PasswordPolicy::AlwaysAsk,
        spec,
        cancel: db_core::backup::CancelToken::new(),
    }));
    fx.disconnect_under_job(before).await;
    fx.unlock_table().await;
    let report = loop {
        if let RuntimeEvent::BackupFinished { result, .. } = next_event(&fx.rt).await {
            break result.expect("backup ran");
        }
    };
    assert_eq!(
        report.outcome,
        db_core::backup::BackupOutcome::Succeeded,
        "[{label}] {:?}",
        report.log
    );
    let text = std::fs::read_to_string(&dump).unwrap();
    assert!(
        text.contains("from-import-e"),
        "[{label}] dump has the rows"
    );

    // ---- With no job left, the tunnel can be closed -----------------------
    assert!(fx.rt.try_send(RuntimeCommand::CloseSshTunnel {
        profile_id: PROFILE.into(),
    }));
    loop {
        if let RuntimeEvent::SshTunnelClosed { .. } = next_event(&fx.rt).await {
            break;
        }
    }
    assert!(
        TcpStream::connect((fx.local.host.as_str(), fx.local.port))
            .await
            .is_err(),
        "[{label}] local forward must stop"
    );

    exec(&mut fx.admin, &format!("DROP TABLE {}", fx.table)).await;
    fx.rt.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::test]
async fn pg_jobs_keep_the_ssh_tunnel_and_typed_password() {
    let (Some(url), Some(_)) = (env("DATABASE_URL"), env("IDB_PG_DUMP")) else {
        eprintln!("[integration::ssh_it] skipping pg jobs: DATABASE_URL / IDB_PG_DUMP not set");
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).unwrap();
    let driver = db_pg::PgDriver::new();
    exercise("pg", &driver, config, creds, "public".into()).await;
}

#[tokio::test]
async fn mysql_jobs_keep_the_ssh_tunnel_and_typed_password() {
    let (Some(url), Some(_)) = (env("MYSQL_URL"), env("IDB_MYSQLDUMP")) else {
        eprintln!("[integration::ssh_it] skipping mysql jobs: MYSQL_URL / IDB_MYSQLDUMP not set");
        return;
    };
    let (config, creds) = db_mysql::connection_config_from_url(&url).unwrap();
    let driver = db_mysql::MysqlDriver::new();
    let schema = config.database.clone();
    exercise("mysql", &driver, config, creds, schema).await;
}
