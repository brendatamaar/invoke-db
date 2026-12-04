mod grid;
mod metrics;
mod pg_worker;
mod protocol;
mod storage;

use std::time::Instant;

use gpui::{
    App, AppContext, Application, Bounds, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, Styled, Window, WindowBounds, WindowOptions, div, px,
    rgb, size,
};

use crate::grid::{GridState, PREFETCH_THRESHOLD_ROWS, VirtualGridElement};
use crate::metrics::{SpikeMetrics, sample_process_memory};
use crate::pg_worker::DbRuntimeHandle;
use crate::protocol::{DbCommand, DbEvent, PageTiming, QueryId, SessionMachine, SessionState, StreamMode};
use crate::storage::ResultTable;

const INITIAL_PAGE_ROWS: usize = 100;
const NEXT_PAGE_ROWS: usize = 500;

const SQL_BENCH_1M: &str = "SELECT id, code, ratio, is_active, created_at, trace_id, title, category, amount, payload, raw_blob, notes FROM bench_1m";
const SQL_SLOW_SLEEP: &str = "SELECT pg_sleep(30) AS slept";
const SQL_HEAVY_SORT: &str = "SELECT a, md5(a::text) AS hash FROM generate_series(1, 20000000) AS a ORDER BY 2";

pub struct SpikeView {
    runtime: DbRuntimeHandle,
    session: SessionMachine,
    pub table: ResultTable,
    pub grid: GridState,
    pub metrics: SpikeMetrics,
    stream_mode: StreamMode,
    connected_info: Option<String>,
    status_line: String,
    pending_ttfr: Option<PageTiming>,
    cancel_clicked_at: Option<Instant>,
    active_bench_tables_id: Option<QueryId>,
}

