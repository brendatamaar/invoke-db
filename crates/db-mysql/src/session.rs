//! Per-tab MySQL session (`MysqlSession`) and out-of-band cancel handle (`MysqlCancelHandle`).
//!
//! Uses a dedicated tokio actor task per `MysqlSession` owning a `mysql_async::Conn`
//! on its stack so streaming [`mysql_async::QueryResult`] / [`mysql_async::ResultSetStream`]
//! borrows work cleanly with zero `unsafe` lifetimes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use db_core::driver::{
    BoxFuture, CancelHandle, ConnectionConfig, Credentials, DbEngine, DbError, DbSession,
    NamedParam, PageBatch, QuerySchema, SslMode, StatementResult,
};
use futures_util::StreamExt;
use mysql_async::prelude::{Protocol, Queryable};
use mysql_async::{
    Column, Conn, Error as MysqlError, Opts, OptsBuilder, Params, QueryResult, ResultSetStream,
    Row, Value,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::decoder::{
    ER_NO_SUCH_THREAD, ER_QUERY_INTERRUPTED, columns_meta_from_mysql, decode_mysql_rows,
    map_mysql_error,
};
use crate::params::resolve_mysql_params;

/// Maximum rows drained synchronously on portal release before issuing an out-of-band
/// `KILL QUERY` to abort a large remaining result stream quickly.
const FAST_DRAIN_ROW_BUDGET: usize = 64;

/// Build [`mysql_async::Opts`] from [`ConnectionConfig`] and [`Credentials`].
pub(crate) fn build_mysql_opts(
    config: &ConnectionConfig,
    creds: &Credentials,
) -> Result<Opts, DbError> {
    if config.engine != DbEngine::MySql {
        return Err(DbError::Unsupported(format!(
            "MysqlDriver only supports MySQL, got {:?}",
            config.engine
        )));
    }

    let endpoint = config.endpoint.clone().ok_or_else(|| {
        DbError::ConnectionFailed("missing host endpoint for MySQL connection".into())
    })?;
    if endpoint.host.trim().is_empty() || endpoint.port == 0 {
        return Err(DbError::ConnectionFailed(format!(
            "invalid MySQL endpoint: {endpoint}"
        )));
    }

    match config.ssl_mode {
        SslMode::Disable | SslMode::Prefer => {}
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            return Err(DbError::Unsupported(format!(
                "MySQL SSL mode {:?} requires a TLS backend which is not yet configured",
                config.ssl_mode
            )));
        }
    }

    let mut builder = OptsBuilder::default()
        .ip_or_hostname(endpoint.host)
        .tcp_port(endpoint.port)
        // Always honor the explicit TCP endpoint rather than silently falling back to a Unix socket.
        .prefer_socket(false)
        .tcp_nodelay(true)
        .connect_attribute("program_name", "invoke-db");

    if !config.username.is_empty() {
        builder = builder.user(Some(config.username.clone()));
    }
    if let Some(password) = creds.password.as_ref() {
        builder = builder.pass(Some(password.clone()));
    }
    if !config.database.is_empty() {
        builder = builder.db_name(Some(config.database.clone()));
    }

    Ok(Opts::from(builder))
}

/// Connect a raw `mysql_async::Conn`, honoring `connect_timeout_ms` and `read_only`.
pub(crate) async fn connect_mysql_conn(
    config: &ConnectionConfig,
    creds: &Credentials,
) -> Result<(Conn, Opts), DbError> {
    let opts = build_mysql_opts(config, creds)?;
    let mut conn = open_conn_with_timeout(opts.clone(), config.connect_timeout_ms).await?;

    if config.read_only {
        conn.query_drop("SET SESSION TRANSACTION READ ONLY")
            .await
            .map_err(|e| map_mysql_error(&e))?;
    }

    Ok((conn, opts))
}

