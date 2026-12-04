use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use async_channel::{Receiver, Sender};
use futures_util::{StreamExt, pin_mut};
use tokio::sync::{Mutex, mpsc};
use tokio_postgres::{CancelToken, Client, NoTls, Row};

use crate::protocol::{DbCommand, DbEvent, PageTiming, QueryId, StreamMode};
use crate::storage::{columns_meta_from_pg, decode_pg_rows, generate_mock_page, mock_schema};

const MOCK_TOTAL_ROWS: usize = 1_000_000;

/// Handle yang dipegang GPUI main thread untuk berkomunikasi dengan thread runtime tokio.
pub struct DbRuntimeHandle {
    pub cmd_tx: Sender<DbCommand>,
    pub ev_rx: Receiver<DbEvent>,
    _thread: Option<thread::JoinHandle<()>>,
}

impl DbRuntimeHandle {
    pub fn spawn() -> Self {
        let (cmd_tx, cmd_rx) = async_channel::bounded::<DbCommand>(32);
        let (ev_tx, ev_rx) = async_channel::bounded::<DbEvent>(64);

        let handle = thread::Builder::new()
            .name("invoke-db-tokio".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build tokio runtime");
                rt.block_on(worker_main(cmd_rx, ev_tx));
            })
            .expect("failed to spawn tokio worker thread");

        Self {
            cmd_tx,
            ev_rx,
            _thread: Some(handle),
        }
    }

    pub fn try_send(&self, cmd: DbCommand) -> bool {
        self.cmd_tx.try_send(cmd).is_ok()
    }
}

impl Drop for DbRuntimeHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(DbCommand::Shutdown);
    }
}

struct SharedCancelState {
    token: Mutex<Option<CancelToken>>,
    cancel_requested: AtomicBool,
    in_flight: AtomicBool,
}

impl SharedCancelState {
    fn new() -> Self {
        Self {
            token: Mutex::new(None),
            cancel_requested: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
        }
    }
}

/// Router perintah + actor sesi Postgres di dalam runtime tokio.
async fn worker_main(cmd_rx: Receiver<DbCommand>, ev_tx: Sender<DbEvent>) {
    let cancel_state = Arc::new(SharedCancelState::new());
    let (actor_tx, actor_rx) = mpsc::channel::<DbCommand>(32);

    // Jalankan actor sesi secara konkuren dengan CommandRouter pada runtime yang sama
    let actor_cancel = Arc::clone(&cancel_state);
    let actor_ev_tx = ev_tx.clone();
    let actor_handle = tokio::spawn(async move {
        session_actor(actor_rx, actor_ev_tx, actor_cancel).await;
    });

    while let Ok(cmd) = cmd_rx.recv().await {
        match cmd {
            DbCommand::Cancel {
                query_id,
                cancel_sent_at,
            } => {
                // Jalur cepat: tidak pernah menunggu actor yang mungkin sedang diblokir query_portal!
                cancel_state.cancel_requested.store(true, Ordering::SeqCst);
                if cancel_state.in_flight.load(Ordering::SeqCst) {
                    let token_opt = cancel_state.token.lock().await.clone();
                    if let Some(token) = token_opt {
                        tokio::spawn(async move {
                            let _ = token.cancel_query(NoTls).await;
                        });
                    }
                }
                let _ = actor_tx
                    .send(DbCommand::Cancel {
                        query_id,
                        cancel_sent_at,
                    })
                    .await;
            }
            DbCommand::Shutdown => {
                let _ = actor_tx.send(DbCommand::Shutdown).await;
                break;
            }
            other => {
                if actor_tx.send(other).await.is_err() {
                    break;
                }
            }
        }
    }

    let _ = actor_handle.await;
}

