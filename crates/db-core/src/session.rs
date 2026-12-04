//! Q1 Sans-I/O session and tab lifecycle state machine.
//!
//! 1-to-1 translation of `specs/quint/session.qnt` (`coreStep` and its
//! helpers). [`step`] is a total, pure function: every input is accepted in
//! every state, and inputs that are meaningless in the current state are
//! no-ops (same state, no effects).
//!
//! Only deviation from the model: [`SessionCore::next_qid`] is unbounded. The
//! Quint `MAX_QID` bound is an enabling condition on the model's
//! `executeQuery` action (it keeps Apalache's maps finite); it is not part of
//! `coreStep`, so no trace depends on it.

use serde::{Deserialize, Serialize};

/// Identifier of one query issued by a tab. `QueryId::NONE` (0) means "no query".
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct QueryId(pub u64);

impl QueryId {
    /// "No query" sentinel (Quint `0`).
    pub const NONE: Self = Self(0);

    /// The next query id.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Commit mode chosen for the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionMode {
    AutoCommit,
    ManualCommit,
}

/// Lifecycle of the editor tab itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TabState {
    Open,
    ClosePromptPending,
    Closed,
}

/// Read-only portal being streamed outside a user transaction.
///
/// An EOF page settles the query immediately, so `eof` is never observed
/// `true` in an active cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamCursor {
    pub qid: QueryId,
    pub loaded: usize,
    pub fetch_in_flight: bool,
    pub eof: bool,
}

/// Query currently running inside an explicit user transaction
/// (Quint `TxInfo` with `hasActiveQuery == true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TxQuery {
    pub qid: QueryId,
    pub streaming: bool,
    pub loaded: usize,
    pub fetch_in_flight: bool,
    pub eof: bool,
}

impl TxQuery {
    /// Quint `txActive(q)`: freshly started, nothing streamed yet.
    fn started(qid: QueryId) -> Self {
        Self {
            qid,
            streaming: false,
            loaded: 0,
            fetch_in_flight: false,
            eof: false,
        }
    }
}

/// A cancel request is outstanding for `qid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CancelInfo {
    pub qid: QueryId,
    /// The cancelled query ran inside a user transaction (return to it on settle).
    pub return_to_tx: bool,
}

/// State of the per-tab DB session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionState {
    Idle,
    Executing {
        qid: QueryId,
    },
    StreamingReadOnly(StreamCursor),
    /// `active: None` is Quint `TX_IDLE` (`hasActiveQuery == false`, all fields normalised).
    InTransaction {
        active: Option<TxQuery>,
    },
    Cancelling(CancelInfo),
    Disconnected,
}

/// Quint `TX_IDLE`.
const TX_IDLE: SessionState = SessionState::InTransaction { active: None };

/// Quint `txActive(q)`.
fn tx_active(qid: QueryId) -> SessionState {
    SessionState::InTransaction {
        active: Some(TxQuery::started(qid)),
    }
}

/// Rows visible in the result grid of this tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct GridState {
    pub qid: QueryId,
    pub rows: usize,
}

/// Quint `EMPTY_GRID`.
const EMPTY_GRID: GridState = GridState {
    qid: QueryId::NONE,
    rows: 0,
};

/// Pure core state of one tab slot (Quint `CoreState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCore {
    pub tab: TabState,
    pub mode: SessionMode,
    pub session: SessionState,
    pub session_connected: bool,
    pub next_qid: QueryId,
    pub grid: GridState,
}

impl SessionCore {
    /// The core state of a tab slot before any tab is opened (Quint `CLOSED_CORE`).
    #[must_use]
    pub fn closed() -> Self {
        Self {
            tab: TabState::Closed,
            mode: SessionMode::AutoCommit,
            session: SessionState::Idle,
            session_connected: false,
            next_qid: QueryId(1),
            grid: EMPTY_GRID,
        }
    }
}

impl Default for SessionCore {
    fn default() -> Self {
        Self::closed()
    }
}

/// User commands and driver events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionInput {
    OpenTab(SessionMode),
    SetMode(SessionMode),
    ExecuteQuery,
    ReceivePage {
        qid: QueryId,
        count: usize,
        eof: bool,
    },
    RequestFetchNext,
    RequestCancel,
    ReceiveCancelled(QueryId),
    ReceiveError(QueryId),
    BeginTx,
    CommitTx,
    RollbackTx,
    RequestCloseTab,
    ConfirmCloseCommit,
    ConfirmCloseRollback,
    CancelClosePrompt,
    ConnectionLost,
    Reconnect,
}

/// Commands for the thin async interpreter / UI.
///
/// Terminal effects (exactly one per [`QueryId`]): `QueryFinished`,
/// `QueryCancelled`, `QueryFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEffect {
    /// Connect the per-tab session (lazy).
    OpenSession,
    /// Drop the per-tab session connection.
    CloseSession,
    /// `in_tx == false`: autocommit (portal in internal `BEGIN READ ONLY`); clears the grid.
    StartQuery {
        qid: QueryId,
        in_tx: bool,
    },
    /// Fetch the next page from the portal.
    FetchNext(QueryId),
    /// Out-of-band cancel.
    SendCancel(QueryId),
    /// Close the portal (+ ROLLBACK the internal READ ONLY tx, if any).
    ReleasePortal(QueryId),
    /// Push a result page into the grid.
    AppendRows {
        qid: QueryId,
        count: usize,
    },
    TxBegin,
    TxCommit,
    TxRollback,
    QueryFinished(QueryId),
    QueryCancelled(QueryId),
    QueryFailed(QueryId),
    ShowClosePrompt,
    HideClosePrompt,
    TabClosed,
    /// `tx_lost`: an explicit user transaction was lost.
    NotifyConnectionLost {
        tx_lost: bool,
    },
}

type StepResult = (SessionCore, Vec<SessionEffect>);