async fn open_conn_with_timeout(opts: Opts, connect_timeout_ms: u64) -> Result<Conn, DbError> {
    let connect_fut = Conn::new(opts);
    if connect_timeout_ms > 0 {
        tokio::time::timeout(Duration::from_millis(connect_timeout_ms), connect_fut)
            .await
            .map_err(|_| DbError::Timeout)?
            .map_err(|e| map_mysql_error(&e))
    } else {
        connect_fut.await.map_err(|e| map_mysql_error(&e))
    }
}

/// Execute `KILL QUERY <conn_id>` on a short-lived out-of-band control connection.
async fn kill_query_oob(opts: &Opts, conn_id: u32, connect_timeout_ms: u64) -> Result<(), DbError> {
    let mut control = open_conn_with_timeout(opts.clone(), connect_timeout_ms).await?;
    let sql = format!("KILL QUERY {conn_id}");
    let res = match control.query_drop(sql).await {
        Ok(()) => Ok(()),
        // Thread already closed/finished; treat as harmless no-op.
        Err(MysqlError::Server(ref s)) if s.code == ER_NO_SUCH_THREAD => Ok(()),
        Err(e) => Err(map_mysql_error(&e)),
    };
    let _ = control.disconnect().await;
    res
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

/// Out-of-band MySQL cancellation handle backed by `KILL QUERY <connection_id>`.
///
/// Opens a short-lived control connection with the same [`Opts`] so cancellation
/// never queues behind the busy session connection.
pub struct MysqlCancelHandle {
    conn_id: u32,
    opts: Opts,
    connect_timeout_ms: u64,
    cancel_state: Arc<SharedCancelState>,
}

impl MysqlCancelHandle {
    /// Returns the server thread/connection ID (`CONNECTION_ID()`) targeted by `KILL QUERY`.
    pub fn connection_id(&self) -> u32 {
        self.conn_id
    }
}

impl CancelHandle for MysqlCancelHandle {
    fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
        Box::pin(async move {
            self.cancel_state
                .cancel_requested
                .store(true, Ordering::SeqCst);

            if self.cancel_state.in_flight.load(Ordering::SeqCst) {
                kill_query_oob(&self.opts, self.conn_id, self.connect_timeout_ms).await?;
            }
            Ok(())
        })
    }
}

