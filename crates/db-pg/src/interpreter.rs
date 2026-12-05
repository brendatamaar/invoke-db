//! Thin async `Effect` interpreters for `db_core::session` (`Q1`) and
//! `db_core::connection` (`Q3`).
//!
//! Both interpreters strictly follow the Sans-I/O boundary: they NEVER mutate
//! `SessionCore` or `ProfileCore` directly. Instead, they execute driver I/O for
//! emitted `Effect`s and return feedback `Input` events (and data payloads) for
//! the caller to feed back into `db_core::session::step` / `db_core::connection::step`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};
use db_core::connection::{ConnOwner, ProfileEffect, ProfileInput, SessionId};
use db_core::driver::{
    CancelHandle, ConnectionConfig, Credentials, DbDriver, DbError, DbSession, MetadataSession,
    QuerySchema,
};
use db_core::session::{QueryId, SessionEffect, SessionInput};
use db_core::storage::ResultPage;
use futures_util::FutureExt;

use crate::{INITIAL_PAGE_ROWS, NEXT_PAGE_ROWS};

/// Thread-safe slot holding the active session's [`CancelHandle`] so cancellation
/// can always fire out-of-band without awaiting a busy [`DbSession`].
#[derive(Clone, Default)]
pub struct CancelSlot {
    inner: Arc<Mutex<Option<Arc<dyn CancelHandle>>>>,
}

impl CancelSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, handle: Option<Arc<dyn CancelHandle>>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = handle;
    }

    pub fn get(&self) -> Option<Arc<dyn CancelHandle>> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clone()
    }

    /// Fire an out-of-band cancellation immediately if a session is connected.
    pub async fn cancel_now(&self) -> Result<(), DbError> {
        if let Some(handle) = self.get() {
            handle.cancel().await?;
        }
        Ok(())
    }
}

/// Data payloads produced while executing [`SessionEffect`]s.
#[derive(Debug)]
pub enum SessionDriverPayload {
    QueryResult {
        qid: QueryId,
        schema: Option<QuerySchema>,
        page: Option<ResultPage>,
        affected_rows: Option<u64>,
    },
    PageFetched {
        qid: QueryId,
        page: ResultPage,
    },
    QueryError {
        qid: QueryId,
        error: DbError,
    },
    SessionError(DbError),
}

/// Output returned by [`SessionEffectInterpreter::execute_effects`].
#[derive(Debug, Default)]
pub struct SessionEffectOutput {
    /// Feedback inputs to feed back into `db_core::session::step`.
    pub feedback: Vec<SessionInput>,
    /// Data payloads (result pages, schemas, affected rows, errors) for the UI/caller.
    pub payloads: Vec<SessionDriverPayload>,
}

/// Optional bounded channel bridge for forwarding [`SessionEffectOutput`] payloads
/// and feedback to a UI thread (e.g. GPUI foreground task) without polling.
pub struct SessionEventBridge {
    pub tx: Sender<SessionEffectOutput>,
    pub rx: Receiver<SessionEffectOutput>,
}

impl SessionEventBridge {
    pub fn bounded(capacity: usize) -> Self {
        let (tx, rx) = async_channel::bounded(capacity.max(1));
        Self { tx, rx }
    }
}

/// Thin async interpreter executing [`SessionEffect`]s against a [`DbDriver`].
pub struct SessionEffectInterpreter {
    driver: Arc<dyn DbDriver>,
    config: ConnectionConfig,
    creds: Credentials,
    initial_page_rows: usize,
    next_page_rows: usize,
    session: Option<Box<dyn DbSession>>,
    cancel_slot: CancelSlot,
}

impl SessionEffectInterpreter {
    pub fn new(driver: Arc<dyn DbDriver>, config: ConnectionConfig, creds: Credentials) -> Self {
        Self {
            driver,
            config,
            creds,
            initial_page_rows: INITIAL_PAGE_ROWS,
            next_page_rows: NEXT_PAGE_ROWS,
            session: None,
            cancel_slot: CancelSlot::new(),
        }
    }

    pub fn with_page_sizes(mut self, initial_page_rows: usize, next_page_rows: usize) -> Self {
        self.initial_page_rows = initial_page_rows.max(1);
        self.next_page_rows = next_page_rows.max(1);
        self
    }

    /// Attach an already-opened [`DbSession`] (for example, one opened by [`ProfileEffectInterpreter`]).
    pub fn attach_session(&mut self, session: Box<dyn DbSession>) {
        self.cancel_slot.set(Some(session.cancel_handle()));
        self.session = Some(session);
    }

