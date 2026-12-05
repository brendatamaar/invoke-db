//! Dedicated blocking-thread SQLite session with streaming `step` pagination,
//! explicit transactions, and out-of-band `InterruptHandle` cancellation.

use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use db_core::driver::{
    BoxFuture, CancelHandle, ConnectionConfig, DbEngine, DbError, DbSession, NamedParam, PageBatch,
    QuerySchema, StatementResult,
};
use db_core::storage::ResultPage;
use rusqlite::{Connection, InterruptHandle, Rows, params_from_iter};
use tokio::sync::oneshot;

use crate::decoder::{PageBuilder, columns_from_statement, map_sqlite_error};
use crate::open_connection;
use crate::params::resolve_sqlite_params;

/// Out-of-band SQLite query cancellation handle backed by `rusqlite::InterruptHandle`.
#[derive(Clone)]
pub struct SqliteCancelHandle {
    handle: Arc<InterruptHandle>,
}

impl SqliteCancelHandle {
    pub fn new(handle: InterruptHandle) -> Self {
        Self {
            handle: Arc::new(handle),
        }
    }
}

impl CancelHandle for SqliteCancelHandle {
    fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
        Box::pin(async move {
            self.handle.interrupt();
            Ok(())
        })
    }
}

enum SessionCmd {
    Execute {
        sql: String,
        /// Positional bind values for `?` placeholders (`None` = SQL NULL).
        params: Vec<Option<String>>,
        initial_page_size: usize,
        reply: oneshot::Sender<Result<StatementResult, DbError>>,
    },
    FetchNext {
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

/// Per-tab SQLite session running `rusqlite` on a dedicated blocking OS thread.
pub struct SqliteSession {
    cmd_tx: mpsc::Sender<SessionCmd>,
    cancel: Arc<SqliteCancelHandle>,
    worker: Option<JoinHandle<()>>,
}

impl SqliteSession {
    /// Open a new SQLite session on a dedicated blocking OS thread without
    /// blocking Tokio's async executor.
    pub async fn connect(config: &ConnectionConfig) -> Result<Self, DbError> {
        let cfg = config.clone();
        let (open_tx, open_rx) = oneshot::channel::<Result<InterruptHandle, DbError>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCmd>();

        let worker = thread::Builder::new()
            .name("invoke-db-sqlite-session".to_string())
            .spawn(move || {
                let (conn, effective_read_only) = match open_connection(&cfg) {
                    Ok(opened) => opened,
                    Err(err) => {
                        let _ = open_tx.send(Err(err));
                        return;
                    }
                };
                let interrupt = conn.get_interrupt_handle();
                if open_tx.send(Ok(interrupt)).is_err() {
                    return;
                }
                worker_loop(conn, effective_read_only, cmd_rx);
            })
            .map_err(|e| DbError::Internal(format!("failed to spawn SQLite worker thread: {e}")))?;

        let interrupt = open_rx
            .await
            .map_err(|_| DbError::ConnectionFailed("SQLite worker exited during connect".into()))??;

        Ok(Self {
            cmd_tx,
            cancel: Arc::new(SqliteCancelHandle::new(interrupt)),
            worker: Some(worker),
        })
    }

    async fn call<T>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<T, DbError>>) -> SessionCmd,
    ) -> Result<T, DbError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(make_cmd(tx))
            .map_err(|_| DbError::Transport("SQLite session worker has closed".into()))?;
        rx.await
            .map_err(|_| DbError::Transport("SQLite session worker dropped reply".into()))?
    }
}

impl DbSession for SqliteSession {
    fn engine(&self) -> DbEngine {
        DbEngine::Sqlite
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::clone(&self.cancel) as Arc<dyn CancelHandle>
    }

    fn execute_query<'a>(
        &'a mut self,
        sql: &'a str,
        initial_page_size: usize,
    ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
        let sql_owned = sql.to_string();
        Box::pin(async move {
            self.call(|reply| SessionCmd::Execute {
                sql: sql_owned,
                params: Vec::new(),
                initial_page_size,
                reply,
            })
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
            // Missing values are rejected here, before the statement is prepared.
            let (sql, params) = match resolve_sqlite_params(sql, params)? {
                Some(resolved) => resolved,
                None => (sql.to_string(), Vec::new()),
            };
            self.call(|reply| SessionCmd::Execute {
                sql,
                params,
                initial_page_size,
                reply,
            })
            .await
        })
    }

    fn fetch_next_page<'a>(
        &'a mut self,
        page_size: usize,
    ) -> BoxFuture<'a, Result<PageBatch, DbError>> {
        Box::pin(async move {
            self.call(|reply| SessionCmd::FetchNext { page_size, reply })
                .await
        })
    }

    fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.call(|reply| SessionCmd::ReleasePortal { reply }).await })
    }

    fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.call(|reply| SessionCmd::BeginTx { reply }).await })
    }

    fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.call(|reply| SessionCmd::CommitTx { reply }).await })
    }

    fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.call(|reply| SessionCmd::RollbackTx { reply }).await })
    }

    fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move { self.call(|reply| SessionCmd::Ping { reply }).await })
    }

    fn close<'a>(mut self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>> {
        Box::pin(async move {
            let res = self.call(|reply| SessionCmd::Close { reply }).await;
            if let Some(handle) = self.worker.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }
            res
        })
    }
}