impl SpikeView {
    fn new(app_start: Instant, cx: &mut Context<Self>) -> Self {
        let runtime = DbRuntimeHandle::spawn();
        let ev_rx = runtime.ev_rx.clone();

        // Foreground async loop: event-driven via Waker (0% CPU saat idle) + coalescing 1x cx.notify() per burst
        cx.spawn(async move |this, cx| {
            while let Ok(first_ev) = ev_rx.recv().await {
                let mut batch = vec![first_ev];
                while let Ok(more) = ev_rx.try_recv() {
                    batch.push(more);
                }
                let updated = this.update(cx, |view, cx| {
                    for ev in batch {
                        view.handle_db_event(ev);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Jika DATABASE_URL tersedia, langsung tawarkan koneksi di background (non-blocking cold start)
        let status_line = if let Ok(url) = std::env::var("DATABASE_URL") {
            let _ = runtime.try_send(DbCommand::Connect { conn_str: url });
            "Menghubungkan ke Postgres (DATABASE_URL)...".into()
        } else {
            "Mode siap (set DATABASE_URL untuk Postgres, atau klik Mock 1M)".into()
        };

        Self {
            runtime,
            session: SessionMachine::new(),
            table: ResultTable::default(),
            grid: GridState::new(),
            metrics: SpikeMetrics::new(app_start),
            stream_mode: StreamMode::Portal,
            connected_info: None,
            status_line,
            pending_ttfr: None,
            cancel_clicked_at: None,
            active_bench_tables_id: None,
        }
    }

    fn handle_db_event(&mut self, ev: DbEvent) {
        match ev {
            DbEvent::Connected {
                server_info,
                elapsed_ms,
            } => {
                self.connected_info = Some(server_info.clone());
                self.status_line = format!("Connected ({elapsed_ms:.1} ms): {server_info}");
            }
            DbEvent::ConnectFailed { error } => {
                self.connected_info = None;
                self.status_line = format!("Connect error: {error}");
            }
            DbEvent::QuerySchema { query_id, columns } => {
                if self.session.active_query_id() == Some(query_id) {
                    self.table.set_schema(columns);
                    self.grid.reset_for_schema(&self.table);
                }
            }
            DbEvent::PageReady {
                query_id,
                page,
                eof,
                timing,
            } => {
                let is_first_page = self.table.row_count() == 0;
                let row_count = page.row_count;
                if self.session.on_page(query_id, row_count, eof) {
                    self.table.push_page(page);
                    let decode_ms = timing
                        .decode_done_at
                        .duration_since(timing.server_page_ready_at)
                        .as_secs_f64()
                        * 1000.0;
                    self.metrics.query.last_page_decode_ms = Some(decode_ms);
                    if is_first_page {
                        self.pending_ttfr = Some(timing);
                    }
                    self.status_line = if eof {
                        format!(
                            "Selesai: {} baris ({} halaman, EOF)",
                            self.table.row_count(),
                            self.table.page_count()
                        )
                    } else {
                        format!(
                            "Streaming: {}+ baris ({} halaman)",
                            self.table.row_count(),
                            self.table.page_count()
                        )
                    };
                }
            }
            DbEvent::QueryCancelled {
                query_id,
                cancel_sent_at,
                finished_at,
            } => {
                if self.session.on_cancelled(query_id) {
                    let t0 = self.cancel_clicked_at.take().unwrap_or(cancel_sent_at);
                    let cancel_ms = finished_at.duration_since(t0).as_secs_f64() * 1000.0;
                    self.metrics.query.last_cancel_ms = Some(cancel_ms);
                    self.status_line = format!("Query dibatalkan dalam {cancel_ms:.1} ms");
                    println!("[METRICS] Cancel latency: {cancel_ms:.2} ms");
                }
            }
            DbEvent::QueryError { query_id, error } => {
                if self.session.on_error(query_id) || self.active_bench_tables_id == Some(query_id) {
                    self.status_line = format!("Error: {error}");
                }
            }
            DbEvent::TablesBenchResult {
                query_id,
                table_count,
                elapsed_ms,
            } => {
                if self.active_bench_tables_id == Some(query_id) {
                    self.metrics.query.tables_10k_ms = Some(elapsed_ms);
                    self.metrics.query.tables_10k_count = Some(table_count);
                    self.status_line =
                        format!("pg_catalog: {table_count} tabel dalam {elapsed_ms:.1} ms");
                    println!("[METRICS] pg_catalog ({table_count} tables): {elapsed_ms:.2} ms");
                }
            }
        }
    }

    pub fn maybe_prefetch(&mut self, visible_end_row: usize) {
        let loaded = self.table.row_count();
        let remaining = loaded.saturating_sub(visible_end_row);
        if remaining < PREFETCH_THRESHOLD_ROWS
            && let Some(query_id) = self.session.request_fetch_next()
        {
            let _ = self.runtime.try_send(DbCommand::FetchNext {
                query_id,
                limit: NEXT_PAGE_ROWS,
                cmd_sent_at: Instant::now(),
            });
        }
    }

    pub fn finish_ttfr_paint_if_pending(&mut self) {
        if let Some(timing) = self.pending_ttfr.take() {
            let now = Instant::now();
            let total_ms = now.duration_since(timing.cmd_sent_at).as_secs_f64() * 1000.0;
            let wire_ms = timing
                .server_page_ready_at
                .duration_since(timing.cmd_sent_at)
                .as_secs_f64()
                * 1000.0;
            let decode_ms = timing
                .decode_done_at
                .duration_since(timing.server_page_ready_at)
                .as_secs_f64()
                * 1000.0;
            let paint_ms = now
                .duration_since(timing.decode_done_at)
                .as_secs_f64()
                * 1000.0;

            self.metrics.query.ttfr_total_ms = Some(total_ms);
            self.metrics.query.ttfr_wire_ms = Some(wire_ms);
            self.metrics.query.ttfr_decode_ms = Some(decode_ms);
            self.metrics.query.ttfr_paint_ms = Some(paint_ms);
            println!(
                "[METRICS] TTFR total={total_ms:.2} ms (wire={wire_ms:.2} ms, decode={decode_ms:.2} ms, channel+paint={paint_ms:.2} ms)"
            );
        }
    }

    fn run_query(&mut self, sql: &str, mode: StreamMode, cx: &mut Context<Self>) {
        self.table.clear();
        self.grid.clear();
        self.metrics.reset_frame_ring();
        self.pending_ttfr = None;
        self.cancel_clicked_at = None;

        let query_id = self.session.start_query();
        self.status_line = format!("Menjalankan ({})...", mode.label());
        let _ = self.runtime.try_send(DbCommand::Execute {
            query_id,
            sql: sql.to_string(),
            mode,
            initial_rows: INITIAL_PAGE_ROWS,
            cmd_sent_at: Instant::now(),
        });
        cx.notify();
    }

    fn cancel_query(&mut self, cx: &mut Context<Self>) {
        if let Some(query_id) = self.session.request_cancel() {
            let now = Instant::now();
            self.cancel_clicked_at = Some(now);
            self.status_line = "Membatalkan query...".into();
            let _ = self.runtime.try_send(DbCommand::Cancel {
                query_id,
                cancel_sent_at: now,
            });
            cx.notify();
        }
    }

    fn clear_results(&mut self, cx: &mut Context<Self>) {
        let _ = self.session.clear();
        self.table.clear();
        self.grid.clear();
        self.pending_ttfr = None;
        self.metrics.reset_frame_ring();
        let _ = self.runtime.try_send(DbCommand::Clear);
        self.metrics.refresh_memory_now();
        self.status_line = format!(
            "Cleared — RAM WS={:.1} MB, Private={:.1} MB",
            self.metrics.memory.working_set_mb, self.metrics.memory.private_mb
        );
        cx.notify();
    }

    fn bench_10k_tables(&mut self, cx: &mut Context<Self>) {
        let query_id = self.session.clear();
        self.active_bench_tables_id = Some(query_id);
        self.status_line = "Mengukur pg_catalog (10k tabel)...".into();
        let _ = self.runtime.try_send(DbCommand::BenchTables10k {
            query_id,
            cmd_sent_at: Instant::now(),
        });
        cx.notify();
    }

    fn toggle_pg_mode(&mut self, cx: &mut Context<Self>) {
        self.stream_mode = match self.stream_mode {
            StreamMode::Portal => StreamMode::QueryRaw,
            _ => StreamMode::Portal,
        };
        cx.notify();
    }

    fn toolbar_button(
        id: &'static str,
        label: impl Into<SharedString>,
        accent: bool,
        danger: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bg = if danger {
            rgb(0x5c2329)
        } else if accent {
            rgb(0x284777)
        } else {
            rgb(0x222734)
        };
        let bg_hover = if danger {
            rgb(0x782d35)
        } else if accent {
            rgb(0x345b96)
        } else {
            rgb(0x2d3446)
        };

        div()
            .id(id)
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(5.0))
            .bg(bg)
            .hover(move |s| s.bg(bg_hover))
            .text_xs()
            .text_color(rgb(0xe8edf7))
            .cursor_pointer()
            .child(label.into())
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, _ev, _window, cx| {
                    on_click(this, cx);
                }),
            )
    }
}

impl Render for SpikeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity: Entity<SpikeView> = cx.entity().clone();
        let fstats = self.metrics.frame_stats();
        let qm = &self.metrics.query;

        let state_badge = match self.session.state() {
            SessionState::Idle => "IDLE",
            SessionState::Executing { .. } => "EXECUTING",
            SessionState::Streaming {
                fetch_in_flight: true,
                ..
            } => "FETCHING",
            SessionState::Streaming { eof: true, .. } => "EOF",
            SessionState::Streaming { .. } => "STREAMING",
            SessionState::Cancelling { .. } => "CANCELLING",
        };

        let cold_str = self
            .metrics
            .cold_start_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "-".into());
        let ttfr_str = qm
            .ttfr_total_ms
            .map(|v| {
                format!(
                    "{v:.1}ms (w:{:.1} d:{:.1} p:{:.1})",
                    qm.ttfr_wire_ms.unwrap_or(0.0),
                    qm.ttfr_decode_ms.unwrap_or(0.0),
                    qm.ttfr_paint_ms.unwrap_or(0.0)
                )
            })
            .unwrap_or_else(|| "-".into());
        let cancel_str = qm
            .last_cancel_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "-".into());
        let tables_str = match (qm.tables_10k_count, qm.tables_10k_ms) {
            (Some(c), Some(ms)) => format!("{c} tbl / {ms:.1}ms"),
            _ => "-".into(),
        };