enum ActorCmd {
    ExecuteQuery {
        sql: String,
        /// `Some(values)`: run as a prepared statement (binary protocol) binding
        /// `values[i]` to the `i`-th `?`; `None`: plain text-protocol query.
        params: Option<Vec<Value>>,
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

/// Isolated per-tab MySQL session implementing [`db_core::DbSession`].
pub struct MysqlSession {
    cmd_tx: mpsc::Sender<ActorCmd>,
    cancel_handle: Arc<MysqlCancelHandle>,
    cancel_state: Arc<SharedCancelState>,
    actor_task: Option<JoinHandle<()>>,
}

impl MysqlSession {
    /// Connect a new per-tab MySQL session and start its dedicated actor task.
    pub async fn connect(config: &ConnectionConfig, creds: &Credentials) -> Result<Self, DbError> {
        let (conn, opts) = connect_mysql_conn(config, creds).await?;
        let conn_id = conn.id();
        let cancel_state = Arc::new(SharedCancelState::new());
        let cancel_handle = Arc::new(MysqlCancelHandle {
            conn_id,
            opts: opts.clone(),
            connect_timeout_ms: config.connect_timeout_ms,
            cancel_state: Arc::clone(&cancel_state),
        });

        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let actor_cancel = Arc::clone(&cancel_state);
        let connect_timeout_ms = config.connect_timeout_ms;
        let actor_task = tokio::spawn(async move {
            session_actor(conn, opts, conn_id, connect_timeout_ms, cmd_rx, actor_cancel).await;
        });

        Ok(Self {
            cmd_tx,
            cancel_handle,
            cancel_state,
            actor_task: Some(actor_task),
        })
    }

    /// Returns the server thread/connection ID captured on connect.
    pub fn connection_id(&self) -> u32 {
        self.cancel_handle.connection_id()
    }

    async fn run_execute(
        &self,
        sql: String,
        params: Option<Vec<Value>>,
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
            .map_err(|_| DbError::ConnectionFailed("MySQL session actor closed".into()))?;
        rx.await
            .map_err(|_| DbError::ConnectionFailed("MySQL session actor terminated".into()))?
    }
}

impl DbSession for MysqlSession {
    fn engine(&self) -> DbEngine {
        DbEngine::MySql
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
            self.run_execute(sql.to_string(), None, initial_page_size)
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
            let (sql, values) = match resolve_mysql_params(sql, params)? {
                Some((sql, values)) => (sql, Some(values)),
                None => (sql.to_string(), None),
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

fn clamp_fetch_limit(page_size: usize) -> usize {
    page_size.max(1)
}

fn map_err_or_cancel(err: &MysqlError, cancel_state: &SharedCancelState) -> DbError {
    if matches!(err, MysqlError::Server(s) if s.code == ER_QUERY_INTERRUPTED)
        || cancel_state.cancel_requested.load(Ordering::SeqCst)
    {
        DbError::Cancelled
    } else {
        map_mysql_error(err)
    }
}

async fn session_actor(
    mut conn: Conn,
    opts: Opts,
    conn_id: u32,
    connect_timeout_ms: u64,
    mut rx: mpsc::Receiver<ActorCmd>,
    cancel_state: Arc<SharedCancelState>,
) {
    let mut in_tx = false;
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
                if in_tx {
                    let _ = conn.query_drop("ROLLBACK").await;
                }
                let res = conn.disconnect().await.map_err(|e| map_mysql_error(&e));
                let _ = reply.send(res);
                return;
            }
            ActorCmd::Ping { reply } => {
                let res = conn.ping().await.map_err(|e| map_mysql_error(&e));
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
            ActorCmd::BeginTx { reply } => {
                if in_tx {
                    let _ = reply.send(Err(DbError::QueryError {
                        code: None,
                        message: "user transaction already active".into(),
                    }));
                } else {
                    match conn.query_drop("START TRANSACTION").await {
                        Ok(()) => {
                            in_tx = true;
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(map_mysql_error(&e)));
                        }
                    }
                }
            }
            ActorCmd::CommitTx { reply } => {
                if !in_tx {
                    let _ = reply.send(Err(DbError::QueryError {
                        code: None,
                        message: "no active user transaction".into(),
                    }));
                } else {
                    let res = conn
                        .query_drop("COMMIT")
                        .await
                        .map_err(|e| map_mysql_error(&e));
                    if res.is_ok() {
                        in_tx = false;
                    }
                    let _ = reply.send(res);
                }
            }
            ActorCmd::RollbackTx { reply } => {
                if !in_tx {
                    let _ = reply.send(Err(DbError::QueryError {
                        code: None,
                        message: "no active user transaction".into(),
                    }));
                } else {
                    let res = conn
                        .query_drop("ROLLBACK")
                        .await
                        .map_err(|e| map_mysql_error(&e));
                    if res.is_ok() {
                        in_tx = false;
                    }
                    let _ = reply.send(res);
                }
            }
            ActorCmd::ExecuteQuery {
                sql,
                params,
                initial_page_size,
                reply,
            } => {
                pending_cmd = run_query(
                    &mut conn,
                    &sql,
                    params,
                    initial_page_size,
                    reply,
                    &mut rx,
                    &cancel_state,
                    &opts,
                    conn_id,
                    connect_timeout_ms,
                )
                .await;
            }
        }
    }

    if in_tx {
        let _ = conn.query_drop("ROLLBACK").await;
    }
    let _ = conn.disconnect().await;
}

#[allow(clippy::too_many_arguments)]
async fn run_query(
    conn: &mut Conn,
    sql: &str,
    params: Option<Vec<Value>>,
    initial_page_size: usize,
    reply: oneshot::Sender<Result<StatementResult, DbError>>,
    rx: &mut mpsc::Receiver<ActorCmd>,
    cancel_state: &Arc<SharedCancelState>,
    opts: &Opts,
    conn_id: u32,
    connect_timeout_ms: u64,
) -> Option<ActorCmd> {
    let ctx = StreamCtx {
        rx,
        cancel_state,
        opts,
        conn_id,
        connect_timeout_ms,
    };
    match params {
        // Plain query: text protocol (accepts every statement type).
        None => match conn.query_iter(sql).await {
            Ok(result) => drive_result(result, initial_page_size, reply, ctx).await,
            Err(e) => {
                let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                None
            }
        },
        // `:name` parameters rewritten to `?`: server-side prepared statement.
        Some(values) => match conn.exec_iter(sql, Params::Positional(values)).await {
            Ok(result) => drive_result(result, initial_page_size, reply, ctx).await,
            Err(e) => {
                let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                None
            }
        },
    }
}

/// Per-query actor context shared by both protocol paths of [`run_query`].
struct StreamCtx<'c> {
    rx: &'c mut mpsc::Receiver<ActorCmd>,
    cancel_state: &'c Arc<SharedCancelState>,
    opts: &'c Opts,
    conn_id: u32,
    connect_timeout_ms: u64,
}

/// Streams a text- or binary-protocol [`QueryResult`] page by page, exactly
/// like the original text-only path (`100 -> 500` pages, cancel, release).
async fn drive_result<P: Protocol + Unpin>(
    mut result: QueryResult<'_, '_, P>,
    initial_page_size: usize,
    reply: oneshot::Sender<Result<StatementResult, DbError>>,
    ctx: StreamCtx<'_>,
) -> Option<ActorCmd> {
    let StreamCtx {
        rx,
        cancel_state,
        opts,
        conn_id,
        connect_timeout_ms,
    } = ctx;

    // Non-row-returning statements (0 columns: INSERT/UPDATE/DELETE/CREATE/DROP/SET).
    if result.columns_ref().is_empty() {
        let affected = result.affected_rows();
        let drop_res = result.drop_result().await;
        if cancel_state.cancel_requested.load(Ordering::SeqCst) {
            let _ = reply.send(Err(DbError::Cancelled));
            return None;
        }
        match drop_res {
            Ok(()) => {
                let _ = reply.send(Ok(StatementResult {
                    affected_rows: Some(affected),
                    schema: None,
                    first_page: None,
                }));
            }
            Err(e) => {
                let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
            }
        }
        return None;
    }

    let columns: Arc<[Column]> = result.columns().unwrap_or_else(|| Arc::from([]));
    let col_meta = columns_meta_from_mysql(&columns);

    let exit = {
        match result.stream::<Row>().await {
            Ok(Some(mut stream)) => {
                let limit = clamp_fetch_limit(initial_page_size);
                match pull_chunk(&mut stream, limit).await {
                    Ok((first_rows, eof)) => {
                        if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                            let hit_eof = eof || fast_drain_stream(&mut stream).await;
                            StreamExit::CancelledInitial { hit_eof, reply }
                        } else {
                            let page = decode_mysql_rows(&first_rows, &columns);
                            let _ = reply.send(Ok(StatementResult {
                                affected_rows: None,
                                schema: Some(QuerySchema { columns: col_meta }),
                                first_page: Some(PageBatch { page, eof }),
                            }));
                            if eof {
                                StreamExit::Done
                            } else {
                                drive_stream_loop(&mut stream, &columns, rx, cancel_state).await
                            }
                        }
                    }
                    Err(e) => {
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                        StreamExit::Done
                    }
                }
            }
            Ok(None) => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    let _ = reply.send(Err(DbError::Cancelled));
                } else {
                    let page = decode_mysql_rows(&[], &columns);
                    let _ = reply.send(Ok(StatementResult {
                        affected_rows: None,
                        schema: Some(QuerySchema { columns: col_meta }),
                        first_page: Some(PageBatch { page, eof: true }),
                    }));
                }
                StreamExit::Done
            }
            Err(e) => {
                let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                StreamExit::Done
            }
        }
    };

    // `stream` has been dropped; `result` is unborrowed and ready for clean teardown.
    match exit {
        StreamExit::Done => {
            let _ = result.drop_result().await;
            None
        }
        StreamExit::Release { hit_eof, reply } => {
            let res =
                finish_abandon_result(result, hit_eof, opts, conn_id, connect_timeout_ms).await;
            let _ = reply.send(res);
            None
        }
        StreamExit::Cancelled { hit_eof, reply } => {
            let _ = finish_abandon_result(result, hit_eof, opts, conn_id, connect_timeout_ms).await;
            let _ = reply.send(Err(DbError::Cancelled));
            None
        }
        StreamExit::CancelledInitial { hit_eof, reply } => {
            let _ = finish_abandon_result(result, hit_eof, opts, conn_id, connect_timeout_ms).await;
            let _ = reply.send(Err(DbError::Cancelled));
            None
        }
        StreamExit::Preempted { hit_eof, cmd } => {
            let _ = finish_abandon_result(result, hit_eof, opts, conn_id, connect_timeout_ms).await;
            cmd
        }
    }
}

