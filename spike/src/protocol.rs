use std::time::Instant;

use crate::storage::{ColumnMeta, ResultPage};

/// Identitas monotonik tiap eksekusi query agar event lama di channel selalu bisa dibuang di O(1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QueryId(pub u64);

/// Mode streaming Postgres untuk perbandingan empiris di spike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    /// Jalur utama sesuai PRD: BEGIN READ ONLY + Transaction::bind + query_portal.
    Portal,
    /// Pembanding: Client::query_raw (RowStream + TCP backpressure tanpa transaksi eksplisit).
    QueryRaw,
    /// Synthetic generator di thread tokio untuk menguji jalur channel + columnar + 90fps grid tanpa server Postgres.
    Mock1M,
}

impl StreamMode {
    pub fn label(self) -> &'static str {
        match self {
            StreamMode::Portal => "Portal (PRD)",
            StreamMode::QueryRaw => "query_raw",
            StreamMode::Mock1M => "Mock 1M",
        }
    }
}

/// Perintah dari GPUI main thread menuju runtime tokio.
#[derive(Debug)]
pub enum DbCommand {
    Connect {
        conn_str: String,
    },
    Execute {
        query_id: QueryId,
        sql: String,
        mode: StreamMode,
        initial_rows: usize,
        cmd_sent_at: Instant,
    },
    FetchNext {
        query_id: QueryId,
        limit: usize,
        cmd_sent_at: Instant,
    },
    Cancel {
        query_id: QueryId,
        cancel_sent_at: Instant,
    },
    BenchTables10k {
        query_id: QueryId,
        cmd_sent_at: Instant,
    },
    Clear,
    Shutdown,
}

/// Stempel waktu per halaman untuk breakdown TTFR (wire vs decode vs UI paint).
#[derive(Debug, Clone, Copy)]
pub struct PageTiming {
    pub cmd_sent_at: Instant,
    pub server_page_ready_at: Instant,
    pub decode_done_at: Instant,
}

/// Event dari runtime tokio menuju GPUI main thread.
#[derive(Debug)]
pub enum DbEvent {
    Connected {
        server_info: String,
        elapsed_ms: f64,
    },
    ConnectFailed {
        error: String,
    },
    QuerySchema {
        query_id: QueryId,
        columns: Vec<ColumnMeta>,
    },
    PageReady {
        query_id: QueryId,
        page: ResultPage,
        eof: bool,
        timing: PageTiming,
    },
    QueryCancelled {
        query_id: QueryId,
        cancel_sent_at: Instant,
        finished_at: Instant,
    },
    QueryError {
        query_id: QueryId,
        error: String,
    },
    TablesBenchResult {
        query_id: QueryId,
        table_count: usize,
        elapsed_ms: f64,
    },
}

/// Pure state machine protokol sesi (tanpa dependensi tokio/GPUI — fondasi model Quint & conformance test).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Executing {
        query_id: QueryId,
    },
    Streaming {
        query_id: QueryId,
        loaded_rows: usize,
        fetch_in_flight: bool,
        eof: bool,
    },
    Cancelling {
        query_id: QueryId,
    },
}

#[derive(Debug, Clone)]
pub struct SessionMachine {
    next_id: u64,
    state: SessionState,
}