async fn session_actor(
    mut rx: mpsc::Receiver<DbCommand>,
    ev_tx: Sender<DbEvent>,
    cancel_state: Arc<SharedCancelState>,
) {
    let mut client: Option<Client> = None;
    let mut pending_cmd: Option<DbCommand> = None;
    let mut terminated_query_id: Option<QueryId> = None;

    loop {
        let cmd = match pending_cmd.take() {
            Some(c) => c,
            None => match rx.recv().await {
                Some(c) => c,
                None => break,
            },
        };

        match cmd {
            DbCommand::Shutdown => break,
            DbCommand::Connect { conn_str } => {
                let t0 = Instant::now();
                match tokio_postgres::connect(&conn_str, NoTls).await {
                    Ok((new_client, connection)) => {
                        let token = new_client.cancel_token();
                        *cancel_state.token.lock().await = Some(token);

                        tokio::spawn(async move {
                            if let Err(e) = connection.await {
                                eprintln!("[pg_worker] connection error: {e}");
                            }
                        });

                        let version = new_client
                            .query_one("SELECT version()", &[])
                            .await
                            .ok()
                            .and_then(|r| r.try_get::<_, String>(0).ok())
                            .map(|s| s.split(',').next().unwrap_or(&s).to_string())
                            .unwrap_or_else(|| "PostgreSQL".into());

                        client = Some(new_client);
                        let _ = ev_tx
                            .send(DbEvent::Connected {
                                server_info: version,
                                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                            })
                            .await;
                    }
                    Err(e) => {
                        let _ = ev_tx
                            .send(DbEvent::ConnectFailed {
                                error: format_pg_error(&e),
                            })
                            .await;
                    }
                }
            }
            DbCommand::Execute {
                query_id,
                sql,
                mode,
                initial_rows,
                cmd_sent_at,
            } => {
                cancel_state.cancel_requested.store(false, Ordering::SeqCst);
                pending_cmd = match mode {
                    StreamMode::Mock1M => {
                        run_mock_stream(query_id, initial_rows, cmd_sent_at, &mut rx, &ev_tx, &cancel_state)
                            .await
                    }
                    StreamMode::Portal => {
                        let Some(c) = client.as_mut() else {
                            let _ = ev_tx
                                .send(DbEvent::QueryError {
                                    query_id,
                                    error: "Belum terhubung ke Postgres (set DATABASE_URL atau gunakan Mock 1M)".into(),
                                })
                                .await;
                            continue;
                        };
                        run_portal_stream(
                            c,
                            query_id,
                            &sql,
                            initial_rows,
                            cmd_sent_at,
                            &mut rx,
                            &ev_tx,
                            &cancel_state,
                        )
                        .await
                    }
                    StreamMode::QueryRaw => {
                        let Some(c) = client.as_mut() else {
                            let _ = ev_tx
                                .send(DbEvent::QueryError {
                                    query_id,
                                    error: "Belum terhubung ke Postgres (set DATABASE_URL atau gunakan Mock 1M)".into(),
                                })
                                .await;
                            continue;
                        };
                        run_query_raw_stream(
                            c,
                            query_id,
                            &sql,
                            initial_rows,
                            cmd_sent_at,
                            &mut rx,
                            &ev_tx,
                            &cancel_state,
                        )
                        .await
                    }
                };
                // Catat query_id yang baru saja selesai/dibatalkan agar DbCommand::Cancel susulan tidak mengirim QueryCancelled ganda
                terminated_query_id = Some(query_id);
            }
            DbCommand::BenchTables10k {
                query_id,
                cmd_sent_at,
            } => {
                let Some(c) = client.as_ref() else {
                    let _ = ev_tx
                        .send(DbEvent::QueryError {
                            query_id,
                            error: "Belum terhubung ke Postgres untuk benchmark 10k tabel".into(),
                        })
                        .await;
                    continue;
                };
                let sql = "SELECT n.nspname, c.relname, c.relkind::text \
                           FROM pg_catalog.pg_class c \
                           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                           WHERE c.relkind IN ('r','p','v','m','f') \
                             AND n.nspname NOT IN ('pg_catalog','information_schema') \
                           ORDER BY n.nspname, c.relname";
                match c.query(sql, &[]).await {
                    Ok(rows) => {
                        let count = rows.len();
                        let elapsed_ms = cmd_sent_at.elapsed().as_secs_f64() * 1000.0;
                        let _ = ev_tx
                            .send(DbEvent::TablesBenchResult {
                                query_id,
                                table_count: count,
                                elapsed_ms,
                            })
                            .await;
                    }
                    Err(e) => {
                        let _ = ev_tx
                            .send(DbEvent::QueryError {
                                query_id,
                                error: format_pg_error(&e),
                            })
                            .await;
                    }
                }
            }
            DbCommand::Cancel {
                query_id,
                cancel_sent_at,
            } => {
                // Invariant 1-to-1: jangan pernah kirim QueryCancelled ganda untuk query_id yang sudah selesai/dibatalkan
                if terminated_query_id != Some(query_id) {
                    terminated_query_id = Some(query_id);
                    let _ = ev_tx
                        .send(DbEvent::QueryCancelled {
                            query_id,
                            cancel_sent_at,
                            finished_at: Instant::now(),
                        })
                        .await;
                }
            }
            DbCommand::FetchNext { .. } | DbCommand::Clear => {}
        }
    }
}

