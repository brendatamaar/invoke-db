//! Session & lock monitor UI (Phase 7, child 2).
//!
//! [`MonitorViewState`] is pure: it turns user intents ([`MonitorAction`])
//! and runtime replies (`RuntimeEvent::ToolQueryResult`) into
//! [`RuntimeCommand::RunToolQuery`] requests. One refresh is a short sequence
//! of tool queries (see `db_core::monitor::refresh_plan`); each reply yields
//! the next command until the snapshot is complete. Request ids are always
//! supplied by the caller so they stay unique across every Phase 7 tool.
//!
//! [`render_monitor_view`] draws the state with GPUI.

mod view;

use std::collections::VecDeque;

use db_core::driver::{DbEngine, TextResult};
use db_core::monitor::{
    ActionOutcome, MonitorQueryKind, MonitorSnapshot, SessionAction, SessionId, SessionInfo,
    SnapshotBuilder, interpret_action_result, monitor_query_options, monitor_support, refresh_plan,
};

use crate::runtime::RuntimeCommand;

pub use view::render_monitor_view;

/// Auto-refresh interval setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoRefresh {
    Off,
    Seconds(u32),
}

impl AutoRefresh {
    /// Choices offered by the toolbar.
    pub const CHOICES: [AutoRefresh; 5] = [
        AutoRefresh::Off,
        AutoRefresh::Seconds(2),
        AutoRefresh::Seconds(5),
        AutoRefresh::Seconds(10),
        AutoRefresh::Seconds(30),
    ];

    pub fn interval_ms(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Seconds(s) => Some(u64::from(s.max(1)) * 1000),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Off => "Off".into(),
            Self::Seconds(s) => format!("{s}s"),
        }
    }
}

impl Default for AutoRefresh {
    fn default() -> Self {
        Self::Seconds(5)
    }
}

/// Sortable session-table columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortKey {
    /// Root blockers first, then blocked sessions, then the rest; each group
    /// by duration (longest first).
    Blocking,
    Id,
    User,
    Database,
    State,
    Duration,
    Query,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorSort {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for MonitorSort {
    fn default() -> Self {
        Self {
            key: SortKey::Blocking,
            descending: false,
        }
    }
}

/// What an in-flight tool query is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOp {
    Refresh(MonitorQueryKind),
    Action {
        action: SessionAction,
        target: SessionId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingRequest {
    pub request_id: u64,
    pub op: PendingOp,
}

/// Outcome message of the last cancel/terminate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorNotice {
    pub text: String,
    pub is_error: bool,
}

/// User intents emitted by [`render_monitor_view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorAction {
    Refresh,
    ToggleHideIdle,
    ClearFilter,
    Sort(SortKey),
    Select(SessionId),
    /// Select the (first) session blocking this one.
    JumpToBlocker(SessionId),
    Cancel(SessionId),
    /// Ask for confirmation; nothing is sent until [`Self::ConfirmTerminate`].
    Terminate(SessionId),
    ConfirmTerminate,
    DismissConfirm,
    SetAutoRefresh(AutoRefresh),
    DismissNotice,
}

#[derive(Debug, Clone)]
struct RefreshProgress {
    builder: SnapshotBuilder,
    remaining: VecDeque<MonitorQueryKind>,
    elapsed_ms: f64,
}

/// One row of the session table, derived from the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorRow<'a> {
    pub session: &'a SessionInfo,
    pub is_root_blocker: bool,
    pub is_blocked: bool,
    pub in_cycle: bool,
    /// Sessions transitively waiting on this one.
    pub waiter_count: usize,
    pub selected: bool,
    /// Directly related to the selected session (its blocker or waiter).
    pub related_to_selection: bool,
}

/// Pure state of the Sessions & Locks view for one connection profile.
#[derive(Debug, Clone)]
pub struct MonitorViewState {
    pub profile_id: String,
    pub engine: DbEngine,
    /// Set for engines without server sessions (SQLite): the view explains
    /// this instead of querying.
    pub unsupported: Option<String>,
    pub snapshot: Option<MonitorSnapshot>,
    pub filter: String,
    pub hide_idle: bool,
    pub sort: MonitorSort,
    pub selected: Option<SessionId>,
    pub auto_refresh: AutoRefresh,
    /// Caller clock (ms) of the last successful refresh.
    pub last_refresh_ms: Option<u64>,
    /// Caller clock (ms) when the last refresh finished (success or error).
    pub last_attempt_ms: Option<u64>,
    /// Server round-trip total of the last successful refresh.
    pub last_elapsed_ms: Option<f64>,
    pub pending: Option<PendingRequest>,
    pub error: Option<String>,
    pub notice: Option<MonitorNotice>,
    /// Session awaiting an explicit terminate confirmation.
    pub confirm_terminate: Option<SessionId>,
    refresh: Option<RefreshProgress>,
}