fn worker_loop(
    conn: Connection,
    effective_read_only: bool,
    cmd_rx: mpsc::Receiver<SessionCmd>,
) {
    let mut pending: Option<SessionCmd> = None;

    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => match cmd_rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        match cmd {
            SessionCmd::Execute {
                sql,
                params,
                initial_page_size,
                reply,
            } => {
                pending = handle_execute(&conn, &sql, &params, initial_page_size, reply, &cmd_rx);
            }
            SessionCmd::FetchNext { reply, .. } => {
                let _ = reply.send(Ok(PageBatch {
                    page: ResultPage::default(),
                    eof: true,
                }));
            }
            SessionCmd::ReleasePortal { reply } => {
                let _ = reply.send(Ok(()));
            }
            SessionCmd::BeginTx { reply } => {
                let sql = if effective_read_only {
                    "BEGIN DEFERRED"
                } else {
                    "BEGIN"
                };
                let _ = reply.send(conn.execute_batch(sql).map_err(map_sqlite_error));
            }
            SessionCmd::CommitTx { reply } => {
                let _ = reply.send(conn.execute_batch("COMMIT").map_err(map_sqlite_error));
            }
            SessionCmd::RollbackTx { reply } => {
                let _ = reply.send(conn.execute_batch("ROLLBACK").map_err(map_sqlite_error));
            }
            SessionCmd::Ping { reply } => {
                let res = conn
                    .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                    .map(|_| ())
                    .map_err(map_sqlite_error);
                let _ = reply.send(res);
            }
            SessionCmd::Close { reply } => {
                drop(conn);
                let _ = reply.send(Ok(()));
                return;
            }
        }
    }
}

/// Prepare and execute one SQL statement, staying inside an inner streaming loop
/// while a `SELECT`/row-producing `Statement` has remaining pages.
///
/// If a new non-streaming command arrives while a cursor is open, returns
/// `Some(cmd)` after finalizing `rows` and `stmt` so the outer loop processes it.
fn handle_execute(
    conn: &Connection,
    sql: &str,
    params: &[Option<String>],
    initial_page_size: usize,
    reply: oneshot::Sender<Result<StatementResult, DbError>>,
    cmd_rx: &mpsc::Receiver<SessionCmd>,
) -> Option<SessionCmd> {
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(err) => {
            let _ = reply.send(Err(map_sqlite_error(err)));
            return None;
        }
    };

    if stmt.column_count() == 0 {
        let res = stmt
            .execute(params_from_iter(params))
            .map(|affected| StatementResult {
                affected_rows: Some(affected as u64),
                schema: None,
                first_page: None,
            })
            .map_err(map_sqlite_error);
        let _ = reply.send(res);
        return None;
    }

    let cols = columns_from_statement(&stmt);
    let mut rows = match stmt.query(params_from_iter(params)) {
        Ok(r) => r,
        Err(err) => {
            let _ = reply.send(Err(map_sqlite_error(err)));
            return None;
        }
    };

    let first_batch = match step_page(&mut rows, &cols.decl_types, initial_page_size) {
        Ok(batch) => batch,
        Err(err) => {
            let _ = reply.send(Err(err));
            return None;
        }
    };

    let first_eof = first_batch.eof;
    let send_ok = reply
        .send(Ok(StatementResult {
            affected_rows: None,
            schema: Some(QuerySchema {
                columns: cols.metas,
            }),
            first_page: Some(first_batch),
        }))
        .is_ok();

    if first_eof || !send_ok {
        return None;
    }

    // Inner streaming loop while `rows` and `stmt` stay alive on the worker stack.
    loop {
        match cmd_rx.recv() {
            Ok(SessionCmd::FetchNext { page_size, reply }) => {
                match step_page(&mut rows, &cols.decl_types, page_size) {
                    Ok(batch) => {
                        let is_eof = batch.eof;
                        let _ = reply.send(Ok(batch));
                        if is_eof {
                            return None;
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return None;
                    }
                }
            }
            Ok(SessionCmd::ReleasePortal { reply }) => {
                drop(rows);
                drop(stmt);
                let _ = reply.send(Ok(()));
                return None;
            }
            Ok(other_cmd) => {
                // Preempt open cursor: drop `rows` and `stmt` on return, then
                // execute `other_cmd` in the outer loop.
                return Some(other_cmd);
            }
            Err(_) => return None,
        }
    }
}

fn step_page(
    rows: &mut Rows<'_>,
    decl_types: &[Option<String>],
    page_size: usize,
) -> Result<PageBatch, DbError> {
    let mut builder = PageBuilder::new(decl_types, page_size);
    let mut fetched = 0usize;
    let mut eof = false;

    while fetched < page_size {
        match rows.next().map_err(map_sqlite_error)? {
            Some(row) => {
                builder.push_row(row)?;
                fetched += 1;
            }
            None => {
                eof = true;
                break;
            }
        }
    }

    Ok(PageBatch {
        page: builder.finish(),
        eof,
    })
}