// =============================================================================
// Pure helpers
// =============================================================================

/// `QueryId` currently owned by the session (`NONE` = none). Events for any
/// other qid are stale.
fn active_qid(ss: &SessionState) -> QueryId {
    match ss {
        SessionState::Executing { qid } => *qid,
        SessionState::StreamingReadOnly(st) => st.qid,
        SessionState::InTransaction { active } => active.map_or(QueryId::NONE, |t| t.qid),
        SessionState::Cancelling(c) => c.qid,
        SessionState::Idle | SessionState::Disconnected => QueryId::NONE,
    }
}

/// An explicit user transaction is open (closing the tab must prompt).
fn is_user_tx_open(ss: &SessionState) -> bool {
    match ss {
        SessionState::InTransaction { .. } => true,
        SessionState::Cancelling(c) => c.return_to_tx,
        _ => false,
    }
}

fn noop(s: &SessionCore) -> StepResult {
    (s.clone(), Vec::new())
}

/// Session state the query returns to once it settles.
fn settled_session(ss: &SessionState) -> SessionState {
    match ss {
        SessionState::InTransaction { .. } => TX_IDLE,
        SessionState::Cancelling(c) if c.return_to_tx => TX_IDLE,
        _ => SessionState::Idle,
    }
}

/// Settle the active query `q` with exactly one terminal effect.
fn settle(s: &SessionCore, q: QueryId, terminal: SessionEffect) -> StepResult {
    (
        SessionCore {
            session: settled_session(&s.session),
            ..s.clone()
        },
        vec![SessionEffect::ReleasePortal(q), terminal],
    )
}

/// Settle on an EOF page: append its rows, then release + exactly one terminal.
fn settle_with_rows(
    s: &SessionCore,
    app: SessionEffect,
    q: QueryId,
    terminal: SessionEffect,
) -> StepResult {
    (
        SessionCore {
            session: settled_session(&s.session),
            ..s.clone()
        },
        vec![app, SessionEffect::ReleasePortal(q), terminal],
    )
}

/// Effects that abort the active query when the tab/session is torn down.
fn abort_active(ss: &SessionState) -> Vec<SessionEffect> {
    use SessionEffect::{QueryCancelled, ReleasePortal, SendCancel};
    let with_cancel = |q| vec![SendCancel(q), ReleasePortal(q), QueryCancelled(q)];
    let without_cancel = |q| vec![ReleasePortal(q), QueryCancelled(q)];
    match ss {
        SessionState::Executing { qid } => with_cancel(*qid),
        SessionState::StreamingReadOnly(st) => {
            if st.fetch_in_flight {
                with_cancel(st.qid)
            } else {
                without_cancel(st.qid)
            }
        }
        SessionState::InTransaction { active } => match active {
            None => Vec::new(),
            Some(t) if !t.streaming || t.fetch_in_flight => with_cancel(t.qid),
            Some(t) => without_cancel(t.qid),
        },
        SessionState::Cancelling(c) => without_cancel(c.qid),
        SessionState::Idle | SessionState::Disconnected => Vec::new(),
    }
}

/// Tear the tab down. `tx_effect` = `TxCommit` / `TxRollback` when a user tx is open.
fn close_now(s: &SessionCore, tx_effect: Option<SessionEffect>) -> StepResult {
    let mut effects = abort_active(&s.session);
    if let Some(e) = tx_effect {
        effects.push(e);
    }
    if s.session_connected {
        effects.push(SessionEffect::CloseSession);
    }
    effects.push(SessionEffect::TabClosed);
    (
        SessionCore {
            tab: TabState::Closed,
            session: SessionState::Idle,
            session_connected: false,
            grid: EMPTY_GRID,
            ..s.clone()
        },
        effects,
    )
}

// =============================================================================
// Per-input handlers
// =============================================================================

fn on_open_tab(s: &SessionCore, m: SessionMode) -> StepResult {
    if s.tab != TabState::Closed {
        return noop(s);
    }
    (
        SessionCore {
            tab: TabState::Open,
            mode: m,
            session: SessionState::Idle,
            session_connected: false,
            next_qid: s.next_qid,
            grid: EMPTY_GRID,
        },
        Vec::new(),
    )
}

fn on_set_mode(s: &SessionCore, m: SessionMode) -> StepResult {
    if s.tab != TabState::Open {
        return noop(s);
    }
    match s.session {
        SessionState::Idle | SessionState::Disconnected => (
            SessionCore {
                mode: m,
                ..s.clone()
            },
            Vec::new(),
        ),
        _ => noop(s),
    }
}

fn on_execute(s: &SessionCore) -> StepResult {
    use SessionEffect::{OpenSession, QueryCancelled, ReleasePortal, StartQuery, TxBegin};
    if s.tab != TabState::Open {
        return noop(s);
    }
    let q = s.next_qid;
    let started = |session: SessionState| SessionCore {
        next_qid: q.next(),
        session_connected: true,
        grid: GridState { qid: q, rows: 0 },
        session,
        ..s.clone()
    };
    match &s.session {
        SessionState::Idle => {
            // Lazy session open: OpenSession only on the first query of the tab.
            let mut effects = Vec::with_capacity(3);
            if !s.session_connected {
                effects.push(OpenSession);
            }
            if s.mode == SessionMode::ManualCommit {
                effects.push(TxBegin);
                effects.push(StartQuery {
                    qid: q,
                    in_tx: true,
                });
                (started(tx_active(q)), effects)
            } else {
                effects.push(StartQuery {
                    qid: q,
                    in_tx: false,
                });
                (started(SessionState::Executing { qid: q }), effects)
            }
        }
        // Supersede an idle portal: release it, settle old qid, start new.
        SessionState::StreamingReadOnly(st) => {
            if st.fetch_in_flight {
                noop(s)
            } else {
                (
                    started(SessionState::Executing { qid: q }),
                    vec![
                        ReleasePortal(st.qid),
                        QueryCancelled(st.qid),
                        StartQuery {
                            qid: q,
                            in_tx: false,
                        },
                    ],
                )
            }
        }
        SessionState::InTransaction { active } => match active {
            None => (
                started(tx_active(q)),
                vec![StartQuery {
                    qid: q,
                    in_tx: true,
                }],
            ),
            Some(t) if t.streaming && !t.fetch_in_flight => (
                started(tx_active(q)),
                vec![
                    ReleasePortal(t.qid),
                    QueryCancelled(t.qid),
                    StartQuery {
                        qid: q,
                        in_tx: true,
                    },
                ],
            ),
            Some(_) => noop(s),
        },
        // Executing / Cancelling: server busy -> ignored. Disconnected: needs Reconnect.
        SessionState::Executing { .. }
        | SessionState::Cancelling(_)
        | SessionState::Disconnected => noop(s),
    }
}