impl MonitorViewState {
    pub fn new(profile_id: impl Into<String>, engine: DbEngine) -> Self {
        Self {
            profile_id: profile_id.into(),
            engine,
            unsupported: monitor_support(engine).err().map(|u| u.reason),
            snapshot: None,
            filter: String::new(),
            hide_idle: true,
            sort: MonitorSort::default(),
            selected: None,
            auto_refresh: AutoRefresh::default(),
            last_refresh_ms: None,
            last_attempt_ms: None,
            last_elapsed_ms: None,
            pending: None,
            error: None,
            notice: None,
            confirm_terminate: None,
            refresh: None,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.unsupported.is_none()
    }

    pub fn is_refreshing(&self) -> bool {
        matches!(
            self.pending,
            Some(PendingRequest {
                op: PendingOp::Refresh(_),
                ..
            })
        )
    }

    pub fn action_in_flight(&self) -> bool {
        matches!(
            self.pending,
            Some(PendingRequest {
                op: PendingOp::Action { .. },
                ..
            })
        )
    }

    /// Whether `request_id` belongs to this view (route `ToolQueryResult`).
    pub fn owns_request(&self, request_id: u64) -> bool {
        self.pending.is_some_and(|p| p.request_id == request_id)
    }

    fn command(&self, request_id: u64, sql: String) -> RuntimeCommand {
        RuntimeCommand::RunToolQuery {
            request_id,
            profile_id: self.profile_id.clone(),
            sql,
            opts: monitor_query_options(),
        }
    }

    /// Start a refresh. `None` when unsupported or a request is already in
    /// flight (the running refresh/action will refresh on completion).
    pub fn request_refresh(&mut self, request_id: u64) -> Option<RuntimeCommand> {
        if self.pending.is_some() {
            return None;
        }
        let plan = refresh_plan(self.engine).ok()?;
        let mut remaining: VecDeque<MonitorQueryKind> = plan.iter().copied().collect();
        let first = remaining.pop_front()?;
        self.refresh = Some(RefreshProgress {
            builder: SnapshotBuilder::new(self.engine),
            remaining,
            elapsed_ms: 0.0,
        });
        self.pending = Some(PendingRequest {
            request_id,
            op: PendingOp::Refresh(first),
        });
        Some(self.command(request_id, first.sql().to_string()))
    }

    /// Auto-refresh tick: true when an interval is set, nothing is in flight
    /// and the interval has elapsed since the last attempt.
    pub fn refresh_due(&self, now_ms: u64) -> bool {
        if !self.is_supported() || self.pending.is_some() {
            return false;
        }
        let Some(interval) = self.auto_refresh.interval_ms() else {
            return false;
        };
        match self.last_attempt_ms {
            None => true,
            Some(last) => now_ms.saturating_sub(last) >= interval,
        }
    }

    fn request_action(
        &mut self,
        action: SessionAction,
        target: SessionId,
        request_id: impl FnOnce() -> u64,
    ) -> Option<RuntimeCommand> {
        if self.action_in_flight() {
            self.error = Some("Another cancel/terminate is still running.".into());
            return None;
        }
        let Some(snapshot) = &self.snapshot else {
            self.error = Some("Refresh the session list first.".into());
            return None;
        };
        let sql = match snapshot.action_sql(action, target) {
            Ok(sql) => sql,
            Err(e) => {
                self.error = Some(e.to_string());
                return None;
            }
        };
        // An action supersedes a running refresh (its reply becomes stale);
        // the action itself triggers a fresh refresh when it completes.
        self.refresh = None;
        self.error = None;
        self.notice = None;
        let request_id = request_id();
        self.pending = Some(PendingRequest {
            request_id,
            op: PendingOp::Action { action, target },
        });
        Some(self.command(request_id, sql))
    }

    /// Apply a user intent. `next_request_id` is called at most once, only
    /// when a command is produced.
    pub fn handle_action(
        &mut self,
        action: MonitorAction,
        next_request_id: impl FnOnce() -> u64,
    ) -> Option<RuntimeCommand> {
        match action {
            MonitorAction::Refresh => {
                if self.pending.is_some() {
                    return None;
                }
                self.request_refresh(next_request_id())
            }
            MonitorAction::ToggleHideIdle => {
                self.hide_idle = !self.hide_idle;
                None
            }
            MonitorAction::ClearFilter => {
                self.filter.clear();
                None
            }
            MonitorAction::Sort(key) => {
                self.toggle_sort(key);
                None
            }
            MonitorAction::Select(id) => {
                self.selected = if self.selected == Some(id) {
                    None
                } else {
                    Some(id)
                };
                None
            }
            MonitorAction::JumpToBlocker(id) => {
                if let Some(blocker) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.analysis.direct_blockers(id).first().copied())
                {
                    self.selected = Some(blocker);
                }
                None
            }
            MonitorAction::Cancel(id) => {
                self.confirm_terminate = None;
                self.request_action(SessionAction::Cancel, id, next_request_id)
            }
            MonitorAction::Terminate(id) => {
                let check = self
                    .snapshot
                    .as_ref()
                    .map(|s| s.action_sql(SessionAction::Terminate, id));
                match check {
                    Some(Ok(_)) => {
                        self.error = None;
                        self.confirm_terminate = Some(id);
                        self.selected = Some(id);
                    }
                    Some(Err(e)) => self.error = Some(e.to_string()),
                    None => self.error = Some("Refresh the session list first.".into()),
                }
                None
            }
            MonitorAction::ConfirmTerminate => {
                let id = self.confirm_terminate.take()?;
                self.request_action(SessionAction::Terminate, id, next_request_id)
            }
            MonitorAction::DismissConfirm => {
                self.confirm_terminate = None;
                None
            }
            MonitorAction::SetAutoRefresh(setting) => {
                self.auto_refresh = setting;
                None
            }
            MonitorAction::DismissNotice => {
                self.notice = None;
                self.error = None;
                None
            }
        }
    }