        let hud_line = format!(
            "Cold: {cold_str}  |  TTFR: {ttfr_str}  |  Paint p50/p95/p99: {:.2}/{:.2}/{:.2}ms (max {:.2}ms, drop90Hz: {}, ~{:.0}fps)  |  Cancel: {cancel_str}  |  10kTbl: {tables_str}  |  RAM WS/Priv: {:.1}/{:.1} MB",
            fstats.p50_paint_ms,
            fstats.p95_paint_ms,
            fstats.p99_paint_ms,
            fstats.max_paint_ms,
            fstats.dropped_90hz,
            fstats.est_fps,
            self.metrics.memory.working_set_mb,
            self.metrics.memory.private_mb,
        );

        let mode_label = format!("PG Mode: {}", self.stream_mode.label());

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x0e1015))
            .text_color(rgb(0xe4e8f1))
            // Toolbar atas (mouse-first)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .bg(rgb(0x161922))
                    .border_b_1()
                    .border_color(rgb(0x262c3b))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .mr(px(8.0))
                            .child("Invoke DB · Data-Path Spike"),
                    )
                    .child(Self::toolbar_button(
                        "btn-mock-1m",
                        "Mock 1M",
                        true,
                        false,
                        |this, cx| this.run_query("-- mock", StreamMode::Mock1M, cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-pg-1m",
                        "PG 1M (bench_1m)",
                        true,
                        false,
                        |this, cx| this.run_query(SQL_BENCH_1M, this.stream_mode, cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-mode",
                        mode_label,
                        false,
                        false,
                        |this, cx| this.toggle_pg_mode(cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-slow",
                        "Slow (pg_sleep)",
                        false,
                        false,
                        |this, cx| this.run_query(SQL_SLOW_SLEEP, this.stream_mode, cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-heavy",
                        "Heavy Sort",
                        false,
                        false,
                        |this, cx| this.run_query(SQL_HEAVY_SORT, this.stream_mode, cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-cancel",
                        "Cancel",
                        false,
                        true,
                        |this, cx| this.cancel_query(cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-10k",
                        "10k Tables",
                        false,
                        false,
                        |this, cx| this.bench_10k_tables(cx),
                        cx,
                    ))
                    .child(Self::toolbar_button(
                        "btn-clear",
                        "Clear",
                        false,
                        false,
                        |this, cx| this.clear_results(cx),
                        cx,
                    ))
                    .child(
                        div()
                            .ml_auto()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x202634))
                            .text_xs()
                            .text_color(rgb(0x9fb4d8))
                            .child(format!(
                                "{state_badge} · {} rows",
                                self.table.row_count()
                            )),
                    ),
            )
            // Body utama: Custom Virtualized Grid (bypass Taffy)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .size_full()
                    .child(VirtualGridElement::new(entity)),
            )
            // Status + Metrics HUD bawah
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(12.0))
                    .py(px(6.0))
                    .bg(rgb(0x141720))
                    .border_t_1()
                    .border_color(rgb(0x262c3b))
                    .text_xs()
                    .child(div().text_color(rgb(0x93a1bc)).child(self.status_line.clone()))
                    .child(div().text_color(rgb(0xd4dcf0)).child(hud_line)),
            )
    }
}