fn on_page(s: &SessionCore, qid: QueryId, count: usize, eof: bool) -> StepResult {
    if qid == QueryId::NONE || qid != active_qid(&s.session) {
        return noop(s); // stale
    }
    let app = SessionEffect::AppendRows { qid, count };
    let s1 = SessionCore {
        grid: GridState {
            rows: s.grid.rows + count,
            ..s.grid
        },
        ..s.clone()
    };
    match &s.session {
        SessionState::Executing { qid: q } => {
            if eof {
                settle_with_rows(&s1, app, *q, SessionEffect::QueryFinished(*q))
            } else {
                (
                    SessionCore {
                        session: SessionState::StreamingReadOnly(StreamCursor {
                            qid: *q,
                            loaded: count,
                            fetch_in_flight: false,
                            eof: false,
                        }),
                        ..s1
                    },
                    vec![app],
                )
            }
        }
        SessionState::StreamingReadOnly(st) => {
            if !st.fetch_in_flight {
                noop(s) // unsolicited page: ignore
            } else if eof {
                settle_with_rows(&s1, app, st.qid, SessionEffect::QueryFinished(st.qid))
            } else {
                (
                    SessionCore {
                        session: SessionState::StreamingReadOnly(StreamCursor {
                            loaded: st.loaded + count,
                            fetch_in_flight: false,
                            ..*st
                        }),
                        ..s1
                    },
                    vec![app],
                )
            }
        }
        SessionState::InTransaction { active } => {
            // `qid == active_qid` and `qid != NONE` imply an active query.
            let Some(t) = active else { return noop(s) };
            if t.streaming && !t.fetch_in_flight {
                noop(s) // unsolicited page: ignore
            } else if eof {
                settle_with_rows(&s1, app, t.qid, SessionEffect::QueryFinished(t.qid))
            } else {
                (
                    SessionCore {
                        session: SessionState::InTransaction {
                            active: Some(TxQuery {
                                streaming: true,
                                loaded: t.loaded + count,
                                fetch_in_flight: false,
                                ..*t
                            }),
                        },
                        ..s1
                    },
                    vec![app],
                )
            }
        }
        // Cancel/EOF race: rows that already arrived are shown; EOF wins and
        // settles the query as Finished (a late Cancelled is then stale).
        SessionState::Cancelling(c) => {
            if eof {
                settle_with_rows(&s1, app, c.qid, SessionEffect::QueryFinished(c.qid))
            } else {
                (s1, vec![app])
            }
        }
        SessionState::Idle | SessionState::Disconnected => noop(s),
    }
}

fn on_fetch_next(s: &SessionCore) -> StepResult {
    if s.tab != TabState::Open {
        return noop(s);
    }
    match &s.session {
        SessionState::StreamingReadOnly(st) => {
            if st.fetch_in_flight || st.eof {
                noop(s)
            } else {
                (
                    SessionCore {
                        session: SessionState::StreamingReadOnly(StreamCursor {
                            fetch_in_flight: true,
                            ..*st
                        }),
                        ..s.clone()
                    },
                    vec![SessionEffect::FetchNext(st.qid)],
                )
            }
        }
        SessionState::InTransaction { active: Some(t) } => {
            if !t.streaming || t.fetch_in_flight || t.eof {
                noop(s)
            } else {
                (
                    SessionCore {
                        session: SessionState::InTransaction {
                            active: Some(TxQuery {
                                fetch_in_flight: true,
                                ..*t
                            }),
                        },
                        ..s.clone()
                    },
                    vec![SessionEffect::FetchNext(t.qid)],
                )
            }
        }
        _ => noop(s),
    }
}

fn on_cancel(s: &SessionCore) -> StepResult {
    if s.tab != TabState::Open {
        return noop(s);
    }
    let cancelling = |qid: QueryId, return_to_tx: bool| {
        (
            SessionCore {
                session: SessionState::Cancelling(CancelInfo { qid, return_to_tx }),
                ..s.clone()
            },
            vec![SessionEffect::SendCancel(qid)],
        )
    };
    match &s.session {
        SessionState::Executing { qid } => cancelling(*qid, false),
        SessionState::StreamingReadOnly(st) => cancelling(st.qid, false),
        SessionState::InTransaction { active: Some(t) } => cancelling(t.qid, true),
        // Already Cancelling: a second click must NOT send a second cancel.
        _ => noop(s),
    }
}

/// Cancelled / Error from the driver for the active query (any active state:
/// covers solicited cancels, `statement_timeout` and admin cancels).
fn on_query_outcome(s: &SessionCore, q: QueryId, terminal: SessionEffect) -> StepResult {
    if q == QueryId::NONE || q != active_qid(&s.session) {
        noop(s) // stale / duplicate
    } else {
        settle(s, q, terminal)
    }
}

fn on_begin(s: &SessionCore) -> StepResult {
    if s.tab == TabState::Open && s.session == SessionState::Idle && s.session_connected {
        (
            SessionCore {
                session: TX_IDLE,
                ..s.clone()
            },
            vec![SessionEffect::TxBegin],
        )
    } else {
        noop(s)
    }
}