enum StreamExit {
    /// Stream finished naturally or encountered an error (already replied).
    Done,
    /// Caller sent `ReleasePortal`; finish draining/killing `result` and reply.
    Release {
        hit_eof: bool,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    /// Query was cancelled while streaming a subsequent page.
    Cancelled {
        hit_eof: bool,
        reply: oneshot::Sender<Result<PageBatch, DbError>>,
    },
    /// Query was cancelled during the initial page fetch.
    CancelledInitial {
        hit_eof: bool,
        reply: oneshot::Sender<Result<StatementResult, DbError>>,
    },
    /// Another command arrived while paused; drain/kill `result` and return it to the actor.
    Preempted {
        hit_eof: bool,
        cmd: Option<ActorCmd>,
    },
}

async fn pull_chunk<'r, 'a, 't, P: Protocol + Unpin>(
    stream: &mut ResultSetStream<'r, 'a, 't, Row, P>,
    limit: usize,
) -> Result<(Vec<Row>, bool), MysqlError> {
    let mut rows = Vec::with_capacity(limit.min(1024));
    while rows.len() < limit {
        match stream.next().await {
            Some(Ok(row)) => rows.push(row),
            Some(Err(e)) => return Err(e),
            None => return Ok((rows, true)),
        }
    }
    Ok((rows, false))
}

