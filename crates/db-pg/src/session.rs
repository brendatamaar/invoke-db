//! Per-tab PostgreSQL session (`PgSession`) and out-of-band cancel handle (`PgCancelHandle`).
//!
//! Uses a dedicated tokio actor task per `PgSession` owning `tokio_postgres::Client`
//! on its stack so `Transaction::bind` + `Transaction::query_portal` work cleanly
//! with zero `unsafe` lifetimes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use db_core::driver::{
    BoxFuture, CancelHandle, ConnectionConfig, Credentials, DbEngine, DbError, DbSession, Endpoint,
    NamedParam, PageBatch, QuerySchema, SslMode, StatementResult,
};
use db_transport::Transport;
use postgres_types::{ToSql, Type};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_postgres::error::SqlState;
use tokio_postgres::{CancelToken, Client, NoTls, Portal, Transaction};

use crate::decoder::{columns_meta_from_pg, decode_pg_rows, map_pg_error, map_transport_error};
use crate::params::{TextParam, resolve_pg_params};

/// Build a `tokio_postgres::Config` and extract the target [`Endpoint`] from [`ConnectionConfig`] + [`Credentials`].
pub(crate) fn build_pg_config(
    config: &ConnectionConfig,
    creds: &Credentials,
) -> Result<(tokio_postgres::Config, Endpoint), DbError> {
    if config.engine != DbEngine::Postgres {
        return Err(DbError::Unsupported(format!(
            "PgDriver only supports Postgres, got {:?}",
            config.engine
        )));
    }

    let endpoint = config.endpoint.clone().ok_or_else(|| {
        DbError::ConnectionFailed("missing host endpoint for Postgres connection".into())
    })?;
    if endpoint.host.trim().is_empty() || endpoint.port == 0 {
        return Err(DbError::ConnectionFailed(format!(
            "invalid Postgres endpoint: {endpoint}"
        )));
    }

    let pg_ssl = match config.ssl_mode {
        SslMode::Disable => tokio_postgres::config::SslMode::Disable,
        SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            return Err(DbError::Unsupported(format!(
                "PostgreSQL SSL mode {:?} requires a TLS connector which is not yet configured",
                config.ssl_mode
            )));
        }
    };

    let mut pg_cfg = tokio_postgres::Config::new();
    pg_cfg
        .host(&endpoint.host)
        .port(endpoint.port)
        .ssl_mode(pg_ssl)
        .application_name("invoke-db");

    if !config.username.is_empty() {
        pg_cfg.user(&config.username);
    }
    if !config.database.is_empty() {
        pg_cfg.dbname(&config.database);
    }
    if let Some(password) = creds.password.as_deref() {
        pg_cfg.password(password);
    }
    if config.connect_timeout_ms > 0 {
        pg_cfg.connect_timeout(Duration::from_millis(config.connect_timeout_ms));
    }

    Ok((pg_cfg, endpoint))
}

/// Open a raw `tokio_postgres::Client` routed through `transport.open_stream(&endpoint)`.
pub(crate) async fn connect_pg_client(
    transport: &Arc<dyn Transport>,
    config: &ConnectionConfig,
    creds: &Credentials,
) -> Result<(Client, Endpoint), DbError> {
    let (pg_cfg, endpoint) = build_pg_config(config, creds)?;
    let stream = transport
        .open_stream(&endpoint)
        .await
        .map_err(map_transport_error)?;

    let connect_fut = pg_cfg.connect_raw(stream, NoTls);
    let (client, connection) = if config.connect_timeout_ms > 0 {
        tokio::time::timeout(Duration::from_millis(config.connect_timeout_ms), connect_fut)
            .await
            .map_err(|_| DbError::Timeout)?
            .map_err(|e| map_pg_error(&e))?
    } else {
        connect_fut.await.map_err(|e| map_pg_error(&e))?
    };

    tokio::spawn(async move {
        let _ = connection.await;
    });

    if config.read_only {
        client
            .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
            .await
            .map_err(|e| map_pg_error(&e))?;
    }

    Ok((client, endpoint))
}

struct SharedCancelState {
    cancel_requested: AtomicBool,
    in_flight: AtomicBool,
}

impl SharedCancelState {
    fn new() -> Self {
        Self {
            cancel_requested: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
        }
    }
}

struct InFlightGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> InFlightGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self { flag }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Out-of-band PostgreSQL cancellation handle.
///
/// Never queues behind a busy `Client`: sends a PostgreSQL `CancelRequest` over a
/// fresh [`Transport`] stream via `CancelToken::cancel_query_raw` whenever a query
/// or portal fetch is in flight, and flips an atomic flag so paused portals abort
/// immediately on the next operation.
pub struct PgCancelHandle {
    token: CancelToken,
    transport: Arc<dyn Transport>,
    endpoint: Endpoint,
    cancel_state: Arc<SharedCancelState>,
}