    pub fn set_filter(&mut self, filter: impl Into<String>) {
        self.filter = filter.into();
    }

    pub fn toggle_sort(&mut self, key: SortKey) {
        if self.sort.key == key {
            self.sort.descending = !self.sort.descending;
        } else {
            self.sort = MonitorSort {
                key,
                // Durations read best longest-first; everything else A→Z.
                descending: key == SortKey::Duration,
            };
        }
    }

    /// Consume `RuntimeEvent::ToolQueryResult`. Stale ids are ignored
    /// (`None`). May return the next command of a multi-stage refresh or the
    /// refresh that follows an action; `next_request_id` is called at most
    /// once, only in that case.
    pub fn on_tool_query_result(
        &mut self,
        request_id: u64,
        result: Result<TextResult, String>,
        elapsed_ms: f64,
        now_ms: u64,
        next_request_id: impl FnOnce() -> u64,
    ) -> Option<RuntimeCommand> {
        if !self.owns_request(request_id) {
            return None;
        }
        let pending = self.pending.take()?;
        let reply = result.as_ref().map_err(String::as_str);
        match pending.op {
            PendingOp::Refresh(kind) => {
                let mut progress = self.refresh.take()?;
                progress.elapsed_ms += elapsed_ms.max(0.0);
                if let Err(e) = progress.builder.apply(kind, reply) {
                    self.error = Some(e.message);
                    self.last_attempt_ms = Some(now_ms);
                    return None;
                }
                if let Some(next) = progress.remaining.pop_front() {
                    let id = next_request_id();
                    self.pending = Some(PendingRequest {
                        request_id: id,
                        op: PendingOp::Refresh(next),
                    });
                    self.refresh = Some(progress);
                    return Some(self.command(id, next.sql().to_string()));
                }
                let snapshot = progress.builder.finish();
                self.apply_snapshot(snapshot, progress.elapsed_ms, now_ms);
                None
            }
            PendingOp::Action { action, target } => {
                let outcome = interpret_action_result(self.engine, action, target, reply);
                self.notice = Some(match outcome {
                    ActionOutcome::Done(text) => MonitorNotice {
                        text,
                        is_error: false,
                    },
                    ActionOutcome::Failed(text) => MonitorNotice {
                        text,
                        is_error: true,
                    },
                });
                self.request_refresh(next_request_id())
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: MonitorSnapshot, elapsed_ms: f64, now_ms: u64) {
        if let Some(sel) = self.selected
            && snapshot.session(sel).is_none()
        {
            self.selected = None;
        }
        if let Some(target) = self.confirm_terminate
            && snapshot.session(target).is_none()
        {
            self.confirm_terminate = None;
            self.notice = Some(MonitorNotice {
                text: format!("Session {target} ended before it was terminated."),
                is_error: false,
            });
        }
        self.snapshot = Some(snapshot);
        self.error = None;
        self.last_refresh_ms = Some(now_ms);
        self.last_attempt_ms = Some(now_ms);
        self.last_elapsed_ms = Some(elapsed_ms);
    }

    pub fn selected_session(&self) -> Option<&SessionInfo> {
        let id = self.selected?;
        self.snapshot.as_ref()?.session(id)
    }

    fn matches_filter(&self, s: &SessionInfo, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        let hit = |v: Option<&str>| v.is_some_and(|t| t.to_lowercase().contains(needle));
        s.id.to_string().contains(needle)
            || hit(s.user.as_deref())
            || hit(s.database.as_deref())
            || hit(s.client_addr.as_deref())
            || hit(s.application.as_deref())
            || hit(Some(s.state.label()))
            || hit(s.wait.as_deref())
            || hit(s.query.as_deref())
    }

    /// Filtered and sorted rows. "Hide idle" never hides a session that is
    /// part of a blocking relation, nor the current selection.
    pub fn rows(&self) -> Vec<MonitorRow<'_>> {
        let Some(snap) = &self.snapshot else {
            return Vec::new();
        };
        let a = &snap.analysis;
        let needle = self.filter.trim().to_lowercase();
        let (sel_blockers, sel_waiters) = match self.selected {
            Some(id) => (a.direct_blockers(id), a.direct_waiters(id)),
            None => (Vec::new(), Vec::new()),
        };
        let mut rows: Vec<MonitorRow<'_>> = snap
            .sessions
            .iter()
            .filter(|s| {
                let involved = a.is_blocked(s.id) || a.is_blocking(s.id);
                let keep_idle = !self.hide_idle
                    || !s.state.is_idle()
                    || involved
                    || self.selected == Some(s.id);
                keep_idle && self.matches_filter(s, &needle)
            })
            .map(|s| MonitorRow {
                session: s,
                is_root_blocker: a.is_root_blocker(s.id),
                is_blocked: a.is_blocked(s.id),
                in_cycle: a.in_cycle(s.id),
                waiter_count: if a.is_blocking(s.id) {
                    a.transitive_waiters(s.id).len()
                } else {
                    0
                },
                selected: self.selected == Some(s.id),
                related_to_selection: sel_blockers.contains(&s.id) || sel_waiters.contains(&s.id),
            })
            .collect();

        let dur = |r: &MonitorRow<'_>| r.session.display_duration_ms().unwrap_or(0);
        let text = |v: Option<&String>| v.map(|s| s.to_lowercase()).unwrap_or_default();
        let key = self.sort.key;
        rows.sort_by(|x, y| {
            let ord = match key {
                SortKey::Blocking => {
                    let group = |r: &MonitorRow<'_>| {
                        if r.is_root_blocker || r.in_cycle {
                            0
                        } else if r.is_blocked {
                            1
                        } else {
                            2
                        }
                    };
                    group(x)
                        .cmp(&group(y))
                        .then(dur(y).cmp(&dur(x)))
                        .then(x.session.id.cmp(&y.session.id))
                }
                SortKey::Id => x.session.id.cmp(&y.session.id),
                SortKey::User => text(x.session.user.as_ref()).cmp(&text(y.session.user.as_ref())),
                SortKey::Database => {
                    text(x.session.database.as_ref()).cmp(&text(y.session.database.as_ref()))
                }
                SortKey::State => x.session.state.label().cmp(y.session.state.label()),
                SortKey::Duration => dur(x).cmp(&dur(y)),
                SortKey::Query => {
                    text(x.session.query.as_ref()).cmp(&text(y.session.query.as_ref()))
                }
            }
            .then(x.session.id.cmp(&y.session.id));
            if self.sort.descending {
                ord.reverse()
            } else {
                ord
            }
        });
        rows
    }