fn on_end_tx(s: &SessionCore, effect: SessionEffect) -> StepResult {
    if s.tab == TabState::Open && s.session == TX_IDLE {
        (
            SessionCore {
                session: SessionState::Idle,
                ..s.clone()
            },
            vec![effect],
        )
    } else {
        noop(s)
    }
}

fn on_request_close(s: &SessionCore) -> StepResult {
    if s.tab != TabState::Open {
        noop(s)
    } else if is_user_tx_open(&s.session) {
        (
            SessionCore {
                tab: TabState::ClosePromptPending,
                ..s.clone()
            },
            vec![SessionEffect::ShowClosePrompt],
        )
    } else {
        // No user tx (Idle / Executing / StreamingReadOnly / non-tx Cancelling /
        // Disconnected): internal portal is released & rolled back, close directly.
        close_now(s, None)
    }
}

fn on_confirm_commit(s: &SessionCore) -> StepResult {
    // Commit is only offered when no statement is running inside the tx.
    if s.tab == TabState::ClosePromptPending && s.session == TX_IDLE {
        close_now(s, Some(SessionEffect::TxCommit))
    } else {
        noop(s)
    }
}

fn on_confirm_rollback(s: &SessionCore) -> StepResult {
    if s.tab == TabState::ClosePromptPending && is_user_tx_open(&s.session) {
        close_now(s, Some(SessionEffect::TxRollback))
    } else {
        noop(s)
    }
}

fn on_cancel_prompt(s: &SessionCore) -> StepResult {
    if s.tab == TabState::ClosePromptPending {
        (
            SessionCore {
                tab: TabState::Open,
                ..s.clone()
            },
            vec![SessionEffect::HideClosePrompt],
        )
    } else {
        noop(s)
    }
}

fn on_connection_lost(s: &SessionCore) -> StepResult {
    if !s.session_connected {
        return noop(s);
    }
    let q = active_qid(&s.session);
    let mut effects = Vec::with_capacity(3);
    if q != QueryId::NONE {
        effects.push(SessionEffect::QueryFailed(q));
    }
    let prompt_pending = s.tab == TabState::ClosePromptPending;
    if prompt_pending {
        effects.push(SessionEffect::HideClosePrompt);
    }
    effects.push(SessionEffect::NotifyConnectionLost {
        tx_lost: is_user_tx_open(&s.session),
    });
    (
        SessionCore {
            tab: if prompt_pending {
                TabState::Open
            } else {
                s.tab
            },
            session: SessionState::Disconnected,
            session_connected: false,
            ..s.clone()
        },
        effects,
    )
}

fn on_reconnect(s: &SessionCore) -> StepResult {
    if s.tab == TabState::Open && s.session == SessionState::Disconnected {
        (
            SessionCore {
                session: SessionState::Idle,
                session_connected: true,
                ..s.clone()
            },
            vec![SessionEffect::OpenSession],
        )
    } else {
        noop(s)
    }
}

// =============================================================================
// THE pure Sans-I/O transition function (Quint `coreStep`)
// =============================================================================

/// Total, pure transition function of one tab (Quint `coreStep`).
#[must_use]
pub fn step(state: &SessionCore, input: SessionInput) -> (SessionCore, Vec<SessionEffect>) {
    match input {
        SessionInput::OpenTab(m) => on_open_tab(state, m),
        SessionInput::SetMode(m) => on_set_mode(state, m),
        SessionInput::ExecuteQuery => on_execute(state),
        SessionInput::ReceivePage { qid, count, eof } => on_page(state, qid, count, eof),
        SessionInput::RequestFetchNext => on_fetch_next(state),
        SessionInput::RequestCancel => on_cancel(state),
        SessionInput::ReceiveCancelled(q) => {
            on_query_outcome(state, q, SessionEffect::QueryCancelled(q))
        }
        SessionInput::ReceiveError(q) => on_query_outcome(state, q, SessionEffect::QueryFailed(q)),
        SessionInput::BeginTx => on_begin(state),
        SessionInput::CommitTx => on_end_tx(state, SessionEffect::TxCommit),
        SessionInput::RollbackTx => on_end_tx(state, SessionEffect::TxRollback),
        SessionInput::RequestCloseTab => on_request_close(state),
        SessionInput::ConfirmCloseCommit => on_confirm_commit(state),
        SessionInput::ConfirmCloseRollback => on_confirm_rollback(state),
        SessionInput::CancelClosePrompt => on_cancel_prompt(state),
        SessionInput::ConnectionLost => on_connection_lost(state),
        SessionInput::Reconnect => on_reconnect(state),
    }
}

#[cfg(test)]
mod tests {
    use super::SessionEffect as E;
    use super::SessionInput as I;
    use super::*;
    use std::collections::BTreeMap;

    const fn q(n: u64) -> QueryId {
        QueryId(n)
    }

    fn page(n: u64, count: usize, eof: bool) -> SessionInput {
        I::ReceivePage {
            qid: q(n),
            count,
            eof,
        }
    }

    /// Drives a core through inputs, recording every step and checking the
    /// spec invariants that are expressible on (prev, input, next, effects).
    struct Harness {
        s: SessionCore,
        terminals: BTreeMap<QueryId, usize>,
        executed_since_open: bool,
    }

    impl Harness {
        fn open(mode: SessionMode) -> Self {
            let mut h = Self {
                s: SessionCore::closed(),
                terminals: BTreeMap::new(),
                executed_since_open: false,
            };
            let effs = h.apply(I::OpenTab(mode));
            assert!(effs.is_empty());
            h
        }