impl CancelHandle for PgCancelHandle {
    fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
        Box::pin(async move {
            self.cancel_state
                .cancel_requested
                .store(true, Ordering::SeqCst);

            if self.cancel_state.in_flight.load(Ordering::SeqCst) {
                let stream = self
                    .transport
                    .open_stream(&self.endpoint)
                    .await
                    .map_err(map_transport_error)?;
                self.token
                    .cancel_query_raw(stream, NoTls)
                    .await
                    .map_err(|e| map_pg_error(&e))?;
            }
            Ok(())
        })
    }
}

enum ActorCmd {
    ExecuteQuery {
        sql: String,
        /// Positional text-format bind values (`params[n - 1]` binds `$n`).
        params: Vec<TextParam>,
        initial_page_size: usize,
        reply: oneshot::Sender<Result<StatementResult, DbError>>,
    },
    FetchNextPage {
        page_size: usize,
        reply: oneshot::Sender<Result<PageBatch, DbError>>,
    },
    ReleasePortal {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    BeginTx {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    CommitTx {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    RollbackTx {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Ping {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Close {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
}

/// Isolated per-tab PostgreSQL session implementing [`db_core::DbSession`].
pub struct PgSession {
    cmd_tx: mpsc::Sender<ActorCmd>,
    cancel_handle: Arc<PgCancelHandle>,
    cancel_state: Arc<SharedCancelState>,
    actor_task: Option<JoinHandle<()>>,
}

impl PgSession {
    /// Connect a new per-tab PostgreSQL session routed through `transport`.
    pub async fn connect(
        transport: Arc<dyn Transport>,
        config: &ConnectionConfig,
        creds: &Credentials,
    ) -> Result<Self, DbError> {
        let (client, endpoint) = connect_pg_client(&transport, config, creds).await?;
        let token = client.cancel_token();
        let cancel_state = Arc::new(SharedCancelState::new());
        let cancel_handle = Arc::new(PgCancelHandle {
            token,
            transport,
            endpoint,
            cancel_state: Arc::clone(&cancel_state),
        });

        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let actor_cancel = Arc::clone(&cancel_state);
        let actor_task = tokio::spawn(async move {
            session_actor(client, cmd_rx, actor_cancel).await;
        });

        Ok(Self {
            cmd_tx,
            cancel_handle,
            cancel_state,
            actor_task: Some(actor_task),
        })
    }

    async fn run_execute(
        &self,
        sql: String,
        params: Vec<TextParam>,
        initial_page_size: usize,
    ) -> Result<StatementResult, DbError> {
        self.cancel_state
            .cancel_requested
            .store(false, Ordering::SeqCst);
        let _guard = InFlightGuard::enter(&self.cancel_state.in_flight);
        self.send_cmd(|reply| ActorCmd::ExecuteQuery {
            sql,
            params,
            initial_page_size,
            reply,
        })
        .await
    }

    async fn send_cmd<T>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<T, DbError>>) -> ActorCmd,
    ) -> Result<T, DbError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(make_cmd(tx))
            .await
            .map_err(|_| DbError::ConnectionFailed("PostgreSQL session actor closed".into()))?;
        rx.await
            .map_err(|_| DbError::ConnectionFailed("PostgreSQL session actor terminated".into()))?
    }
}

impl DbSession for PgSession {
    fn engine(&self) -> DbEngine {
        DbEngine::Postgres
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::clone(&self.cancel_handle) as Arc<dyn CancelHandle>
    }

    fn execute_query<'a>(
        &'a mut self,
        sql: &'a str,
        initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        Box::pin(async move {
            self.run_execute(sql.to_string(), Vec::new(), initial_page_size)
                .await
        })
    }

    fn execute_query_with_params<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [NamedParam],
        initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        Box::pin(async move {
            // Missing values are rejected here, before the server is contacted.
            let (sql, values) = match resolve_pg_params(sql, params)? {
                Some(resolved) => resolved,
                None => (sql.to_string(), Vec::new()),
            };
            self.run_execute(sql, values, initial_page_size).await
        })
    }

    fn fetch_next_page<'a>(
        &'a mut self,
        page_size: usize,
    ) -> BoxFuture<'a, Result<PageBatch, DbError>> {
        Box::pin(async move {
            let _guard = InFlightGuard::enter(&self.cancel_state.in_flight);
            self.send_cmd(|reply| ActorCmd::FetchNextPage { page_size, reply })
                .await
        })
    }

    fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move {
            self.send_cmd(|reply| ActorCmd::ReleasePortal { reply })
                .await
        })
    }

    fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.send_cmd(|reply| ActorCmd::BeginTx { reply }).await })
    }

    fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.send_cmd(|reply| ActorCmd::CommitTx { reply }).await })
    }

    fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.send_cmd(|reply| ActorCmd::RollbackTx { reply }).await })
    }

    fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.send_cmd(|reply| ActorCmd::Ping { reply }).await })
    }

    fn close<'a>(mut self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move {
            let res = self.send_cmd(|reply| ActorCmd::Close { reply }).await;
            if let Some(handle) = self.actor_task.take() {
                let _ = handle.await;
            }
            res
        })
    }
}