/// Jalur utama PRD: transaksi internal `BEGIN READ ONLY` + `Transaction::bind` + `query_portal`.
/// Otomatis `ROLLBACK` saat EOF, cancel, error, atau preempt oleh query baru.
#[allow(clippy::too_many_arguments)]
async fn run_portal_stream(
    client: &mut Client,
    query_id: QueryId,
    sql: &str,
    initial_rows: usize,
    cmd_sent_at: Instant,
    rx: &mut mpsc::Receiver<DbCommand>,
    ev_tx: &Sender<DbEvent>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<DbCommand> {
    cancel_state.in_flight.store(true, Ordering::SeqCst);

    let tx_res = client.build_transaction().read_only(true).start().await;
    let tx = match tx_res {
        Ok(tx) => tx,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };

    let stmt = match tx.prepare(sql).await {
        Ok(s) => s,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            let _ = tx.rollback().await;
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };

    let col_types: Vec<postgres_types::Type> =
        stmt.columns().iter().map(|c| c.type_().clone()).collect();
    let col_meta = columns_meta_from_pg(stmt.columns());

    let portal = match tx.bind(&stmt, &[]).await {
        Ok(p) => p,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            let _ = tx.rollback().await;
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };

    let _ = ev_tx
        .send(DbEvent::QuerySchema {
            query_id,
            columns: col_meta,
        })
        .await;

    // Fetch halaman pertama (adaptive initial_rows, mis. 100 baris untuk TTFR < 100ms)
    let first_rows = match tx.query_portal(&portal, initial_rows as i32).await {
        Ok(r) => r,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            let _ = tx.rollback().await;
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };
    cancel_state.in_flight.store(false, Ordering::SeqCst);

    let server_page_ready_at = Instant::now();
    let eof = first_rows.len() < initial_rows;
    let page = decode_pg_rows(&first_rows, &col_types);
    let decode_done_at = Instant::now();

    let _ = ev_tx
        .send(DbEvent::PageReady {
            query_id,
            page,
            eof,
            timing: PageTiming {
                cmd_sent_at,
                server_page_ready_at,
                decode_done_at,
            },
        })
        .await;

    if eof {
        let _ = tx.rollback().await;
        return None;
    }

    // Loop demand-driven sambil memegang portal tetap hidup di dalam transaksi READ ONLY
    while let Some(cmd) = rx.recv().await {
        match cmd {
            DbCommand::FetchNext {
                query_id: req_id,
                limit,
                cmd_sent_at: fetch_sent_at,
            } if req_id == query_id => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    let _ = tx.rollback().await;
                    let _ = ev_tx
                        .send(DbEvent::QueryCancelled {
                            query_id,
                            cancel_sent_at: fetch_sent_at,
                            finished_at: Instant::now(),
                        })
                        .await;
                    return None;
                }

                cancel_state.in_flight.store(true, Ordering::SeqCst);
                let rows_res = tx.query_portal(&portal, limit as i32).await;
                cancel_state.in_flight.store(false, Ordering::SeqCst);

                match rows_res {
                    Ok(rows) => {
                        let server_page_ready_at = Instant::now();
                        let eof = rows.len() < limit;
                        let page = decode_pg_rows(&rows, &col_types);
                        let decode_done_at = Instant::now();
                        let _ = ev_tx
                            .send(DbEvent::PageReady {
                                query_id,
                                page,
                                eof,
                                timing: PageTiming {
                                    cmd_sent_at: fetch_sent_at,
                                    server_page_ready_at,
                                    decode_done_at,
                                },
                            })
                            .await;
                        if eof {
                            let _ = tx.rollback().await;
                            return None;
                        }
                    }
                    Err(e) => {
                        let _ = tx.rollback().await;
                        emit_error_or_cancel(query_id, e, fetch_sent_at, ev_tx, cancel_state).await;
                        return None;
                    }
                }
            }
            DbCommand::Cancel {
                query_id: req_id,
                cancel_sent_at,
            } => {
                let _ = tx.rollback().await;
                let _ = ev_tx
                    .send(DbEvent::QueryCancelled {
                        query_id: req_id,
                        cancel_sent_at,
                        finished_at: Instant::now(),
                    })
                    .await;
                return None;
            }
            DbCommand::Clear => {
                let _ = tx.rollback().await;
                return None;
            }
            DbCommand::FetchNext { .. } => {
                // Stale FetchNext untuk QueryId lama -> abaikan
            }
            other => {
                // Preempt oleh Execute / Connect / BenchTables10k / Shutdown
                let _ = tx.rollback().await;
                return Some(other);
            }
        }
    }

    let _ = tx.rollback().await;
    None
}