/// Drain up to `FAST_DRAIN_ROW_BUDGET` remaining rows so small streams finish
/// without opening a control connection. Returns `true` if EOF/interruption was reached.
async fn fast_drain_stream<'r, 'a, 't, P: Protocol + Unpin>(
    stream: &mut ResultSetStream<'r, 'a, 't, Row, P>,
) -> bool {
    for _ in 0..FAST_DRAIN_ROW_BUDGET {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return true,
        }
    }
    false
}

/// Finish tearing down an abandoned [`QueryResult`] after its [`ResultSetStream`] is dropped.
///
/// If rows remain beyond [`FAST_DRAIN_ROW_BUDGET`], runs `drop_result()` concurrently with
/// an out-of-band `KILL QUERY` so multi-million-row streams abort rapidly without deadlocking
/// or racing with subsequent queries.
async fn finish_abandon_result<'a, 't, P: Protocol + Unpin>(
    result: QueryResult<'a, 't, P>,
    hit_eof: bool,
    opts: &Opts,
    conn_id: u32,
    connect_timeout_ms: u64,
) -> Result<(), DbError> {
    if hit_eof {
        return match result.drop_result().await {
            Ok(()) => Ok(()),
            Err(MysqlError::Server(s)) if s.code == ER_QUERY_INTERRUPTED => Ok(()),
            Err(e) => Err(map_mysql_error(&e)),
        };
    }

    let (drain_res, _kill_res) = tokio::join!(
        result.drop_result(),
        kill_query_oob(opts, conn_id, connect_timeout_ms)
    );
    match drain_res {
        Ok(()) => Ok(()),
        Err(MysqlError::Server(s)) if s.code == ER_QUERY_INTERRUPTED => Ok(()),
        Err(e) => Err(map_mysql_error(&e)),
    }
}