fn clamp_fetch_limit(page_size: usize) -> (usize, i32) {
    // Postgres wire protocol treats max_rows == 0 as "fetch ALL rows", never 0.
    let clamped = page_size.clamp(1, i32::MAX as usize);
    (clamped, clamped as i32)
}

fn map_err_or_cancel(err: &tokio_postgres::Error, cancel_state: &SharedCancelState) -> DbError {
    if err.code() == Some(&SqlState::QUERY_CANCELED)
        || cancel_state.cancel_requested.load(Ordering::SeqCst)
    {
        DbError::Cancelled
    } else {
        map_pg_error(err)
    }
}

async fn session_actor(
    mut client: Client,
    mut rx: mpsc::Receiver<ActorCmd>,
    cancel_state: Arc<SharedCancelState>,
) {
    let mut pending_cmd: Option<ActorCmd> = None;

    loop {
        let cmd = match pending_cmd.take() {
            Some(c) => c,
            None => match rx.recv().await {
                Some(c) => c,
                None => break,
            },
        };

        match cmd {
            ActorCmd::Close { reply } => {
                let _ = reply.send(Ok(()));
                break;
            }
            ActorCmd::Ping { reply } => {
                let res = client
                    .query_one("SELECT 1", &[])
                    .await
                    .map(|_| ())
                    .map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
            }
            ActorCmd::ReleasePortal { reply } => {
                let _ = reply.send(Ok(()));
            }
            ActorCmd::FetchNextPage { reply, .. } => {
                let _ = reply.send(Err(DbError::Internal(
                    "no active portal to fetch from".into(),
                )));
            }
            ActorCmd::CommitTx { reply } | ActorCmd::RollbackTx { reply } => {
                let _ = reply.send(Err(DbError::QueryError {
                    code: None,
                    message: "no active user transaction".into(),
                }));
            }
            ActorCmd::BeginTx { reply } => match client.transaction().await {
                Ok(tx) => {
                    let _ = reply.send(Ok(()));
                    pending_cmd = run_explicit_tx(tx, &mut rx, &cancel_state).await;
                }
                Err(e) => {
                    let _ = reply.send(Err(map_pg_error(&e)));
                }
            },
            ActorCmd::ExecuteQuery {
                sql,
                params,
                initial_page_size,
                reply,
            } => {
                pending_cmd = run_autocommit_query(
                    &mut client,
                    &sql,
                    &params,
                    initial_page_size,
                    reply,
                    &mut rx,
                    &cancel_state,
                )
                .await;
            }
        }
    }
}

/// Borrow positional text params as the `&[&dyn ToSql]` slice tokio-postgres expects.
fn bind_refs(params: &[TextParam]) -> Vec<&(dyn ToSql + Sync)> {
    params.iter().map(|p| p as &(dyn ToSql + Sync)).collect()
}