    /// Return a cloneable [`CancelSlot`] so callers can dispatch out-of-band
    /// cancellation concurrently while [`Self::execute_effects`] is awaiting I/O.
    pub fn cancel_slot(&self) -> CancelSlot {
        self.cancel_slot.clone()
    }

    pub fn has_session(&self) -> bool {
        self.session.is_some()
    }

    /// Execute a batch of [`SessionEffect`]s produced by `db_core::session::step`.
    ///
    /// `sql` supplies the statement text whenever `effects` contains [`SessionEffect::StartQuery`].
    pub async fn execute_effects(
        &mut self,
        effects: &[SessionEffect],
        sql: Option<&str>,
    ) -> SessionEffectOutput {
        let mut out = SessionEffectOutput::default();

        for effect in effects {
            match *effect {
                SessionEffect::OpenSession => {
                    if self.session.is_none() {
                        match self.driver.open_session(&self.config, &self.creds).await {
                            Ok(sess) => {
                                self.cancel_slot.set(Some(sess.cancel_handle()));
                                self.session = Some(sess);
                            }
                            Err(err) => {
                                out.payloads.push(SessionDriverPayload::SessionError(err));
                                out.feedback.push(SessionInput::ConnectionLost);
                                break;
                            }
                        }
                    }
                }
                SessionEffect::CloseSession => {
                    self.cancel_slot.set(None);
                    if let Some(sess) = self.session.take() {
                        let _ = sess.close().await;
                    }
                }
                SessionEffect::StartQuery { qid, .. } => {
                    let Some(query_sql) = sql else {
                        out.payloads.push(SessionDriverPayload::QueryError {
                            qid,
                            error: DbError::Internal(
                                "StartQuery effect executed without SQL text".into(),
                            ),
                        });
                        out.feedback.push(SessionInput::ReceiveError(qid));
                        continue;
                    };
                    let Some(sess) = self.session.as_mut() else {
                        out.payloads.push(SessionDriverPayload::SessionError(
                            DbError::ConnectionFailed("session not connected".into()),
                        ));
                        out.feedback.push(SessionInput::ConnectionLost);
                        break;
                    };

                    match sess.execute_query(query_sql, self.initial_page_rows).await {
                        Ok(stmt_res) => {
                            if let Some(first_batch) = stmt_res.first_page {
                                let count = first_batch.page.row_count;
                                let eof = first_batch.eof;
                                out.payloads.push(SessionDriverPayload::QueryResult {
                                    qid,
                                    schema: stmt_res.schema,
                                    page: Some(first_batch.page),
                                    affected_rows: stmt_res.affected_rows,
                                });
                                out.feedback
                                    .push(SessionInput::ReceivePage { qid, count, eof });
                            } else {
                                out.payloads.push(SessionDriverPayload::QueryResult {
                                    qid,
                                    schema: stmt_res.schema,
                                    page: None,
                                    affected_rows: stmt_res.affected_rows,
                                });
                                out.feedback.push(SessionInput::ReceivePage {
                                    qid,
                                    count: 0,
                                    eof: true,
                                });
                            }
                        }
                        Err(DbError::Cancelled) => {
                            out.feedback.push(SessionInput::ReceiveCancelled(qid));
                        }
                        Err(err @ (DbError::ConnectionFailed(_) | DbError::Transport(_))) => {
                            self.cancel_slot.set(None);
                            self.session = None;
                            out.payloads.push(SessionDriverPayload::SessionError(err));
                            out.feedback.push(SessionInput::ConnectionLost);
                            break;
                        }
                        Err(err) => {
                            out.payloads
                                .push(SessionDriverPayload::QueryError { qid, error: err });
                            out.feedback.push(SessionInput::ReceiveError(qid));
                        }
                    }
                }
                SessionEffect::FetchNext(qid) => {
                    let Some(sess) = self.session.as_mut() else {
                        out.feedback.push(SessionInput::ConnectionLost);
                        break;
                    };
                    match sess.fetch_next_page(self.next_page_rows).await {
                        Ok(batch) => {
                            let count = batch.page.row_count;
                            let eof = batch.eof;
                            out.payloads.push(SessionDriverPayload::PageFetched {
                                qid,
                                page: batch.page,
                            });
                            out.feedback
                                .push(SessionInput::ReceivePage { qid, count, eof });
                        }
                        Err(DbError::Cancelled) => {
                            out.feedback.push(SessionInput::ReceiveCancelled(qid));
                        }
                        Err(err @ (DbError::ConnectionFailed(_) | DbError::Transport(_))) => {
                            self.cancel_slot.set(None);
                            self.session = None;
                            out.payloads.push(SessionDriverPayload::SessionError(err));
                            out.feedback.push(SessionInput::ConnectionLost);
                            break;
                        }
                        Err(err) => {
                            out.payloads
                                .push(SessionDriverPayload::QueryError { qid, error: err });
                            out.feedback.push(SessionInput::ReceiveError(qid));
                        }
                    }
                }
                SessionEffect::SendCancel(qid) => {
                    if let Err(err) = self.cancel_slot.cancel_now().await {
                        out.payloads.push(SessionDriverPayload::SessionError(err));
                    }
                    out.feedback.push(SessionInput::ReceiveCancelled(qid));
                }
                SessionEffect::ReleasePortal(_qid) => {
                    if let Some(sess) = self.session.as_mut()
                        && let Err(err) = sess.release_portal().await
                    {
                        out.payloads.push(SessionDriverPayload::SessionError(err));
                    }
                }
                SessionEffect::TxBegin => {
                    if let Some(sess) = self.session.as_mut()
                        && let Err(err) = sess.begin_tx().await
                    {
                        let lost = matches!(
                            err,
                            DbError::ConnectionFailed(_) | DbError::Transport(_)
                        );
                        out.payloads.push(SessionDriverPayload::SessionError(err));
                        if lost {
                            self.cancel_slot.set(None);
                            self.session = None;
                            out.feedback.push(SessionInput::ConnectionLost);
                            break;
                        }
                    }
                }
                SessionEffect::TxCommit => {
                    if let Some(sess) = self.session.as_mut()
                        && let Err(err) = sess.commit_tx().await
                    {
                        let lost = matches!(
                            err,
                            DbError::ConnectionFailed(_) | DbError::Transport(_)
                        );
                        out.payloads.push(SessionDriverPayload::SessionError(err));
                        if lost {
                            self.cancel_slot.set(None);
                            self.session = None;
                            out.feedback.push(SessionInput::ConnectionLost);
                            break;
                        }
                    }
                }
                SessionEffect::TxRollback => {
                    if let Some(sess) = self.session.as_mut()
                        && let Err(err) = sess.rollback_tx().await
                    {
                        let lost = matches!(
                            err,
                            DbError::ConnectionFailed(_) | DbError::Transport(_)
                        );
                        out.payloads.push(SessionDriverPayload::SessionError(err));
                        if lost {
                            self.cancel_slot.set(None);
                            self.session = None;
                            out.feedback.push(SessionInput::ConnectionLost);
                            break;
                        }
                    }
                }
                // UI-only notification effects are handled by the caller/UI layer.
                SessionEffect::AppendRows { .. }
                | SessionEffect::QueryFinished(_)
                | SessionEffect::QueryCancelled(_)
                | SessionEffect::QueryFailed(_)
                | SessionEffect::ShowClosePrompt
                | SessionEffect::HideClosePrompt
                | SessionEffect::TabClosed
                | SessionEffect::NotifyConnectionLost { .. } => {}
            }
        }

        out
    }