/// Tahap 2: Mode CLI headless untuk benchmark murni Postgres + decode + channel tanpa UI.
fn run_headless_bench() {
    let mem0 = sample_process_memory();
    println!("=== Invoke DB Data-Path Headless Benchmark ===");
    println!(
        "Baseline RAM: WS={:.1} MB, Private={:.1} MB",
        mem0.working_set_mb, mem0.private_mb
    );

    let rt = DbRuntimeHandle::spawn();
    let use_mock = std::env::args().any(|a| a == "--mock") || std::env::var("DATABASE_URL").is_err();

    if use_mock {
        println!("[INFO] Menjalankan mode Mock 1M (set DATABASE_URL untuk uji Postgres nyata)");
        bench_stream_mode(&rt, StreamMode::Mock1M, "-- mock", 20);
        return;
    }

    let conn_str = std::env::var("DATABASE_URL").unwrap();
    let _ = rt.try_send(DbCommand::Connect { conn_str });
    match rt.ev_rx.recv_blocking() {
        Ok(DbEvent::Connected {
            server_info,
            elapsed_ms,
        }) => println!("Connected in {elapsed_ms:.2} ms: {server_info}"),
        Ok(DbEvent::ConnectFailed { error }) => {
            eprintln!("Connect failed: {error}");
            return;
        }
        other => {
            eprintln!("Unexpected connect event: {other:?}");
            return;
        }
    }

    // 1. Portal streaming (PRD) vs query_raw
    bench_stream_mode(&rt, StreamMode::Portal, SQL_BENCH_1M, 20);
    bench_stream_mode(&rt, StreamMode::QueryRaw, SQL_BENCH_1M, 20);

    // 2. Cancel latency: pg_sleep(30)
    bench_cancel(&rt, QueryId(100), "pg_sleep(30)", SQL_SLOW_SLEEP);

    // 3. Cancel latency: heavy sort
    bench_cancel(&rt, QueryId(101), "heavy sort 20M", SQL_HEAVY_SORT);

    // 4. 10k tables via pg_catalog
    let qid = QueryId(999);
    let _ = rt.try_send(DbCommand::BenchTables10k {
        query_id: qid,
        cmd_sent_at: Instant::now(),
    });
    loop {
        match rt.ev_rx.recv_blocking() {
            Ok(DbEvent::TablesBenchResult {
                query_id,
                table_count,
                elapsed_ms,
            }) if query_id == qid => {
                println!(
                    "pg_catalog table list: {table_count} tables in {elapsed_ms:.2} ms (target < 500 ms)"
                );
                break;
            }
            Ok(DbEvent::QueryError { query_id, error }) if query_id == qid => {
                eprintln!("pg_catalog table list error: {error}");
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
}

fn bench_stream_mode(rt: &DbRuntimeHandle, mode: StreamMode, sql: &str, extra_pages: usize) {
    let qid = QueryId(match mode {
        StreamMode::Portal => 1,
        StreamMode::QueryRaw => 2,
        StreamMode::Mock1M => 3,
    });
    let mut table = ResultTable::default();
    let t_start = Instant::now();
    let _ = rt.try_send(DbCommand::Execute {
        query_id: qid,
        sql: sql.into(),
        mode,
        initial_rows: INITIAL_PAGE_ROWS,
        cmd_sent_at: t_start,
    });

    let mut fetched_pages = 0usize;
    loop {
        match rt.ev_rx.recv_blocking() {
            Ok(DbEvent::QuerySchema { columns, .. }) => {
                table.set_schema(columns);
            }
            Ok(DbEvent::PageReady {
                page, eof, timing, ..
            }) => {
                let now = Instant::now();
                let wire = timing
                    .server_page_ready_at
                    .duration_since(timing.cmd_sent_at)
                    .as_secs_f64()
                    * 1000.0;
                let decode = timing
                    .decode_done_at
                    .duration_since(timing.server_page_ready_at)
                    .as_secs_f64()
                    * 1000.0;
                let total = now.duration_since(timing.cmd_sent_at).as_secs_f64() * 1000.0;
                table.push_page(page);
                if fetched_pages == 0 {
                    println!(
                        "[{}] First page ({} rows): total={total:.2} ms (wire={wire:.2} ms, decode={decode:.2} ms) [target < 100 ms]",
                        mode.label(),
                        table.row_count()
                    );
                }
                fetched_pages += 1;
                if eof || fetched_pages > extra_pages {
                    let _ = rt.try_send(DbCommand::Clear);
                    break;
                }
                let _ = rt.try_send(DbCommand::FetchNext {
                    query_id: qid,
                    limit: NEXT_PAGE_ROWS,
                    cmd_sent_at: Instant::now(),
                });
            }
            Ok(DbEvent::QueryError { error, .. }) => {
                eprintln!("[{}] Error: {error}", mode.label());
                return;
            }
            _ => break,
        }
    }

    let mem = sample_process_memory();
    println!(
        "[{}] Loaded {} rows ({} pages) in {:.2} ms | RAM WS={:.1} MB, Priv={:.1} MB",
        mode.label(),
        table.row_count(),
        table.page_count(),
        t_start.elapsed().as_secs_f64() * 1000.0,
        mem.working_set_mb,
        mem.private_mb
    );
}

fn bench_cancel(rt: &DbRuntimeHandle, qid: QueryId, label: &str, sql: &str) {
    let _ = rt.try_send(DbCommand::Execute {
        query_id: qid,
        sql: sql.into(),
        mode: StreamMode::Portal,
        initial_rows: INITIAL_PAGE_ROWS,
        cmd_sent_at: Instant::now(),
    });
    std::thread::sleep(std::time::Duration::from_millis(250));
    let t_cancel = Instant::now();
    let _ = rt.try_send(DbCommand::Cancel {
        query_id: qid,
        cancel_sent_at: t_cancel,
    });
    loop {
        match rt.ev_rx.recv_blocking() {
            Ok(DbEvent::QueryCancelled {
                query_id,
                finished_at,
                ..
            }) if query_id == qid => {
                let ms = finished_at.duration_since(t_cancel).as_secs_f64() * 1000.0;
                println!("[Cancel {label}] {ms:.2} ms [target < 200 ms]");
                break;
            }
            Ok(DbEvent::QueryError { query_id, error }) if query_id == qid => {
                eprintln!("[Cancel {label}] error: {error}");
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
}

fn run_seed(seed_1m: bool, seed_10k: bool) {
    let Ok(conn_str) = std::env::var("DATABASE_URL") else {
        eprintln!("Error: DATABASE_URL belum diset.");
        eprintln!("Contoh di cmd.exe: set DATABASE_URL=postgres://postgres:password@localhost:5432/postgres");
        return;
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    rt.block_on(async move {
        println!("Menghubungkan ke Postgres...");
        let (client, connection) = match tokio_postgres::connect(&conn_str, tokio_postgres::NoTls).await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("Gagal terhubung ke Postgres: {e}");
                return;
            }
        };
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("[seed] connection error: {e}");
            }
        });

        if seed_1m {
            println!("Menjalankan seed_bench.sql (1.000.000 baris, mohon tunggu beberapa detik)...");
            let t0 = Instant::now();
            match client.batch_execute(include_str!("../scripts/seed_bench.sql")).await {
                Ok(()) => println!("Selesai seed bench_1m dalam {:.2} s!", t0.elapsed().as_secs_f64()),
                Err(e) => {
                    eprintln!("Gagal seed bench_1m: {}", pg_worker::format_pg_error(&e));
                    return;
                }
            }
        }

        if seed_10k {
            println!("Menjalankan seed bench_10k (10.000 tabel dalam batch 500 per transaksi)...");
            let t0 = Instant::now();
            if let Err(e) = client
                .batch_execute("DROP SCHEMA IF EXISTS bench_10k CASCADE; CREATE SCHEMA bench_10k;")
                .await
            {
                eprintln!("Gagal reset schema bench_10k: {}", pg_worker::format_pg_error(&e));
                return;
            }

            const TOTAL: usize = 10_000;
            const BATCH: usize = 500;
            for start in (1..=TOTAL).step_by(BATCH) {
                let end = (start + BATCH - 1).min(TOTAL);
                let sql = format!(
                    "DO $$ DECLARE i INT; BEGIN \
                     FOR i IN {start}..{end} LOOP \
                       EXECUTE format('CREATE TABLE bench_10k.tbl_%s (id BIGINT PRIMARY KEY, val TEXT)', lpad(i::TEXT, 5, '0')); \
                     END LOOP; END $$;"
                );
                if let Err(e) = client.batch_execute(&sql).await {
                    eprintln!(
                        "Gagal seed bench_10k batch {start}..{end}: {}",
                        pg_worker::format_pg_error(&e)
                    );
                    return;
                }
                if end % 2000 == 0 || end == TOTAL {
                    println!("  ... {end}/{TOTAL} tabel ({:.1} s)", t0.elapsed().as_secs_f64());
                }
            }

            let _ = client
                .batch_execute("ANALYZE pg_catalog.pg_class; ANALYZE pg_catalog.pg_namespace;")
                .await;
            println!("Selesai seed bench_10k dalam {:.2} s!", t0.elapsed().as_secs_f64());
        }
    });
}

fn main() {
    let app_start = Instant::now();

    let args: Vec<String> = std::env::args().collect();
    let seed_1m = args.iter().any(|a| a == "--seed");
    let seed_10k = args.iter().any(|a| a == "--seed-10k");
    if seed_1m || seed_10k {
        run_seed(seed_1m, seed_10k);
        return;
    }

    if args.iter().any(|a| a == "--headless") {
        run_headless_bench();
        return;
    }

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1360.0), px(820.0)), cx);
        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_window, cx| cx.new(|cx| SpikeView::new(app_start, cx)),
        );
    });
}