async fn run_autocommit_query(
    client: &mut Client,
    sql: &str,
    params: &[TextParam],
    initial_page_size: usize,
    reply: oneshot::Sender<Result<StatementResult, DbError>>,
    rx: &mut mpsc::Receiver<ActorCmd>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<ActorCmd> {
    let stmt = match client.prepare(sql).await {
        Ok(s) => s,
        Err(e) => {
            let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
            return None;
        }
    };

    let binds = bind_refs(params);

    // Non-SELECT statements (0 result columns: INSERT/UPDATE/DELETE/CREATE/DROP)
    // execute directly without forcing BEGIN READ ONLY.
    if stmt.columns().is_empty() {
        let res = client
            .execute(&stmt, &binds)
            .await
            .map(|affected| StatementResult {
                affected_rows: Some(affected),
                schema: None,
                first_page: None,
            })
            .map_err(|e| map_err_or_cancel(&e, cancel_state));
        let _ = reply.send(res);
        return None;
    }

    let col_types: Vec<Type> = stmt.columns().iter().map(|c| c.type_().clone()).collect();
    let col_meta = columns_meta_from_pg(stmt.columns());

    let tx = match client.build_transaction().read_only(true).start().await {
        Ok(tx) => tx,
        Err(e) => {
            let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
            return None;
        }
    };

    let portal = match tx.bind(&stmt, &binds).await {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.rollback().await;
            let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
            return None;
        }
    };

    let (limit_usize, limit_i32) = clamp_fetch_limit(initial_page_size);
    let first_rows = match tx.query_portal(&portal, limit_i32).await {
        Ok(r) => r,
        Err(e) => {
            drop(portal);
            let _ = tx.rollback().await;
            let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
            return None;
        }
    };

    let eof = first_rows.len() < limit_usize;
    let page = decode_pg_rows(&first_rows, &col_types);

    if eof {
        drop(portal);
        let _ = tx.rollback().await;
        let _ = reply.send(Ok(StatementResult {
            affected_rows: None,
            schema: Some(QuerySchema { columns: col_meta }),
            first_page: Some(PageBatch { page, eof: true }),
        }));
        return None;
    }

    let _ = reply.send(Ok(StatementResult {
        affected_rows: None,
        schema: Some(QuerySchema { columns: col_meta }),
        first_page: Some(PageBatch { page, eof: false }),
    }));

    run_readonly_portal(tx, portal, col_types, rx, cancel_state).await
}

/// Holds the internal `BEGIN READ ONLY` transaction + server-side portal alive
/// between `fetch_next_page` calls, auto-rolling back on EOF, cancel, error,
/// `release_portal`, or preemption by another command.
async fn run_readonly_portal(
    tx: Transaction<'_>,
    portal: Portal,
    col_types: Vec<Type>,
    rx: &mut mpsc::Receiver<ActorCmd>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<ActorCmd> {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            ActorCmd::FetchNextPage { page_size, reply } => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    drop(portal);
                    let _ = tx.rollback().await;
                    let _ = reply.send(Err(DbError::Cancelled));
                    return None;
                }

                let (limit_usize, limit_i32) = clamp_fetch_limit(page_size);
                match tx.query_portal(&portal, limit_i32).await {
                    Ok(rows) => {
                        let eof = rows.len() < limit_usize;
                        let page = decode_pg_rows(&rows, &col_types);
                        if eof {
                            drop(portal);
                            let _ = tx.rollback().await;
                            let _ = reply.send(Ok(PageBatch { page, eof: true }));
                            return None;
                        }
                        let _ = reply.send(Ok(PageBatch { page, eof: false }));
                    }
                    Err(e) => {
                        drop(portal);
                        let _ = tx.rollback().await;
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                        return None;
                    }
                }
            }
            ActorCmd::ReleasePortal { reply } => {
                drop(portal);
                let res = tx.rollback().await.map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
                return None;
            }
            ActorCmd::Ping { reply } => {
                let res = tx
                    .query_one("SELECT 1", &[])
                    .await
                    .map(|_| ())
                    .map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
            }
            other => {
                drop(portal);
                let _ = tx.rollback().await;
                return Some(other);
            }
        }
    }

    drop(portal);
    let _ = tx.rollback().await;
    None
}