    /// Execute effects and push the resulting output into a [`SessionEventBridge`] sender.
    pub async fn execute_and_send(
        &mut self,
        effects: &[SessionEffect],
        sql: Option<&str>,
        tx: &Sender<SessionEffectOutput>,
    ) -> Result<(), async_channel::SendError<SessionEffectOutput>> {
        let output = self.execute_effects(effects, sql).boxed().await;
        tx.send(output).await
    }
}

/// Non-state-machine diagnostic events emitted by [`ProfileEffectInterpreter`].
#[derive(Debug)]
pub enum ProfileDriverEvent {
    ConnectionOpened(ConnOwner),
    ConnectionClosed(ConnOwner),
    ConnectionError { owner: ConnOwner, error: DbError },
    DisconnectRejected { active_sessions: usize },
    ActiveCountReported(usize),
    UnsupportedSshEffect(&'static str),
}

/// Output returned by [`ProfileEffectInterpreter::execute_effects`].
#[derive(Debug, Default)]
pub struct ProfileEffectOutput {
    /// Feedback inputs to feed back into `db_core::connection::step`.
    pub feedback: Vec<ProfileInput>,
    /// Driver lifecycle events for UI indicators / logging.
    pub events: Vec<ProfileDriverEvent>,
}

/// Thin async interpreter executing [`ProfileEffect`]s (Q3 direct connect,
/// metadata connection, and per-tab session lifecycle) against a [`DbDriver`].
pub struct ProfileEffectInterpreter {
    driver: Arc<dyn DbDriver>,
    config: ConnectionConfig,
    creds: Credentials,
    metadata_session: Option<Box<dyn MetadataSession>>,
    tab_sessions: HashMap<SessionId, Box<dyn DbSession>>,
    reported_active_count: usize,
}

impl ProfileEffectInterpreter {
    pub fn new(driver: Arc<dyn DbDriver>, config: ConnectionConfig, creds: Credentials) -> Self {
        Self {
            driver,
            config,
            creds,
            metadata_session: None,
            tab_sessions: HashMap::new(),
            reported_active_count: 0,
        }
    }