/// Pembanding empiris: `Client::query_raw` (RowStream + TCP backpressure, tanpa transaksi eksplisit).
#[allow(clippy::too_many_arguments)]
async fn run_query_raw_stream(
    client: &mut Client,
    query_id: QueryId,
    sql: &str,
    initial_rows: usize,
    cmd_sent_at: Instant,
    rx: &mut mpsc::Receiver<DbCommand>,
    ev_tx: &Sender<DbEvent>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<DbCommand> {
    cancel_state.in_flight.store(true, Ordering::SeqCst);
    let stmt = match client.prepare(sql).await {
        Ok(s) => s,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };
    let col_types: Vec<postgres_types::Type> =
        stmt.columns().iter().map(|c| c.type_().clone()).collect();
    let col_meta = columns_meta_from_pg(stmt.columns());

    let stream = match client.query_raw(&stmt, std::iter::empty::<i32>()).await {
        Ok(s) => s,
        Err(e) => {
            cancel_state.in_flight.store(false, Ordering::SeqCst);
            emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
            return None;
        }
    };
    let _ = ev_tx
        .send(DbEvent::QuerySchema {
            query_id,
            columns: col_meta,
        })
        .await;

    pin_mut!(stream);

    // Ambil batch awal
    let mut batch: Vec<Row> = Vec::with_capacity(initial_rows);
    let mut eof = false;
    while batch.len() < initial_rows {
        match stream.next().await {
            Some(Ok(row)) => batch.push(row),
            Some(Err(e)) => {
                cancel_state.in_flight.store(false, Ordering::SeqCst);
                emit_error_or_cancel(query_id, e, cmd_sent_at, ev_tx, cancel_state).await;
                return None;
            }
            None => {
                eof = true;
                break;
            }
        }
    }
    cancel_state.in_flight.store(false, Ordering::SeqCst);

    let server_page_ready_at = Instant::now();
    let page = decode_pg_rows(&batch, &col_types);
    let decode_done_at = Instant::now();
    let _ = ev_tx
        .send(DbEvent::PageReady {
            query_id,
            page,
            eof,
            timing: PageTiming {
                cmd_sent_at,
                server_page_ready_at,
                decode_done_at,
            },
        })
        .await;

    if eof {
        return None;
    }

    while let Some(cmd) = rx.recv().await {
        match cmd {
            DbCommand::FetchNext {
                query_id: req_id,
                limit,
                cmd_sent_at: fetch_sent_at,
            } if req_id == query_id => {
                batch.clear();
                cancel_state.in_flight.store(true, Ordering::SeqCst);
                let mut hit_eof = false;
                while batch.len() < limit {
                    match stream.next().await {
                        Some(Ok(row)) => batch.push(row),
                        Some(Err(e)) => {
                            cancel_state.in_flight.store(false, Ordering::SeqCst);
                            emit_error_or_cancel(query_id, e, fetch_sent_at, ev_tx, cancel_state)
                                .await;
                            return None;
                        }
                        None => {
                            hit_eof = true;
                            break;
                        }
                    }
                }
                cancel_state.in_flight.store(false, Ordering::SeqCst);
                let server_page_ready_at = Instant::now();
                let page = decode_pg_rows(&batch, &col_types);
                let decode_done_at = Instant::now();
                let _ = ev_tx
                    .send(DbEvent::PageReady {
                        query_id,
                        page,
                        eof: hit_eof,
                        timing: PageTiming {
                            cmd_sent_at: fetch_sent_at,
                            server_page_ready_at,
                            decode_done_at,
                        },
                    })
                    .await;
                if hit_eof {
                    return None;
                }
            }
            DbCommand::Cancel {
                query_id: req_id,
                cancel_sent_at,
            } => {
                // Untuk query_raw yang di-pause, kirim CancelToken agar backend berhenti mengirim sisa stream
                if let Some(token) = cancel_state.token.lock().await.clone() {
                    let _ = token.cancel_query(NoTls).await;
                }
                drop(stream);
                let _ = ev_tx
                    .send(DbEvent::QueryCancelled {
                        query_id: req_id,
                        cancel_sent_at,
                        finished_at: Instant::now(),
                    })
                    .await;
                return None;
            }
            DbCommand::Clear => {
                if let Some(token) = cancel_state.token.lock().await.clone() {
                    let _ = token.cancel_query(NoTls).await;
                }
                return None;
            }
            DbCommand::FetchNext { .. } => {}
            other => {
                if let Some(token) = cancel_state.token.lock().await.clone() {
                    let _ = token.cancel_query(NoTls).await;
                }
                return Some(other);
            }
        }
    }

    None
}

/// Streaming sintetis 1.000.000 baris melalui jalur tokio + channel + columnar yang identik.
async fn run_mock_stream(
    query_id: QueryId,
    initial_rows: usize,
    cmd_sent_at: Instant,
    rx: &mut mpsc::Receiver<DbCommand>,
    ev_tx: &Sender<DbEvent>,
    cancel_state: &Arc<SharedCancelState>,
) -> Option<DbCommand> {
    let _ = ev_tx
        .send(DbEvent::QuerySchema {
            query_id,
            columns: mock_schema(),
        })
        .await;

    let mut cursor = 0usize;
    let first_count = initial_rows.min(MOCK_TOTAL_ROWS);
    let server_page_ready_at = Instant::now();
    let page = generate_mock_page(cursor, first_count);
    let decode_done_at = Instant::now();
    cursor += first_count;
    let eof = cursor >= MOCK_TOTAL_ROWS;

    let _ = ev_tx
        .send(DbEvent::PageReady {
            query_id,
            page,
            eof,
            timing: PageTiming {
                cmd_sent_at,
                server_page_ready_at,
                decode_done_at,
            },
        })
        .await;

    if eof {
        return None;
    }

    while let Some(cmd) = rx.recv().await {
        match cmd {
            DbCommand::FetchNext {
                query_id: req_id,
                limit,
                cmd_sent_at: fetch_sent_at,
            } if req_id == query_id => {
                if cancel_state.cancel_requested.load(Ordering::SeqCst) {
                    let _ = ev_tx
                        .send(DbEvent::QueryCancelled {
                            query_id,
                            cancel_sent_at: fetch_sent_at,
                            finished_at: Instant::now(),
                        })
                        .await;
                    return None;
                }
                let remaining = MOCK_TOTAL_ROWS.saturating_sub(cursor);
                let count = limit.min(remaining);
                let server_page_ready_at = Instant::now();
                let page = generate_mock_page(cursor, count);
                let decode_done_at = Instant::now();
                cursor += count;
                let eof = cursor >= MOCK_TOTAL_ROWS;

                let _ = ev_tx
                    .send(DbEvent::PageReady {
                        query_id,
                        page,
                        eof,
                        timing: PageTiming {
                            cmd_sent_at: fetch_sent_at,
                            server_page_ready_at,
                            decode_done_at,
                        },
                    })
                    .await;
                if eof {
                    return None;
                }
            }
            DbCommand::Cancel {
                query_id: req_id,
                cancel_sent_at,
            } => {
                let _ = ev_tx
                    .send(DbEvent::QueryCancelled {
                        query_id: req_id,
                        cancel_sent_at,
                        finished_at: Instant::now(),
                    })
                    .await;
                return None;
            }
            DbCommand::Clear => return None,
            DbCommand::FetchNext { .. } => {}
            other => return Some(other),
        }
    }

    None
}

pub fn format_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db) = err.as_db_error() {
        let mut msg = format!("{}: {}", db.code().code(), db.message());
        if let Some(detail) = db.detail() {
            msg.push_str(&format!(" | detail: {detail}"));
        }
        if let Some(hint) = db.hint() {
            msg.push_str(&format!(" | hint: {hint}"));
        }
        msg
    } else {
        err.to_string()
    }
}

async fn emit_error_or_cancel(
    query_id: QueryId,
    err: tokio_postgres::Error,
    started_at: Instant,
    ev_tx: &Sender<DbEvent>,
    cancel_state: &Arc<SharedCancelState>,
) {
    let is_pg_cancel = err
        .code()
        .is_some_and(|c| c == &tokio_postgres::error::SqlState::QUERY_CANCELED);
    if is_pg_cancel || cancel_state.cancel_requested.load(Ordering::SeqCst) {
        let _ = ev_tx
            .send(DbEvent::QueryCancelled {
                query_id,
                cancel_sent_at: started_at,
                finished_at: Instant::now(),
            })
            .await;
    } else {
        let _ = ev_tx
            .send(DbEvent::QueryError {
                query_id,
                error: format_pg_error(&err),
            })
            .await;
    }
}