/// Runs inside an explicit user transaction (`begin_tx` -> `commit_tx` / `rollback_tx`).
///
/// Queries and portals run inside the active user transaction and NEVER
/// auto-rollback on EOF, portal release, or query cancel/error.
async fn run_explicit_tx(
    tx: Transaction<'_>,
    rx: &mut mpsc::Receiver<ActorCmd>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<ActorCmd> {
    let mut active_portal: Option<(Portal, Vec<Type>)> = None;

    while let Some(cmd) = rx.recv().await {
        match cmd {
            ActorCmd::ExecuteQuery {
                sql,
                params,
                initial_page_size,
                reply,
            } => {
                active_portal = None;
                let binds = bind_refs(&params);

                let stmt = match tx.prepare(&sql).await {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                        continue;
                    }
                };

                if stmt.columns().is_empty() {
                    let res = tx
                        .execute(&stmt, &binds)
                        .await
                        .map(|affected| StatementResult {
                            affected_rows: Some(affected),
                            schema: None,
                            first_page: None,
                        })
                        .map_err(|e| map_err_or_cancel(&e, cancel_state));
                    let _ = reply.send(res);
                    continue;
                }

                let col_types: Vec<Type> =
                    stmt.columns().iter().map(|c| c.type_().clone()).collect();
                let col_meta = columns_meta_from_pg(stmt.columns());

                let portal = match tx.bind(&stmt, &binds).await {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                        continue;
                    }
                };

                let (limit_usize, limit_i32) = clamp_fetch_limit(initial_page_size);
                match tx.query_portal(&portal, limit_i32).await {
                    Ok(first_rows) => {
                        let eof = first_rows.len() < limit_usize;
                        let page = decode_pg_rows(&first_rows, &col_types);
                        if !eof {
                            active_portal = Some((portal, col_types));
                        }
                        let _ = reply.send(Ok(StatementResult {
                            affected_rows: None,
                            schema: Some(QuerySchema { columns: col_meta }),
                            first_page: Some(PageBatch { page, eof }),
                        }));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                    }
                }
            }
            ActorCmd::FetchNextPage { page_size, reply } => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    active_portal = None;
                    let _ = reply.send(Err(DbError::Cancelled));
                    continue;
                }

                let Some((portal, col_types)) = active_portal.as_ref() else {
                    let _ = reply.send(Err(DbError::Internal(
                        "no active portal to fetch from".into(),
                    )));
                    continue;
                };

                let (limit_usize, limit_i32) = clamp_fetch_limit(page_size);
                match tx.query_portal(portal, limit_i32).await {
                    Ok(rows) => {
                        let eof = rows.len() < limit_usize;
                        let page = decode_pg_rows(&rows, col_types);
                        if eof {
                            active_portal = None;
                        }
                        let _ = reply.send(Ok(PageBatch { page, eof }));
                    }
                    Err(e) => {
                        active_portal = None;
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                    }
                }
            }
            ActorCmd::ReleasePortal { reply } => {
                active_portal = None;
                let _ = reply.send(Ok(()));
            }
            ActorCmd::BeginTx { reply } => {
                let _ = reply.send(Err(DbError::QueryError {
                    code: None,
                    message: "user transaction already active".into(),
                }));
            }
            ActorCmd::CommitTx { reply } => {
                drop(active_portal);
                let res = tx.commit().await.map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
                return None;
            }
            ActorCmd::RollbackTx { reply } => {
                drop(active_portal);
                let res = tx.rollback().await.map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
                return None;
            }
            ActorCmd::Ping { reply } => {
                let res = tx
                    .query_one("SELECT 1", &[])
                    .await
                    .map(|_| ())
                    .map_err(|e| map_pg_error(&e));
                let _ = reply.send(res);
            }
            ActorCmd::Close { reply } => {
                drop(active_portal);
                let _ = tx.rollback().await;
                return Some(ActorCmd::Close { reply });
            }
        }
    }

    drop(active_portal);
    let _ = tx.rollback().await;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_pg_config_validates_engine_endpoint_and_ssl_mode() {
        let mut cfg = ConnectionConfig {
            engine: DbEngine::Postgres,
            endpoint: Some(Endpoint::new("127.0.0.1", 5432)),
            file_path: None,
            database: "app".into(),
            username: "postgres".into(),
            ssl_mode: SslMode::Prefer,
            connect_timeout_ms: 5_000,
            read_only: false,
        };
        let creds = Credentials::with_password("secret");

        let (pg_cfg, ep) = build_pg_config(&cfg, &creds).unwrap();
        assert_eq!(ep, Endpoint::new("127.0.0.1", 5432));
        assert_eq!(pg_cfg.get_dbname(), Some("app"));
        assert_eq!(pg_cfg.get_user(), Some("postgres"));
        assert_eq!(pg_cfg.get_password(), Some(b"secret".as_slice()));

        cfg.ssl_mode = SslMode::Require;
        assert!(matches!(
            build_pg_config(&cfg, &creds),
            Err(DbError::Unsupported(_))
        ));

        cfg.ssl_mode = SslMode::Disable;
        cfg.engine = DbEngine::MySql;
        assert!(matches!(
            build_pg_config(&cfg, &creds),
            Err(DbError::Unsupported(_))
        ));

        cfg.engine = DbEngine::Postgres;
        cfg.endpoint = None;
        assert!(matches!(
            build_pg_config(&cfg, &creds),
            Err(DbError::ConnectionFailed(_))
        ));
    }

    #[test]
    fn clamp_fetch_limit_never_emits_zero() {
        assert_eq!(clamp_fetch_limit(0), (1, 1));
        assert_eq!(clamp_fetch_limit(100), (100, 100));
        assert_eq!(clamp_fetch_limit(500), (500, 500));
    }
}