    pub fn has_metadata_session(&self) -> bool {
        self.metadata_session.is_some()
    }

    pub fn metadata_session_mut(&mut self) -> Option<&mut (dyn MetadataSession + 'static)> {
        self.metadata_session.as_deref_mut()
    }

    pub fn active_tab_session_count(&self) -> usize {
        self.tab_sessions.len()
    }

    pub fn tab_session_mut(&mut self, sid: SessionId) -> Option<&mut (dyn DbSession + 'static)> {
        self.tab_sessions.get_mut(&sid).map(Box::as_mut)
    }

    pub fn take_tab_session(&mut self, sid: SessionId) -> Option<Box<dyn DbSession>> {
        self.tab_sessions.remove(&sid)
    }

    pub fn reported_active_count(&self) -> usize {
        self.reported_active_count
    }

    /// Execute a batch of [`ProfileEffect`]s produced by `db_core::connection::step`.
    pub async fn execute_effects(&mut self, effects: &[ProfileEffect]) -> ProfileEffectOutput {
        let mut out = ProfileEffectOutput::default();
        let mut teardown_triggered = false;

        for effect in effects {
            match effect {
                ProfileEffect::OpenDbConnection(ConnOwner::MetadataConn) => {
                    match self
                        .driver
                        .open_metadata_session(&self.config, &self.creds)
                        .await
                    {
                        Ok(meta) => {
                            self.metadata_session = Some(meta);
                            out.events
                                .push(ProfileDriverEvent::ConnectionOpened(ConnOwner::MetadataConn));
                        }
                        Err(error) => {
                            out.events.push(ProfileDriverEvent::ConnectionError {
                                owner: ConnOwner::MetadataConn,
                                error,
                            });
                        }
                    }
                }
                ProfileEffect::OpenDbConnection(ConnOwner::SessionConn(sid)) => {
                    match self.driver.open_session(&self.config, &self.creds).await {
                        Ok(sess) => {
                            self.tab_sessions.insert(*sid, sess);
                            out.events.push(ProfileDriverEvent::ConnectionOpened(
                                ConnOwner::SessionConn(*sid),
                            ));
                        }
                        Err(error) => {
                            out.events.push(ProfileDriverEvent::ConnectionError {
                                owner: ConnOwner::SessionConn(*sid),
                                error,
                            });
                        }
                    }
                }
                ProfileEffect::CloseDbConnection(ConnOwner::MetadataConn) => {
                    self.metadata_session = None;
                    teardown_triggered = true;
                    out.events
                        .push(ProfileDriverEvent::ConnectionClosed(ConnOwner::MetadataConn));
                }
                ProfileEffect::CloseDbConnection(ConnOwner::SessionConn(sid)) => {
                    if let Some(sess) = self.tab_sessions.remove(sid) {
                        let _ = sess.close().await;
                    }
                    out.events.push(ProfileDriverEvent::ConnectionClosed(
                        ConnOwner::SessionConn(*sid),
                    ));
                }
                ProfileEffect::RejectDisconnect(active_sessions) => {
                    out.events.push(ProfileDriverEvent::DisconnectRejected {
                        active_sessions: *active_sessions,
                    });
                }
                ProfileEffect::NotifyProfileDropped(sids) => {
                    self.metadata_session = None;
                    for sid in sids {
                        self.tab_sessions.remove(sid);
                    }
                    self.tab_sessions.clear();
                }
                ProfileEffect::ReportActiveCount(count) => {
                    self.reported_active_count = *count;
                    out.events
                        .push(ProfileDriverEvent::ActiveCountReported(*count));
                }
                ProfileEffect::CloseSshTunnel => {
                    teardown_triggered = true;
                }
                ProfileEffect::StartSshHandshake => {
                    out.events
                        .push(ProfileDriverEvent::UnsupportedSshEffect("StartSshHandshake"));
                }
                ProfileEffect::PromptHostFingerprint(_)
                | ProfileEffect::PinHostKey(_)
                | ProfileEffect::ConfirmHostKey
                | ProfileEffect::AbortSshHandshake
                | ProfileEffect::NotifyHostKeyMismatch(_) => {}
            }
        }

        if teardown_triggered {
            out.feedback.push(ProfileInput::TeardownComplete);
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use db_core::connection::{
        ProfileCore, ProfileState, TransportKind, step as profile_step,
    };
    use db_core::driver::{BoxFuture, DbEngine, Endpoint, PageBatch, SslMode, StatementResult};
    use db_core::schema::{DatabaseInfo, ObjectKind, SchemaInfo, TableInfo};
    use db_core::session::{
        SessionCore, SessionMode, SessionState, TabState, step as session_step,
    };
    use db_core::storage::{ColumnData, ColumnMeta};
    use tokio::sync::Notify;

    use super::*;

    #[derive(Default)]
    struct FakeCounters {
        sessions_opened: AtomicUsize,
        sessions_closed: AtomicUsize,
        metadata_opened: AtomicUsize,
        cancels_invoked: AtomicUsize,
        portals_released: AtomicUsize,
        tx_begins: AtomicUsize,
        tx_commits: AtomicUsize,
        tx_rollbacks: AtomicUsize,
    }

    struct FakeDriver {
        counters: Arc<FakeCounters>,
        total_rows: usize,
        block_on_slow: bool,
        slow_started: Arc<Notify>,
    }

    impl FakeDriver {
        fn new(total_rows: usize) -> Self {
            Self {
                counters: Arc::new(FakeCounters::default()),
                total_rows,
                block_on_slow: false,
                slow_started: Arc::new(Notify::new()),
            }
        }

        fn with_slow_blocking(mut self) -> Self {
            self.block_on_slow = true;
            self
        }
    }

    struct FakeCancelHandle {
        cancelled: Arc<AtomicBool>,
        notify: Arc<Notify>,
        counters: Arc<FakeCounters>,
    }

    impl CancelHandle for FakeCancelHandle {
        fn cancel(&self) -> BoxFuture<'_, Result<(), DbError>> {
            Box::pin(async move {
                self.counters.cancels_invoked.fetch_add(1, Ordering::SeqCst);
                self.cancelled.store(true, Ordering::SeqCst);
                self.notify.notify_waiters();
                Ok(())
            })
        }
    }

    struct FakeSession {
        counters: Arc<FakeCounters>,
        total_rows: usize,
        cursor: usize,
        portal_open: bool,
        in_tx: bool,
        block_on_slow: bool,
        slow_started: Arc<Notify>,
        cancelled: Arc<AtomicBool>,
        cancel_notify: Arc<Notify>,
    }

    impl FakeSession {
        fn build_page(start: usize, count: usize) -> ResultPage {
            let mut ids = ColumnData::new_int64(count);
            for i in start..(start + count) {
                ids.push_i64(Some(i as i64));
            }
            ResultPage {
                row_count: count,
                columns: vec![ids],
            }
        }
    }

    impl DbSession for FakeSession {
        fn engine(&self) -> DbEngine {
            DbEngine::Postgres
        }

        fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
            Arc::new(FakeCancelHandle {
                cancelled: Arc::clone(&self.cancelled),
                notify: Arc::clone(&self.cancel_notify),
                counters: Arc::clone(&self.counters),
            })
        }

        fn execute_query<'a>(
            &'a mut self,
            sql: &'a str,
            initial_page_size: usize,
        ) -> BoxFuture<'a, Result<StatementResult, DbError>> {
            Box::pin(async move {
                self.cancelled.store(false, Ordering::SeqCst);
                if self.block_on_slow && sql.contains("pg_sleep") {
                    self.slow_started.notify_one();
                    while !self.cancelled.load(Ordering::SeqCst) {
                        self.cancel_notify.notified().await;
                    }
                    return Err(DbError::Cancelled);
                }

                if sql.trim_start().to_ascii_uppercase().starts_with("INSERT") {
                    return Ok(StatementResult {
                        affected_rows: Some(3),
                        schema: None,
                        first_page: None,
                    });
                }

                self.cursor = 0;
                let count = initial_page_size.min(self.total_rows);
                let page = Self::build_page(0, count);
                self.cursor += count;
                let eof = self.cursor >= self.total_rows;
                self.portal_open = !eof;

                Ok(StatementResult {
                    affected_rows: None,
                    schema: Some(QuerySchema {
                        columns: vec![ColumnMeta {
                            name: "id".into(),
                            type_name: "int8".into(),
                            type_oid: 20,
                        }],
                    }),
                    first_page: Some(PageBatch { page, eof }),
                })
            })
        }