async fn drive_stream_loop<'r, 'a, 't, P: Protocol + Unpin>(
    stream: &mut ResultSetStream<'r, 'a, 't, Row, P>,
    columns: &[Column],
    rx: &mut mpsc::Receiver<ActorCmd>,
    cancel_state: &Arc<SharedCancelState>,
) -> StreamExit {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            ActorCmd::FetchNextPage { page_size, reply } => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    let hit_eof = fast_drain_stream(stream).await;
                    return StreamExit::Cancelled { hit_eof, reply };
                }

                let limit = clamp_fetch_limit(page_size);
                match pull_chunk(stream, limit).await {
                    Ok((rows, eof)) => {
                        if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                            let hit_eof = eof || fast_drain_stream(stream).await;
                            return StreamExit::Cancelled { hit_eof, reply };
                        }
                        let page = decode_mysql_rows(&rows, columns);
                        let _ = reply.send(Ok(PageBatch { page, eof }));
                        if eof {
                            return StreamExit::Done;
                        }
                    }
                    Err(e) => {
                        let _ = reply.send(Err(map_err_or_cancel(&e, cancel_state)));
                        return StreamExit::Done;
                    }
                }
            }
            ActorCmd::ReleasePortal { reply } => {
                let hit_eof = fast_drain_stream(stream).await;
                return StreamExit::Release { hit_eof, reply };
            }
            ActorCmd::Ping { reply } => {
                // MySQL wire protocol cannot interleave COM_PING on a connection while a
                // result set stream is open; acknowledge liveness without destroying the portal.
                let _ = reply.send(Ok(()));
            }
            other => {
                let hit_eof = fast_drain_stream(stream).await;
                return StreamExit::Preempted {
                    hit_eof,
                    cmd: Some(other),
                };
            }
        }
    }

    let hit_eof = fast_drain_stream(stream).await;
    StreamExit::Preempted { hit_eof, cmd: None }
}

#[cfg(test)]
mod tests {
    use db_core::driver::Endpoint;

    use super::*;

    #[test]
    fn build_mysql_opts_validates_engine_endpoint_and_ssl_mode() {
        let mut cfg = ConnectionConfig {
            engine: DbEngine::MySql,
            endpoint: Some(Endpoint::new("127.0.0.1", 3306)),
            file_path: None,
            database: "shop".into(),
            username: "root".into(),
            ssl_mode: SslMode::Prefer,
            connect_timeout_ms: 5_000,
            read_only: false,
        };
        let creds = Credentials::with_password("secret");

        let opts = build_mysql_opts(&cfg, &creds).unwrap();
        assert_eq!(opts.ip_or_hostname(), "127.0.0.1");
        assert_eq!(opts.tcp_port(), 3306);
        assert_eq!(opts.user(), Some("root"));
        assert_eq!(opts.pass(), Some("secret"));
        assert_eq!(opts.db_name(), Some("shop"));
        assert!(!opts.prefer_socket());

        cfg.ssl_mode = SslMode::Require;
        assert!(matches!(
            build_mysql_opts(&cfg, &creds),
            Err(DbError::Unsupported(_))
        ));

        cfg.ssl_mode = SslMode::Disable;
        cfg.engine = DbEngine::Postgres;
        assert!(matches!(
            build_mysql_opts(&cfg, &creds),
            Err(DbError::Unsupported(_))
        ));

        cfg.engine = DbEngine::MySql;
        cfg.endpoint = None;
        assert!(matches!(
            build_mysql_opts(&cfg, &creds),
            Err(DbError::ConnectionFailed(_))
        ));
    }

    #[test]
    fn clamp_fetch_limit_never_returns_zero() {
        assert_eq!(clamp_fetch_limit(0), 1);
        assert_eq!(clamp_fetch_limit(100), 100);
        assert_eq!(clamp_fetch_limit(500), 500);
    }
}