        fn apply(&mut self, input: SessionInput) -> Vec<SessionEffect> {
            let prev = self.s.clone();
            let (next, effs) = step(&prev, input);
            check_step(&prev, input, &next, &effs);
            for e in &effs {
                if let Some(t) = terminal_qid(e) {
                    *self.terminals.entry(t).or_default() += 1;
                }
            }
            if matches!(input, I::OpenTab(_)) && prev.tab == TabState::Closed {
                self.executed_since_open = false;
            } else if input == I::ExecuteQuery
                && effs.iter().any(|e| matches!(e, E::StartQuery { .. }))
            {
                self.executed_since_open = true;
            }
            self.s = next;
            self.check_state();
            effs
        }

        fn check_state(&self) {
            // InvExactOnceTerminal
            let active = active_qid(&self.s.session);
            for n in 1..self.s.next_qid.0 {
                let got = self.terminals.get(&q(n)).copied().unwrap_or(0);
                if q(n) == active {
                    assert_eq!(got, 0, "active qid {n} already terminated");
                } else {
                    assert_eq!(got, 1, "qid {n} must have exactly one terminal");
                }
            }
            // InvNoCloseWithOpenTx (state part)
            if self.s.tab == TabState::Closed {
                assert!(!is_user_tx_open(&self.s.session));
            }
            if self.s.tab == TabState::ClosePromptPending {
                assert!(is_user_tx_open(&self.s.session));
            }
            // InvLazySessionOpen
            if self.s.session_connected {
                assert!(self.executed_since_open);
            }
            // InvSingleFetchInFlight (core part): eof never true in an active cursor
            match self.s.session {
                SessionState::StreamingReadOnly(st) => assert!(!st.eof),
                SessionState::InTransaction { active: Some(t) } => {
                    assert!(!t.eof);
                    if !t.streaming {
                        assert!(!t.fetch_in_flight);
                    }
                }
                SessionState::Cancelling(_) => assert!(self.s.session_connected),
                _ => {}
            }
        }
    }

    fn terminal_qid(e: &SessionEffect) -> Option<QueryId> {
        match e {
            E::QueryFinished(q) | E::QueryCancelled(q) | E::QueryFailed(q) => Some(*q),
            _ => None,
        }
    }

    fn result_qid(e: &SessionEffect) -> Option<QueryId> {
        match e {
            E::AppendRows { qid, .. } => Some(*qid),
            other => terminal_qid(other),
        }
    }

    /// Step-level invariants (InvStaleIgnored, InvLazySessionOpen, InvNoCloseWithOpenTx).
    fn check_step(
        prev: &SessionCore,
        input: SessionInput,
        next: &SessionCore,
        effs: &[SessionEffect],
    ) {
        let prev_active = active_qid(&prev.session);
        let event_qid = match input {
            I::ReceivePage { qid, .. } | I::ReceiveCancelled(qid) | I::ReceiveError(qid) => {
                Some(qid)
            }
            _ => None,
        };
        if let Some(eq) = event_qid
            && (eq != prev_active || eq == QueryId::NONE)
        {
            assert_eq!(next, prev, "stale event changed state");
            assert!(effs.is_empty(), "stale event emitted effects");
        }
        for e in effs {
            if let Some(rq) = result_qid(e) {
                assert_eq!(rq, prev_active, "effect {e:?} for non-active qid");
            }
        }
        if effs.contains(&E::OpenSession) {
            assert!(matches!(input, I::ExecuteQuery | I::Reconnect));
        }
        // The model's `openTab` action is only enabled on a Closed tab; on an
        // open tab it is a no-op.
        if matches!(input, I::OpenTab(_)) {
            assert!(effs.is_empty());
            if prev.tab == TabState::Closed {
                assert!(!next.session_connected);
            } else {
                assert_eq!(next, prev);
            }
        }
        if next.tab == TabState::Closed
            && prev.tab != TabState::Closed
            && is_user_tx_open(&prev.session)
        {
            assert!(
                (input == I::ConfirmCloseCommit && effs.contains(&E::TxCommit))
                    || (input == I::ConfirmCloseRollback && effs.contains(&E::TxRollback))
            );
        }
        // InvCancelAlwaysSettles: every settling input leaves Cancelling with one terminal.
        if let SessionState::Cancelling(c) = next.session {
            assert!(next.session_connected);
            for settle_input in [
                I::ReceiveCancelled(c.qid),
                I::ReceiveError(c.qid),
                page(c.qid.0, 0, true),
                page(c.qid.0, 1, true),
                I::ConnectionLost,
            ] {
                let (n2, e2) = step(next, settle_input);
                assert!(!matches!(n2.session, SessionState::Cancelling(_)));
                let terminals = e2.iter().filter(|e| terminal_qid(e) == Some(c.qid)).count();
                assert_eq!(terminals, 1, "{settle_input:?} did not settle {c:?}");
            }
        }
    }

    #[test]
    fn query_id_basics() {
        assert_eq!(QueryId::NONE, QueryId(0));
        assert_eq!(QueryId::default(), QueryId::NONE);
        assert_eq!(QueryId(4).next(), QueryId(5));
        assert_eq!(SessionCore::default(), SessionCore::closed());
    }

    #[test]
    fn closed_core_matches_spec() {
        let c = SessionCore::closed();
        assert_eq!(c.tab, TabState::Closed);
        assert_eq!(c.mode, SessionMode::AutoCommit);
        assert_eq!(c.session, SessionState::Idle);
        assert!(!c.session_connected);
        assert_eq!(c.next_qid, q(1));
        assert_eq!(c.grid, GridState::default());
    }