        fn fetch_next_page<'a>(
            &'a mut self,
            page_size: usize,
        ) -> BoxFuture<'a, Result<PageBatch, DbError>> {
            Box::pin(async move {
                if self.cancelled.load(Ordering::SeqCst) {
                    self.portal_open = false;
                    return Err(DbError::Cancelled);
                }
                let remaining = self.total_rows.saturating_sub(self.cursor);
                let count = page_size.min(remaining);
                let page = Self::build_page(self.cursor, count);
                self.cursor += count;
                let eof = self.cursor >= self.total_rows;
                if eof {
                    self.portal_open = false;
                }
                Ok(PageBatch { page, eof })
            })
        }

        fn release_portal<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move {
                self.portal_open = false;
                self.counters
                    .portals_released
                    .fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn begin_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move {
                self.in_tx = true;
                self.counters.tx_begins.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn commit_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move {
                self.in_tx = false;
                self.counters.tx_commits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn rollback_tx<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move {
                self.in_tx = false;
                self.counters.tx_rollbacks.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn ping<'a>(&'a mut self) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move { Ok(()) })
        }

        fn close<'a>(self: Box<Self>) -> BoxFuture<'a, Result<(), DbError>> {
            Box::pin(async move {
                self.counters
                    .sessions_closed
                    .fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct FakeMetadataSession;

    impl MetadataSession for FakeMetadataSession {
        fn load_databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<DatabaseInfo>, DbError>> {
            Box::pin(async move {
                Ok(vec![DatabaseInfo {
                    name: "app".into(),
                    schemas: vec!["public".into()],
                }])
            })
        }

        fn load_schemas<'a>(
            &'a mut self,
            _database: &'a str,
        ) -> BoxFuture<'a, Result<Vec<SchemaInfo>, DbError>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn load_tables<'a>(
            &'a mut self,
            _schema: &'a str,
        ) -> BoxFuture<'a, Result<Vec<TableInfo>, DbError>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn load_ddl<'a>(
            &'a mut self,
            _schema: &'a str,
            _object_name: &'a str,
            _kind: ObjectKind,
        ) -> BoxFuture<'a, Result<String, DbError>> {
            Box::pin(async move { Ok(String::new()) })
        }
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
            Box::pin(async move {
                self.counters
                    .sessions_opened
                    .fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(FakeSession {
                    counters: Arc::clone(&self.counters),
                    total_rows: self.total_rows,
                    cursor: 0,
                    portal_open: false,
                    in_tx: false,
                    block_on_slow: self.block_on_slow,
                    slow_started: Arc::clone(&self.slow_started),
                    cancelled: Arc::new(AtomicBool::new(false)),
                    cancel_notify: Arc::new(Notify::new()),
                }) as Box<dyn DbSession>)
            })
        }

        fn open_metadata_session<'a>(
            &'a self,
            _config: &'a ConnectionConfig,
            _creds: &'a Credentials,
        ) -> BoxFuture<'a, Result<Box<dyn MetadataSession>, DbError>> {
            Box::pin(async move {
                self.counters
                    .metadata_opened
                    .fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(FakeMetadataSession) as Box<dyn MetadataSession>)
            })
        }
    }

    fn sample_config() -> ConnectionConfig {
        ConnectionConfig {
            engine: DbEngine::Postgres,
            endpoint: Some(Endpoint::new("127.0.0.1", 5432)),
            file_path: None,
            database: "app".into(),
            username: "postgres".into(),
            ssl_mode: SslMode::Disable,
            connect_timeout_ms: 5_000,
            read_only: false,
        }
    }

    #[tokio::test]
    async fn q1_lazy_session_open_portal_streaming_and_close() {
        let driver = Arc::new(FakeDriver::new(750));
        let counters = Arc::clone(&driver.counters);
        let mut interp =
            SessionEffectInterpreter::new(driver, sample_config(), Credentials::default());
        let mut core = SessionCore::closed();

        // 1. OpenTab must be lazy: zero sessions opened.
        let (next, effs) = session_step(&core, SessionInput::OpenTab(SessionMode::AutoCommit));
        core = next;
        let out = interp.execute_effects(&effs, None).await;
        assert!(out.feedback.is_empty());
        assert_eq!(counters.sessions_opened.load(Ordering::SeqCst), 0);
        assert!(!interp.has_session());

        // 2. First ExecuteQuery lazily opens session + fetches initial 100 rows.
        let (next, effs) = session_step(&core, SessionInput::ExecuteQuery);
        core = next;
        let out = interp.execute_effects(&effs, Some("SELECT id FROM t")).await;
        assert_eq!(counters.sessions_opened.load(Ordering::SeqCst), 1);
        assert_eq!(
            out.feedback,
            vec![SessionInput::ReceivePage {
                qid: QueryId(1),
                count: 100,
                eof: false
            }]
        );
        for fb in out.feedback {
            let (next, effs) = session_step(&core, fb);
            core = next;
            let _ = interp.execute_effects(&effs, None).await;
        }
        assert!(matches!(core.session, SessionState::StreamingReadOnly(_)));
        assert_eq!(core.grid.rows, 100);

        // 3. FetchNext -> 500 rows (total 600, not EOF yet).
        let (next, effs) = session_step(&core, SessionInput::RequestFetchNext);
        core = next;
        let out = interp.execute_effects(&effs, None).await;
        assert_eq!(
            out.feedback,
            vec![SessionInput::ReceivePage {
                qid: QueryId(1),
                count: 500,
                eof: false
            }]
        );
        for fb in out.feedback {
            let (next, effs) = session_step(&core, fb);
            core = next;
            let _ = interp.execute_effects(&effs, None).await;
        }
        assert_eq!(core.grid.rows, 600);

        // 4. FetchNext -> final 150 rows (EOF), settles to Idle + ReleasePortal.
        let (next, effs) = session_step(&core, SessionInput::RequestFetchNext);
        core = next;
        let out = interp.execute_effects(&effs, None).await;
        assert_eq!(
            out.feedback,
            vec![SessionInput::ReceivePage {
                qid: QueryId(1),
                count: 150,
                eof: true
            }]
        );
        for fb in out.feedback {
            let (next, effs) = session_step(&core, fb);
            core = next;
            let _ = interp.execute_effects(&effs, None).await;
        }
        assert_eq!(core.session, SessionState::Idle);
        assert_eq!(core.grid.rows, 750);
        assert_eq!(counters.portals_released.load(Ordering::SeqCst), 1);

        // 5. Non-SELECT DML settles cleanly with affected_rows and 0 grid rows.
        let (next, effs) = session_step(&core, SessionInput::ExecuteQuery);
        core = next;
        let out = interp
            .execute_effects(&effs, Some("INSERT INTO t VALUES (1), (2), (3)"))
            .await;
        assert!(matches!(
            out.payloads.as_slice(),
            [SessionDriverPayload::QueryResult {
                affected_rows: Some(3),
                schema: None,
                page: None,
                ..
            }]
        ));
        for fb in out.feedback {
            let (next, effs) = session_step(&core, fb);
            core = next;
            let _ = interp.execute_effects(&effs, None).await;
        }
        assert_eq!(core.session, SessionState::Idle);

        // 6. Close tab closes session cleanly.
        let (next, effs) = session_step(&core, SessionInput::RequestCloseTab);
        core = next;
        let _ = interp.execute_effects(&effs, None).await;
        assert_eq!(core.tab, TabState::Closed);
        assert!(!interp.has_session());
        assert_eq!(counters.sessions_closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn q1_out_of_band_cancel_unblocks_in_flight_query() {
        let driver = Arc::new(FakeDriver::new(1000).with_slow_blocking());
        let counters = Arc::clone(&driver.counters);
        let slow_started = Arc::clone(&driver.slow_started);

        let mut interp =
            SessionEffectInterpreter::new(driver, sample_config(), Credentials::default());
        let cancel_slot = interp.cancel_slot();
        let bridge = SessionEventBridge::bounded(8);

        let (core, _) = session_step(&SessionCore::closed(), SessionInput::OpenTab(SessionMode::AutoCommit));
        let (core, effs) = session_step(&core, SessionInput::ExecuteQuery);

        let tx = bridge.tx.clone();
        let worker = tokio::spawn(async move {
            interp
                .execute_and_send(&effs, Some("SELECT pg_sleep(30)"), &tx)
                .await
                .unwrap();
            interp
        });

        // Wait until the fake query is actively blocked inside execute_query.
        tokio::time::timeout(Duration::from_secs(2), slow_started.notified())
            .await
            .expect("query started");

        // Trigger out-of-band cancel while the session actor is busy!
        let (core, cancel_effs) = session_step(&core, SessionInput::RequestCancel);
        assert_eq!(cancel_effs, vec![SessionEffect::SendCancel(QueryId(1))]);
        cancel_slot.cancel_now().await.unwrap();

        let out = tokio::time::timeout(Duration::from_secs(2), bridge.rx.recv())
            .await
            .expect("query settled promptly after cancel")
            .unwrap();
        assert_eq!(out.feedback, vec![SessionInput::ReceiveCancelled(QueryId(1))]);

        let mut interp = worker.await.unwrap();
        let (core, settle_effs) = session_step(&core, out.feedback[0]);
        assert_eq!(core.session, SessionState::Idle);
        let _ = interp.execute_effects(&settle_effs, None).await;
        assert_eq!(counters.cancels_invoked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn q3_profile_effect_interpreter_lifecycle() {
        let driver = Arc::new(FakeDriver::new(10));
        let counters = Arc::clone(&driver.counters);
        let mut interp =
            ProfileEffectInterpreter::new(driver, sample_config(), Credentials::default());

        let mut core = ProfileCore::initial();
        let (next, effs) = profile_step(&core, ProfileInput::AppStart);
        core = next;
        assert!(effs.is_empty());

        let (next, effs) = profile_step(&core, ProfileInput::ConnectProfile(TransportKind::Direct));
        core = next;
        let _ = interp.execute_effects(&effs).await;
        assert_eq!(core.profile_state, ProfileState::Connected);
        assert_eq!(counters.metadata_opened.load(Ordering::SeqCst), 0);

        // Open metadata conn + 2 tab sessions.
        for input in [
            ProfileInput::OpenMetadataConn,
            ProfileInput::OpenTabSession(SessionId(1)),
            ProfileInput::OpenTabSession(SessionId(2)),
        ] {
            let (next, effs) = profile_step(&core, input);
            core = next;
            let _ = interp.execute_effects(&effs).await;
        }
        assert!(interp.has_metadata_session());
        assert_eq!(interp.active_tab_session_count(), 2);
        assert_eq!(interp.reported_active_count(), 3);
        assert_eq!(counters.metadata_opened.load(Ordering::SeqCst), 1);
        assert_eq!(counters.sessions_opened.load(Ordering::SeqCst), 2);

        // Disconnect refused while tab sessions are active.
        let (next, effs) = profile_step(&core, ProfileInput::RequestDisconnectProfile);
        core = next;
        let out = interp.execute_effects(&effs).await;
        assert_eq!(core.profile_state, ProfileState::Connected);
        assert!(matches!(
            out.events.as_slice(),
            [ProfileDriverEvent::DisconnectRejected { active_sessions: 2 }]
        ));

        // Close both tab sessions, then disconnect cleanly.
        for sid in [SessionId(1), SessionId(2)] {
            let (next, effs) = profile_step(&core, ProfileInput::CloseTabSession(sid));
            core = next;
            let _ = interp.execute_effects(&effs).await;
        }
        assert_eq!(interp.active_tab_session_count(), 0);
        assert_eq!(interp.reported_active_count(), 1);
        assert_eq!(counters.sessions_closed.load(Ordering::SeqCst), 2);

        let (next, effs) = profile_step(&core, ProfileInput::RequestDisconnectProfile);
        core = next;
        assert_eq!(core.profile_state, ProfileState::Closing);
        let out = interp.execute_effects(&effs).await;
        assert!(!interp.has_metadata_session());
        assert_eq!(interp.reported_active_count(), 0);
        assert_eq!(out.feedback, vec![ProfileInput::TeardownComplete]);

        for fb in out.feedback {
            let (next, _) = profile_step(&core, fb);
            core = next;
        }
        assert_eq!(core.profile_state, ProfileState::Disconnected);
    }
}