impl Default for SessionMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionMachine {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            state: SessionState::Idle,
        }
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn active_query_id(&self) -> Option<QueryId> {
        match self.state {
            SessionState::Idle => None,
            SessionState::Executing { query_id }
            | SessionState::Streaming { query_id, .. }
            | SessionState::Cancelling { query_id } => Some(query_id),
        }
    }

    fn alloc_id(&mut self) -> QueryId {
        let id = QueryId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Mulai query baru (otomatis membatalkan/menggantikan query lama dengan QueryId baru).
    pub fn start_query(&mut self) -> QueryId {
        let query_id = self.alloc_id();
        self.state = SessionState::Executing { query_id };
        self.assert_invariants();
        query_id
    }

    /// Minta halaman berikutnya jika dan hanya jika sedang Streaming, tidak EOF, dan tidak ada fetch aktif.
    pub fn request_fetch_next(&mut self) -> Option<QueryId> {
        match &mut self.state {
            SessionState::Streaming {
                query_id,
                fetch_in_flight,
                eof,
                ..
            } if !*eof && !*fetch_in_flight => {
                *fetch_in_flight = true;
                let id = *query_id;
                self.assert_invariants();
                Some(id)
            }
            _ => None,
        }
    }

    /// Minta cancel dari Executing atau Streaming (yang belum EOF).
    pub fn request_cancel(&mut self) -> Option<QueryId> {
        let cancel_id = match self.state {
            SessionState::Executing { query_id } => Some(query_id),
            SessionState::Streaming {
                query_id,
                eof: false,
                ..
            } => Some(query_id),
            _ => None,
        };
        if let Some(query_id) = cancel_id {
            self.state = SessionState::Cancelling { query_id };
        }
        self.assert_invariants();
        cancel_id
    }

    /// Terapkan halaman baru dari worker. Mengembalikan `false` bila event basi (stale).
    pub fn on_page(&mut self, query_id: QueryId, row_count: usize, eof: bool) -> bool {
        let accepted = match self.state {
            SessionState::Executing { query_id: active } if active == query_id => {
                self.state = SessionState::Streaming {
                    query_id,
                    loaded_rows: row_count,
                    fetch_in_flight: false,
                    eof,
                };
                true
            }
            SessionState::Streaming {
                query_id: active,
                loaded_rows,
                ..
            } if active == query_id => {
                self.state = SessionState::Streaming {
                    query_id,
                    loaded_rows: loaded_rows + row_count,
                    fetch_in_flight: false,
                    eof,
                };
                true
            }
            // Race: saat Cancelling, server mungkin keburu mengirim EOF — selesaikan ke Idle tanpa deadlock.
            SessionState::Cancelling { query_id: active } if active == query_id && eof => {
                self.state = SessionState::Idle;
                false
            }
            _ => false,
        };
        self.assert_invariants();
        accepted
    }

    /// Terapkan event QueryCancelled. Mengembalikan `false` jika basi.
    pub fn on_cancelled(&mut self, query_id: QueryId) -> bool {
        let accepted = match self.state {
            SessionState::Cancelling { query_id: active }
            | SessionState::Executing { query_id: active }
            | SessionState::Streaming {
                query_id: active, ..
            } if active == query_id => {
                self.state = SessionState::Idle;
                true
            }
            _ => false,
        };
        self.assert_invariants();
        accepted
    }

    /// Terapkan event QueryError. Mengembalikan `false` jika basi.
    pub fn on_error(&mut self, query_id: QueryId) -> bool {
        let accepted = match self.state {
            SessionState::Executing { query_id: active }
            | SessionState::Streaming {
                query_id: active, ..
            }
            | SessionState::Cancelling { query_id: active }
                if active == query_id =>
            {
                self.state = SessionState::Idle;
                true
            }
            _ => false,
        };
        self.assert_invariants();
        accepted
    }

    /// Bersihkan hasil & reset sesi ke Idle dengan QueryId baru agar event lama tertolak.
    pub fn clear(&mut self) -> QueryId {
        let id = self.alloc_id();
        self.state = SessionState::Idle;
        self.assert_invariants();
        id
    }

    pub fn assert_invariants(&self) {
        if let SessionState::Streaming {
            fetch_in_flight,
            eof,
            ..
        } = self.state
        {
            debug_assert!(
                !(fetch_in_flight && eof),
                "Invariant violated: fetch_in_flight cannot be true when eof is true"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_streaming_prevents_double_fetch_and_finishes_at_eof() {
        let mut sm = SessionMachine::new();
        let q1 = sm.start_query();
        assert_eq!(sm.state(), &SessionState::Executing { query_id: q1 });

        assert!(sm.on_page(q1, 100, false));
        assert_eq!(
            sm.state(),
            &SessionState::Streaming {
                query_id: q1,
                loaded_rows: 100,
                fetch_in_flight: false,
                eof: false,
            }
        );

        assert_eq!(sm.request_fetch_next(), Some(q1));
        // Double fetch ditolak
        assert_eq!(sm.request_fetch_next(), None);

        assert!(sm.on_page(q1, 500, true));
        assert_eq!(
            sm.state(),
            &SessionState::Streaming {
                query_id: q1,
                loaded_rows: 600,
                fetch_in_flight: false,
                eof: true,
            }
        );
        // Setelah EOF tidak boleh fetch lagi maupun cancel
        assert_eq!(sm.request_fetch_next(), None);
        assert_eq!(sm.request_cancel(), None);
    }

    #[test]
    fn stale_query_events_are_ignored() {
        let mut sm = SessionMachine::new();
        let q1 = sm.start_query();
        let q2 = sm.start_query();
        assert_ne!(q1, q2);

        assert!(!sm.on_page(q1, 100, false));
        assert!(!sm.on_cancelled(q1));
        assert!(!sm.on_error(q1));
        assert_eq!(sm.state(), &SessionState::Executing { query_id: q2 });
    }

    #[test]
    fn cancel_race_with_eof_settles_to_idle() {
        let mut sm = SessionMachine::new();
        let q1 = sm.start_query();
        assert!(sm.on_page(q1, 100, false));
        assert_eq!(sm.request_cancel(), Some(q1));
        assert_eq!(sm.state(), &SessionState::Cancelling { query_id: q1 });

        // Server keburu kirim page terakhir + EOF sebelum cancel selesai
        assert!(!sm.on_page(q1, 50, true));
        assert_eq!(sm.state(), &SessionState::Idle);
    }

    #[test]
    fn cancel_during_executing_returns_to_idle() {
        let mut sm = SessionMachine::new();
        let q1 = sm.start_query();
        assert_eq!(sm.request_cancel(), Some(q1));
        assert!(sm.on_cancelled(q1));
        assert_eq!(sm.state(), &SessionState::Idle);
    }
}