    #[test]
    fn happy_stream() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        assert_eq!(h.s.tab, TabState::Open);
        assert!(!h.s.session_connected);
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![
                E::OpenSession,
                E::StartQuery {
                    qid: q(1),
                    in_tx: false
                }
            ]
        );
        assert_eq!(h.s.session, SessionState::Executing { qid: q(1) });
        assert_eq!(
            h.apply(page(1, 2, false)),
            vec![E::AppendRows {
                qid: q(1),
                count: 2
            }]
        );
        assert_eq!(
            h.s.session,
            SessionState::StreamingReadOnly(StreamCursor {
                qid: q(1),
                loaded: 2,
                fetch_in_flight: false,
                eof: false
            })
        );
        assert_eq!(h.apply(I::RequestFetchNext), vec![E::FetchNext(q(1))]);
        // A second fetch while one is in flight is ignored.
        assert!(h.apply(I::RequestFetchNext).is_empty());
        assert_eq!(
            h.apply(page(1, 1, true)),
            vec![
                E::AppendRows {
                    qid: q(1),
                    count: 1
                },
                E::ReleasePortal(q(1)),
                E::QueryFinished(q(1))
            ]
        );
        assert_eq!(h.s.session, SessionState::Idle);
        assert_eq!(h.s.grid, GridState { qid: q(1), rows: 3 });
        assert_eq!(
            h.apply(I::RequestCloseTab),
            vec![E::CloseSession, E::TabClosed]
        );
        assert_eq!(h.s.tab, TabState::Closed);
        assert!(!h.s.session_connected);
        assert_eq!(h.s.grid, GridState::default());
        assert_eq!(h.s.next_qid, q(2));
    }

    #[test]
    fn cancel_eof_race_and_duplicate_cancelled() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        h.apply(page(1, 2, false));
        h.apply(I::RequestFetchNext);
        assert_eq!(h.apply(I::RequestCancel), vec![E::SendCancel(q(1))]);
        assert_eq!(
            h.s.session,
            SessionState::Cancelling(CancelInfo {
                qid: q(1),
                return_to_tx: false
            })
        );
        // Double-click cancel: no second SendCancel.
        assert!(h.apply(I::RequestCancel).is_empty());
        // EOF wins the race.
        assert_eq!(
            h.apply(page(1, 1, true)),
            vec![
                E::AppendRows {
                    qid: q(1),
                    count: 1
                },
                E::ReleasePortal(q(1)),
                E::QueryFinished(q(1))
            ]
        );
        // Duplicate (router + actor) Cancelled are stale.
        assert!(h.apply(I::ReceiveCancelled(q(1))).is_empty());
        assert!(h.apply(I::ReceiveCancelled(q(1))).is_empty());
        // Mirror race: Cancelled settles first, in-flight page is stale.
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![E::StartQuery {
                qid: q(2),
                in_tx: false
            }]
        );
        h.apply(I::RequestCancel);
        assert_eq!(
            h.apply(I::ReceiveCancelled(q(2))),
            vec![E::ReleasePortal(q(2)), E::QueryCancelled(q(2))]
        );
        assert!(h.apply(I::ReceiveCancelled(q(2))).is_empty());
        assert!(h.apply(page(2, 2, false)).is_empty());
        assert_eq!(h.s.grid, GridState { qid: q(2), rows: 0 });
        // Cancelling settled by an Error.
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCancel);
        assert_eq!(
            h.apply(I::ReceiveError(q(3))),
            vec![E::ReleasePortal(q(3)), E::QueryFailed(q(3))]
        );
        assert_eq!(h.s.session, SessionState::Idle);
    }

    #[test]
    fn cancelling_non_eof_page_appends_rows_but_stays_cancelling() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCancel);
        let before = h.s.session;
        assert_eq!(
            h.apply(page(1, 2, false)),
            vec![E::AppendRows {
                qid: q(1),
                count: 2
            }]
        );
        assert_eq!(h.s.session, before);
        assert_eq!(h.s.grid.rows, 2);
    }

    #[test]
    fn close_tab_with_open_tx_prompts() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        h.apply(page(1, 0, true));
        assert_eq!(h.apply(I::BeginTx), vec![E::TxBegin]);
        assert_eq!(h.s.session, TX_IDLE);
        assert_eq!(h.apply(I::RequestCloseTab), vec![E::ShowClosePrompt]);
        assert_eq!(h.s.tab, TabState::ClosePromptPending);
        // Modal prompt: other user inputs ignored.
        let before = h.s.clone();
        assert!(h.apply(I::ExecuteQuery).is_empty());
        assert_eq!(h.s, before);
        assert_eq!(h.apply(I::CancelClosePrompt), vec![E::HideClosePrompt]);
        assert_eq!(h.s.tab, TabState::Open);
        assert_eq!(h.s.session, TX_IDLE);
        h.apply(I::RequestCloseTab);
        assert_eq!(
            h.apply(I::ConfirmCloseRollback),
            vec![E::TxRollback, E::CloseSession, E::TabClosed]
        );
        assert_eq!(h.s.tab, TabState::Closed);

        // Reopen in ManualCommit: lazy again, implicit BEGIN.
        assert!(h.apply(I::OpenTab(SessionMode::ManualCommit)).is_empty());
        assert!(!h.s.session_connected);
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![
                E::OpenSession,
                E::TxBegin,
                E::StartQuery {
                    qid: q(2),
                    in_tx: true
                }
            ]
        );
        assert_eq!(h.s.session, tx_active(q(2)));
        h.apply(I::RequestCloseTab);
        assert_eq!(h.s.tab, TabState::ClosePromptPending);
        // Commit is not offered while a statement runs inside the tx.
        assert!(h.apply(I::ConfirmCloseCommit).is_empty());
        h.apply(page(2, 1, true));
        assert_eq!(h.s.session, TX_IDLE);
        assert_eq!(h.s.tab, TabState::ClosePromptPending);
        assert_eq!(
            h.apply(I::ConfirmCloseCommit),
            vec![E::TxCommit, E::CloseSession, E::TabClosed]
        );

        // StreamingReadOnly closes directly, no prompt.
        h.apply(I::OpenTab(SessionMode::AutoCommit));
        h.apply(I::ExecuteQuery);
        h.apply(page(3, 2, false));
        assert_eq!(
            h.apply(I::RequestCloseTab),
            vec![
                E::ReleasePortal(q(3)),
                E::QueryCancelled(q(3)),
                E::CloseSession,
                E::TabClosed
            ]
        );
    }

    #[test]
    fn confirm_rollback_while_tx_query_running_aborts_it() {
        let mut h = Harness::open(SessionMode::ManualCommit);
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCloseTab);
        assert_eq!(
            h.apply(I::ConfirmCloseRollback),
            vec![
                E::SendCancel(q(1)),
                E::ReleasePortal(q(1)),
                E::QueryCancelled(q(1)),
                E::TxRollback,
                E::CloseSession,
                E::TabClosed
            ]
        );
    }

    #[test]
    fn close_prompt_from_cancelling_in_tx() {
        let mut h = Harness::open(SessionMode::ManualCommit);
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCancel);
        assert_eq!(h.apply(I::RequestCloseTab), vec![E::ShowClosePrompt]);
        assert!(h.apply(I::ConfirmCloseCommit).is_empty());
        assert_eq!(
            h.apply(I::ConfirmCloseRollback),
            vec![
                E::ReleasePortal(q(1)),
                E::QueryCancelled(q(1)),
                E::TxRollback,
                E::CloseSession,
                E::TabClosed
            ]
        );
    }

    #[test]
    fn stale_events_and_disconnect() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        h.apply(page(1, 2, false));
        // Supersede an idle portal.
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![
                E::ReleasePortal(q(1)),
                E::QueryCancelled(q(1)),
                E::StartQuery {
                    qid: q(2),
                    in_tx: false
                }
            ]
        );
        assert_eq!(h.s.grid, GridState { qid: q(2), rows: 0 });
        assert!(h.apply(I::ReceiveError(q(1))).is_empty());
        assert!(h.apply(I::ReceiveCancelled(q(1))).is_empty());
        assert_eq!(
            h.apply(I::ReceiveCancelled(q(2))),
            vec![E::ReleasePortal(q(2)), E::QueryCancelled(q(2))]
        );
        assert!(h.apply(page(2, 2, true)).is_empty());
        h.apply(I::BeginTx);
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![E::StartQuery {
                qid: q(3),
                in_tx: true
            }]
        );
        h.apply(I::RequestCancel);
        assert_eq!(
            h.s.session,
            SessionState::Cancelling(CancelInfo {
                qid: q(3),
                return_to_tx: true
            })
        );
        assert_eq!(
            h.apply(I::ConnectionLost),
            vec![
                E::QueryFailed(q(3)),
                E::NotifyConnectionLost { tx_lost: true }
            ]
        );
        assert_eq!(h.s.session, SessionState::Disconnected);
        assert!(!h.s.session_connected);
        assert!(h.apply(I::ReceiveCancelled(q(3))).is_empty());
        assert!(h.apply(I::ExecuteQuery).is_empty());
        // ConnectionLost while disconnected is a no-op.
        assert!(h.apply(I::ConnectionLost).is_empty());
        assert_eq!(h.apply(I::Reconnect), vec![E::OpenSession]);
        assert_eq!(h.s.session, SessionState::Idle);
        assert!(h.s.session_connected);
        h.apply(I::BeginTx);
        assert_eq!(
            h.apply(I::ConnectionLost),
            vec![E::NotifyConnectionLost { tx_lost: true }]
        );
        h.apply(I::Reconnect);
        h.apply(I::ExecuteQuery);
        h.apply(page(4, 1, true));
        assert_eq!(h.s.session, SessionState::Idle);
        assert_eq!(h.s.next_qid, q(5));
    }

    #[test]
    fn connection_lost_hides_close_prompt() {
        let mut h = Harness::open(SessionMode::ManualCommit);
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCloseTab);
        assert_eq!(
            h.apply(I::ConnectionLost),
            vec![
                E::QueryFailed(q(1)),
                E::HideClosePrompt,
                E::NotifyConnectionLost { tx_lost: true }
            ]
        );
        assert_eq!(h.s.tab, TabState::Open);
        // Disconnected tab with no user tx closes directly, no CloseSession.
        assert_eq!(h.apply(I::RequestCloseTab), vec![E::TabClosed]);
    }

    #[test]
    fn in_tx_streaming_fetch_and_supersede() {
        let mut h = Harness::open(SessionMode::ManualCommit);
        h.apply(I::ExecuteQuery);
        // First page arrives without a FetchNext (answers StartQuery).
        h.apply(page(1, 2, false));
        assert_eq!(
            h.s.session,
            SessionState::InTransaction {
                active: Some(TxQuery {
                    qid: q(1),
                    streaming: true,
                    loaded: 2,
                    fetch_in_flight: false,
                    eof: false
                })
            }
        );
        // Unsolicited page while streaming and not fetching: ignored.
        assert!(h.apply(page(1, 5, false)).is_empty());
        // Commit blocked while a query is active in the tx.
        assert!(h.apply(I::CommitTx).is_empty());
        assert_eq!(h.apply(I::RequestFetchNext), vec![E::FetchNext(q(1))]);
        // Execute blocked while fetch in flight.
        assert!(h.apply(I::ExecuteQuery).is_empty());
        h.apply(page(1, 1, false));
        // Supersede the idle in-tx portal.
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![
                E::ReleasePortal(q(1)),
                E::QueryCancelled(q(1)),
                E::StartQuery {
                    qid: q(2),
                    in_tx: true
                }
            ]
        );
        h.apply(page(2, 0, true));
        assert_eq!(h.s.session, TX_IDLE);
        assert_eq!(h.apply(I::CommitTx), vec![E::TxCommit]);
        assert_eq!(h.s.session, SessionState::Idle);
        // Mode is retained; next execute in Idle begins a new tx.
        assert_eq!(
            h.apply(I::ExecuteQuery),
            vec![
                E::TxBegin,
                E::StartQuery {
                    qid: q(3),
                    in_tx: true
                }
            ]
        );
    }

    #[test]
    fn streaming_supersede_blocked_while_fetch_in_flight() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        h.apply(page(1, 1, false));
        h.apply(I::RequestFetchNext);
        assert!(h.apply(I::ExecuteQuery).is_empty());
        // Unsolicited page in StreamingReadOnly without fetch is ignored.
        let mut h2 = Harness::open(SessionMode::AutoCommit);
        h2.apply(I::ExecuteQuery);
        h2.apply(page(1, 1, false));
        assert!(h2.apply(page(1, 1, false)).is_empty());
    }

    #[test]
    fn begin_requires_connected_idle_and_rollback_works() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        // Not connected yet (lazy).
        assert!(h.apply(I::BeginTx).is_empty());
        h.apply(I::ExecuteQuery);
        // Not Idle.
        assert!(h.apply(I::BeginTx).is_empty());
        h.apply(page(1, 0, true));
        assert_eq!(h.apply(I::BeginTx), vec![E::TxBegin]);
        assert!(h.apply(I::BeginTx).is_empty());
        assert_eq!(h.apply(I::RollbackTx), vec![E::TxRollback]);
        assert!(h.apply(I::RollbackTx).is_empty());
        assert!(h.apply(I::CommitTx).is_empty());
    }

    #[test]
    fn set_mode_only_when_idle_or_disconnected() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        assert!(h.apply(I::SetMode(SessionMode::ManualCommit)).is_empty());
        assert_eq!(h.s.mode, SessionMode::ManualCommit);
        h.apply(I::ExecuteQuery);
        let before = h.s.clone();
        h.apply(I::SetMode(SessionMode::AutoCommit));
        assert_eq!(h.s, before);
        h.apply(I::ConnectionLost);
        h.apply(I::SetMode(SessionMode::AutoCommit));
        assert_eq!(h.s.mode, SessionMode::AutoCommit);
        // Closed tab ignores SetMode.
        let closed = SessionCore::closed();
        assert_eq!(
            step(&closed, I::SetMode(SessionMode::ManualCommit)),
            (closed.clone(), vec![])
        );
    }

    #[test]
    fn open_tab_ignored_unless_closed_and_keeps_next_qid() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        let before = h.s.clone();
        assert!(h.apply(I::OpenTab(SessionMode::ManualCommit)).is_empty());
        assert_eq!(h.s, before);
        h.apply(I::ExecuteQuery);
        h.apply(I::RequestCloseTab);
        h.apply(I::OpenTab(SessionMode::ManualCommit));
        assert_eq!(h.s.next_qid, q(2));
        assert_eq!(h.s.mode, SessionMode::ManualCommit);
    }

    #[test]
    fn closed_tab_ignores_user_inputs() {
        let c = SessionCore::closed();
        for input in [
            I::ExecuteQuery,
            I::RequestFetchNext,
            I::RequestCancel,
            I::BeginTx,
            I::CommitTx,
            I::RollbackTx,
            I::RequestCloseTab,
            I::ConfirmCloseCommit,
            I::ConfirmCloseRollback,
            I::CancelClosePrompt,
            I::ConnectionLost,
            I::Reconnect,
            I::ReceiveCancelled(q(0)),
            I::ReceiveError(q(1)),
            page(0, 1, true),
        ] {
            assert_eq!(step(&c, input), (c.clone(), vec![]), "{input:?}");
        }
    }

    #[test]
    fn qid_zero_events_are_always_stale() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        assert!(h.apply(I::ReceiveCancelled(QueryId::NONE)).is_empty());
        assert!(h.apply(page(0, 3, true)).is_empty());
    }

    #[test]
    fn close_while_executing_sends_cancel() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        h.apply(I::ExecuteQuery);
        assert_eq!(
            h.apply(I::RequestCloseTab),
            vec![
                E::SendCancel(q(1)),
                E::ReleasePortal(q(1)),
                E::QueryCancelled(q(1)),
                E::CloseSession,
                E::TabClosed
            ]
        );
    }

    #[test]
    fn next_qid_is_unbounded() {
        let mut h = Harness::open(SessionMode::AutoCommit);
        for n in 1..=10 {
            assert_eq!(
                h.apply(I::ExecuteQuery).last(),
                Some(&E::StartQuery {
                    qid: q(n),
                    in_tx: false
                })
            );
            h.apply(page(n, 1, true));
        }
        assert_eq!(h.s.next_qid, q(11));
    }

    /// Deterministic pseudo-random exploration checking every invariant.
    #[test]
    fn random_walk_preserves_invariants() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..300 {
            let mode = if rand(2) == 0 {
                SessionMode::AutoCommit
            } else {
                SessionMode::ManualCommit
            };
            let mut h = Harness::open(mode);
            for _ in 0..60 {
                let max_q = h.s.next_qid.0.max(1);
                let qid = q(rand(max_q + 1));
                let input = match rand(17) {
                    0 => I::OpenTab(mode),
                    1 => I::SetMode(mode),
                    2 | 3 => I::ExecuteQuery,
                    4 | 5 => {
                        let count = rand(3) as usize;
                        let eof = count == 0 || rand(2) == 0;
                        I::ReceivePage { qid, count, eof }
                    }
                    6 => I::RequestFetchNext,
                    7 => I::RequestCancel,
                    8 => I::ReceiveCancelled(qid),
                    9 => I::ReceiveError(qid),
                    10 => I::BeginTx,
                    11 => I::CommitTx,
                    12 => I::RollbackTx,
                    13 => I::RequestCloseTab,
                    14 => [
                        I::ConfirmCloseCommit,
                        I::ConfirmCloseRollback,
                        I::CancelClosePrompt,
                    ][rand(3) as usize],
                    15 => I::ConnectionLost,
                    _ => I::Reconnect,
                };
                h.apply(input);
            }
        }
    }
}