    /// Header summary: (sessions, blocked, root blockers).
    pub fn counts(&self) -> (usize, usize, usize) {
        match &self.snapshot {
            Some(s) => (
                s.sessions.len(),
                s.analysis.blocked_count(),
                s.analysis.root_blockers().len(),
            ),
            None => (0, 0, 0),
        }
    }
}

/// Single-line preview: whitespace collapsed, cut at `max_chars` with `…`.
pub fn query_preview(query: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(query.len().min(max_chars + 3));
    let mut count = 0;
    for word in query.split_whitespace() {
        if count > 0 {
            if count >= max_chars {
                out.push('…');
                return out;
            }
            out.push(' ');
            count += 1;
        }
        for ch in word.chars() {
            if count >= max_chars {
                out.push('…');
                return out;
            }
            out.push(ch);
            count += 1;
        }
    }
    out
}

/// "updated 3s ago" style label for the toolbar.
pub fn refreshed_ago(last_refresh_ms: Option<u64>, now_ms: u64) -> String {
    match last_refresh_ms {
        None => "never refreshed".into(),
        Some(t) => {
            let secs = now_ms.saturating_sub(t) / 1000;
            match secs {
                0 => "updated just now".into(),
                s if s < 60 => format!("updated {s}s ago"),
                s if s < 3600 => format!("updated {}m ago", s / 60),
                s => format!("updated {}h ago", s / 3600),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::monitor::SessionState;

    fn sid(n: u64) -> SessionId {
        SessionId::new(n).unwrap()
    }

    fn tr(columns: &[&str], rows: Vec<Vec<Option<&str>>>) -> TextResult {
        TextResult {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|c| c.map(str::to_string)).collect())
                .collect(),
        }
    }

    const PG_COLS: &[&str] = &[
        "pid",
        "usename",
        "datname",
        "application_name",
        "state",
        "query",
        "query_ms",
        "xact_ms",
        "state_ms",
        "blocked_by",
        "is_self",
    ];

    /// 1 holds the lock (idle in tx), 2 blocked by 1, 3 blocked by 2,
    /// 4 plain idle, 5 is the monitor itself, 6 active unrelated.
    fn pg_sessions() -> TextResult {
        tr(
            PG_COLS,
            vec![
                vec![
                    Some("1"),
                    Some("alice"),
                    Some("shop"),
                    Some("psql"),
                    Some("idle in transaction"),
                    Some("UPDATE t SET v = 1"),
                    Some("9000"),
                    Some("60000"),
                    Some("9000"),
                    Some(""),
                    Some("f"),
                ],
                vec![
                    Some("2"),
                    Some("bob"),
                    Some("shop"),
                    Some("api"),
                    Some("active"),
                    Some("UPDATE t SET v = 2"),
                    Some("5000"),
                    Some("5000"),
                    Some("5000"),
                    Some("1"),
                    Some("f"),
                ],
                vec![
                    Some("3"),
                    Some("carol"),
                    Some("shop"),
                    Some("api"),
                    Some("active"),
                    Some("DELETE FROM t"),
                    Some("2000"),
                    Some("2000"),
                    Some("2000"),
                    Some("2"),
                    Some("f"),
                ],
                vec![
                    Some("4"),
                    Some("dave"),
                    Some("hr"),
                    Some("cron"),
                    Some("idle"),
                    Some("SELECT 1"),
                    Some("100"),
                    None,
                    Some("100000"),
                    Some(""),
                    Some("f"),
                ],
                vec![
                    Some("5"),
                    Some("invoke"),
                    Some("shop"),
                    Some("invoke-db"),
                    Some("active"),
                    Some("SELECT ... pg_stat_activity"),
                    Some("1"),
                    Some("1"),
                    Some("1"),
                    Some(""),
                    Some("t"),
                ],
                vec![
                    Some("6"),
                    Some("erin"),
                    Some("analytics"),
                    Some("bi"),
                    Some("active"),
                    Some("SELECT count(*) FROM big"),
                    Some("120000"),
                    Some("120000"),
                    Some("120000"),
                    Some(""),
                    Some("f"),
                ],
            ],
        )
    }

    fn pg_locks() -> TextResult {
        tr(
            &["pid", "locktype", "mode", "granted"],
            vec![vec![
                Some("2"),
                Some("transactionid"),
                Some("ShareLock"),
                Some("f"),
            ]],
        )
    }

    fn unpack(cmd: Option<RuntimeCommand>) -> (u64, String) {
        match cmd {
            Some(RuntimeCommand::RunToolQuery {
                request_id,
                profile_id,
                sql,
                opts,
            }) => {
                assert_eq!(profile_id, "p1");
                assert!(!opts.rollback_after);
                (request_id, sql)
            }
            Some(_) => panic!("unexpected command"),
            None => panic!("expected a command"),
        }
    }

    /// Run a full PG refresh with fixtures; returns the state.
    fn refreshed() -> MonitorViewState {
        let mut st = MonitorViewState::new("p1", DbEngine::Postgres);
        let (id1, sql1) = unpack(st.request_refresh(10));
        assert_eq!(id1, 10);
        assert!(sql1.contains("pg_stat_activity"));
        assert!(st.is_refreshing());
        let (id2, sql2) = unpack(st.on_tool_query_result(10, Ok(pg_sessions()), 3.0, 1_000, || 11));
        assert_eq!(id2, 11);
        assert!(sql2.contains("pg_locks"));
        let none = st.on_tool_query_result(11, Ok(pg_locks()), 2.0, 1_200, || panic!("no more"));
        assert!(none.is_none());
        assert!(st.pending.is_none());
        assert_eq!(st.last_refresh_ms, Some(1_200));
        assert_eq!(st.last_elapsed_ms, Some(5.0));
        st
    }

    #[test]
    fn multi_stage_refresh_builds_snapshot() {
        let st = refreshed();
        let snap = st.snapshot.as_ref().unwrap();
        assert_eq!(snap.sessions.len(), 6);
        assert_eq!(st.counts(), (6, 2, 1));
        assert_eq!(snap.session(sid(2)).unwrap().locks.len(), 1);
        assert!(st.error.is_none());
    }

    #[test]
    fn stale_and_foreign_results_are_ignored() {
        let mut st = MonitorViewState::new("p1", DbEngine::Postgres);
        let _ = st.request_refresh(7);
        assert!(!st.owns_request(8));
        assert!(
            st.on_tool_query_result(8, Ok(pg_sessions()), 1.0, 0, || 9)
                .is_none()
        );
        assert!(st.owns_request(7), "still waiting for 7");
        // second refresh while one is in flight is refused
        assert!(st.request_refresh(12).is_none());
        assert!(st.handle_action(MonitorAction::Refresh, || 13).is_none());
    }

    #[test]
    fn required_stage_error_sets_error_and_keeps_old_snapshot() {
        let mut st = refreshed();
        let (id, _) = unpack(st.request_refresh(20));
        let r = st.on_tool_query_result(
            id,
            Err("connection failed: broken pipe".into()),
            1.0,
            9_000,
            || panic!("no follow-up"),
        );
        assert!(r.is_none());
        assert!(st.error.as_deref().unwrap().contains("broken pipe"));
        assert!(st.snapshot.is_some(), "previous snapshot kept");
        assert_eq!(st.last_attempt_ms, Some(9_000));
        assert_eq!(st.last_refresh_ms, Some(1_200));
        assert!(st.pending.is_none());
    }

    #[test]
    fn rows_hide_idle_filter_and_blocking_sort() {
        let mut st = refreshed();
        let ids = |st: &MonitorViewState| {
            st.rows()
                .iter()
                .map(|r| r.session.id.get())
                .collect::<Vec<_>>()
        };
        // Blocking sort: root (1) first, blocked (2,3 longest first), rest by duration.
        assert!(st.hide_idle);
        assert_eq!(ids(&st), vec![1, 2, 3, 6, 5], "idle 4 hidden");
        let rows = st.rows();
        assert!(rows[0].is_root_blocker);
        assert_eq!(rows[0].waiter_count, 2);
        assert!(rows[1].is_blocked && !rows[1].is_root_blocker);

        st.handle_action(MonitorAction::ToggleHideIdle, || 0);
        assert_eq!(ids(&st).len(), 6);

        st.set_filter("BOB");
        assert_eq!(ids(&st), vec![2]);
        st.set_filter("delete");
        assert_eq!(ids(&st), vec![3]);
        st.handle_action(MonitorAction::ClearFilter, || 0);

        st.handle_action(MonitorAction::Sort(SortKey::Duration), || 0);
        assert_eq!(ids(&st)[0], 6, "longest first");
        st.handle_action(MonitorAction::Sort(SortKey::Duration), || 0);
        assert_eq!(ids(&st)[0], 5, "flipped");
        st.handle_action(MonitorAction::Sort(SortKey::User), || 0);
        assert_eq!(ids(&st), vec![1, 2, 3, 4, 6, 5]);
        st.handle_action(MonitorAction::Sort(SortKey::Id), || 0);
        assert_eq!(ids(&st), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn hide_idle_keeps_selection_and_involved_sessions() {
        let mut st = refreshed();
        st.handle_action(MonitorAction::Select(sid(4)), || 0);
        assert!(st.rows().iter().any(|r| r.session.id == sid(4)));
        st.handle_action(MonitorAction::Select(sid(4)), || 0);
        assert_eq!(st.selected, None, "toggle off");
    }

    #[test]
    fn selection_links_blocker_and_waiters() {
        let mut st = refreshed();
        st.handle_action(MonitorAction::Select(sid(2)), || 0);
        let related: Vec<u64> = st
            .rows()
            .iter()
            .filter(|r| r.related_to_selection)
            .map(|r| r.session.id.get())
            .collect();
        assert_eq!(related, vec![1, 3]);
        st.handle_action(MonitorAction::JumpToBlocker(sid(3)), || 0);
        assert_eq!(st.selected, Some(sid(2)));
        st.handle_action(MonitorAction::JumpToBlocker(sid(2)), || 0);
        assert_eq!(st.selected, Some(sid(1)));
        st.handle_action(MonitorAction::JumpToBlocker(sid(1)), || 0);
        assert_eq!(st.selected, Some(sid(1)), "root has no blocker");
        assert_eq!(
            st.selected_session().unwrap().state,
            SessionState::IdleInTransaction
        );
    }

    #[test]
    fn cancel_sends_sql_then_refreshes() {
        let mut st = refreshed();
        let (id, sql) = unpack(st.handle_action(MonitorAction::Cancel(sid(2)), || 30));
        assert_eq!(id, 30);
        assert_eq!(sql, "SELECT pg_catalog.pg_cancel_backend(2) AS ok");
        assert!(st.action_in_flight());
        // another action while one is in flight is refused
        assert!(
            st.handle_action(MonitorAction::Cancel(sid(3)), || 31)
                .is_none()
        );
        assert!(st.error.is_some());

        let ok = tr(&["ok"], vec![vec![Some("t")]]);
        let (rid, rsql) = unpack(st.on_tool_query_result(30, Ok(ok), 1.0, 5_000, || 32));
        assert_eq!(rid, 32);
        assert!(rsql.contains("pg_stat_activity"), "follow-up refresh");
        let notice = st.notice.clone().unwrap();
        assert!(!notice.is_error);
        assert!(notice.text.contains("session 2"));
    }

    #[test]
    fn action_supersedes_running_refresh() {
        let mut st = refreshed();
        let _ = st.request_refresh(40);
        let (id, _) = unpack(st.handle_action(MonitorAction::Cancel(sid(3)), || 41));
        assert_eq!(id, 41);
        // the superseded refresh reply is stale now
        assert!(
            st.on_tool_query_result(40, Ok(pg_sessions()), 1.0, 0, || 99)
                .is_none()
        );
        assert!(st.owns_request(41));
    }

    #[test]
    fn terminate_requires_confirmation() {
        let mut st = refreshed();
        assert!(
            st.handle_action(MonitorAction::Terminate(sid(1)), || panic!("no id yet"))
                .is_none()
        );
        assert_eq!(st.confirm_terminate, Some(sid(1)));
        assert_eq!(st.selected, Some(sid(1)));
        assert!(st.pending.is_none(), "nothing sent before confirm");

        st.handle_action(MonitorAction::DismissConfirm, || 0);
        assert_eq!(st.confirm_terminate, None);
        assert!(
            st.handle_action(MonitorAction::ConfirmTerminate, || panic!(
                "nothing to confirm"
            ))
            .is_none()
        );

        st.handle_action(MonitorAction::Terminate(sid(1)), || 0);
        let (id, sql) = unpack(st.handle_action(MonitorAction::ConfirmTerminate, || 50));
        assert_eq!(id, 50);
        assert_eq!(sql, "SELECT pg_catalog.pg_terminate_backend(1) AS ok");
        assert_eq!(st.confirm_terminate, None);

        let refused = tr(&["ok"], vec![vec![Some("f")]]);
        let _ = st.on_tool_query_result(50, Ok(refused), 1.0, 0, || 51);
        assert!(st.notice.as_ref().unwrap().is_error);
    }

    #[test]
    fn self_and_unknown_sessions_are_refused() {
        let mut st = refreshed();
        assert!(
            st.handle_action(MonitorAction::Terminate(sid(5)), || 0)
                .is_none()
        );
        assert!(st.confirm_terminate.is_none());
        assert!(st.error.as_deref().unwrap().contains("own connection"));
        assert!(
            st.handle_action(MonitorAction::Cancel(sid(5)), || panic!("no id"))
                .is_none()
        );
        assert!(
            st.handle_action(MonitorAction::Cancel(sid(999)), || panic!("no id"))
                .is_none()
        );
        assert!(st.error.as_deref().unwrap().contains("999"));
        st.handle_action(MonitorAction::DismissNotice, || 0);
        assert!(st.error.is_none());

        let mut fresh = MonitorViewState::new("p1", DbEngine::Postgres);
        assert!(
            fresh
                .handle_action(MonitorAction::Cancel(sid(1)), || panic!("no snapshot"))
                .is_none()
        );
        assert!(fresh.error.is_some());
    }

    #[test]
    fn confirm_cleared_when_target_vanishes() {
        let mut st = refreshed();
        st.handle_action(MonitorAction::Terminate(sid(1)), || 0);
        let (id, _) = unpack(st.request_refresh(60));
        let only_6 = TextResult {
            columns: pg_sessions().columns,
            rows: vec![pg_sessions().rows[5].clone()],
        };
        let (id2, _) = unpack(st.on_tool_query_result(id, Ok(only_6), 1.0, 0, || 61));
        st.on_tool_query_result(id2, Ok(pg_locks()), 1.0, 0, || 0);
        assert_eq!(st.confirm_terminate, None);
        assert_eq!(st.selected, None, "selected session gone");
        assert!(st.notice.as_ref().unwrap().text.contains("ended"));
    }

    #[test]
    fn auto_refresh_due() {
        let mut st = MonitorViewState::new("p1", DbEngine::Postgres);
        assert_eq!(st.auto_refresh, AutoRefresh::Seconds(5));
        assert!(st.refresh_due(0), "never refreshed");
        let st2 = refreshed();
        assert!(!st2.refresh_due(1_200 + 4_999));
        assert!(st2.refresh_due(1_200 + 5_000));
        st.handle_action(MonitorAction::SetAutoRefresh(AutoRefresh::Off), || 0);
        assert!(!st.refresh_due(u64::MAX));
        st.auto_refresh = AutoRefresh::Seconds(2);
        let _ = st.request_refresh(1);
        assert!(!st.refresh_due(u64::MAX), "in flight");
        assert_eq!(AutoRefresh::Seconds(0).interval_ms(), Some(1000));
        assert_eq!(AutoRefresh::CHOICES[0].label(), "Off");
    }

    #[test]
    fn mysql_refresh_has_three_stages_and_degrades() {
        let mut st = MonitorViewState::new("p1", DbEngine::MySql);
        let (id, sql) = unpack(st.request_refresh(1));
        assert!(sql.contains("PROCESSLIST"));
        let sessions = tr(
            &["id", "user", "command", "time_s", "info", "is_self"],
            vec![vec![
                Some("8"),
                Some("app"),
                Some("Sleep"),
                Some("3"),
                None,
                Some("1"),
            ]],
        );
        let (id, sql) = unpack(st.on_tool_query_result(id, Ok(sessions), 1.0, 0, || 2));
        assert!(sql.contains("INNODB_TRX"));
        let (id, sql) = unpack(st.on_tool_query_result(
            id,
            Err("permission denied: ERROR 1227 (42000): Access denied; you need the PROCESS privilege".into()),
            1.0,
            0,
            || 3,
        ));
        assert!(sql.contains("data_lock_waits"));
        assert!(
            st.on_tool_query_result(
                id,
                Err("permission denied: ERROR 1142".into()),
                1.0,
                0,
                || 4
            )
            .is_none()
        );
        let snap = st.snapshot.as_ref().unwrap();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.warnings.len(), 2);
        assert!(st.error.is_none());
    }

    #[test]
    fn sqlite_never_queries() {
        let mut st = MonitorViewState::new("p1", DbEngine::Sqlite);
        assert!(!st.is_supported());
        assert!(st.unsupported.as_deref().unwrap().contains("SQLite"));
        assert!(st.request_refresh(1).is_none());
        assert!(st.handle_action(MonitorAction::Refresh, || 1).is_none());
        assert!(!st.refresh_due(u64::MAX));
    }

    #[test]
    fn previews_and_labels() {
        assert_eq!(
            query_preview("SELECT  *\n  FROM\tt", 100),
            "SELECT * FROM t"
        );
        assert_eq!(query_preview("abcdef", 3), "abc…");
        assert_eq!(query_preview("ab cd", 2), "ab…");
        assert_eq!(query_preview("", 5), "");
        assert_eq!(refreshed_ago(None, 0), "never refreshed");
        assert_eq!(refreshed_ago(Some(1_000), 1_500), "updated just now");
        assert_eq!(refreshed_ago(Some(0), 42_000), "updated 42s ago");
        assert_eq!(refreshed_ago(Some(0), 600_000), "updated 10m ago");
    }
}
