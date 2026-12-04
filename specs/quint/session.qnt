// -*- mode: Bluespec; -*-
/**
 * Q1 — Session & Tab Lifecycle (Invoke DB)
 *
 * Formal model of one SQL-editor tab and its per-tab DB session:
 * lazy session open, portal streaming (`StreamingReadOnly`), explicit user
 * transactions (`InTransaction`), out-of-band cancel races, connection loss,
 * reconnect, and the close-tab commit/rollback prompt.
 *
 * Sans-I/O alignment (1-to-1 with `crates/db-core`):
 *
 *   Rust:   fn step(state: CoreState, input: Input) -> (CoreState, Vec<Effect>)
 *   Quint:  pure def coreStep(s: CoreState, inp: Input): (CoreState, List[Effect])
 *
 * Every Quint action is `applyInput(inp)`, which evaluates the pure
 * `coreStep` and records `lastInput` / `lastEffects` so that ITF traces can be
 * replayed by the Rust conformance runner:
 *
 *   state[0].s   == step(CoreState::closed(), state[0].lastInput).0
 *   state[i].s   == step(state[i-1].s,        state[i].lastInput).0
 *   state[i].lastEffects == step(state[i-1].s, state[i].lastInput).1
 *
 * Variables that are NOT part of the Rust core (ignore them in conformance):
 *   - `prev`                   ghost: core state before the last step
 *   - `terminalEventsEmitted`  ghost: #terminal effects emitted per QueryId
 *   - `executedSinceOpen`      ghost: an ExecuteQuery was accepted since OpenTab
 *   - `inFlight`               environment: outstanding page requests per QueryId
 *                              held by the driver (StartQuery / FetchNext not
 *                              yet answered by a Page or Error)
 *
 * `coreStep` is TOTAL: every input is accepted in every state. Inputs that are
 * meaningless in the current state are no-ops (same state, no effects), which
 * is exactly what the Rust `step` must do (e.g. a stale `QueryCancelled`).
 *
 * Environment assumptions (adversarial superset of the real driver):
 *   - `Page(qid)` only arrives while the driver has an outstanding request for
 *     `qid` (pages answer StartQuery/FetchNext), but may arrive after the core
 *     already settled that query (stale page).
 *   - `Cancelled(qid)` / `Error(qid)` may arrive for ANY already-issued qid, at
 *     any time, any number of times (models the duplicate `QueryCancelled`
 *     bug found in the spike: CommandRouter + session actor both reporting,
 *     plus statement_timeout / admin cancels).
 *   - `ConnectionLost` only while a connection exists.
 */
module session {

  // ===========================================================================
  // Bounds (model checking only — the Rust core is unbounded)
  // ===========================================================================

  /// Highest QueryId the model may allocate (keeps maps finite for Apalache).
  pure val MAX_QID = 4
  /// Page sizes the environment may deliver (0 is only legal with eof = true).
  pure val PAGE_COUNTS = 0.to(2)
  pure val QIDS = 1.to(MAX_QID)

  // ===========================================================================
  // Domain types  (→ crates/db-core)
  // ===========================================================================

  /// Rust: enum SessionMode { AutoCommit, ManualCommit }
  type SessionMode = AutoCommit | ManualCommit

  /// Rust: enum TabState { Open, ClosePromptPending, Closed }
  type TabState = Open | ClosePromptPending | Closed

  /// Rust: struct StreamCursor { qid: QueryId, loaded: usize, fetch_in_flight: bool, eof: bool }
  /// NOTE: an EOF page settles the query immediately (internal READ ONLY tx is
  /// rolled back), so `eof` is never observed `true` in an active cursor;
  /// `InvSingleFetchInFlight` asserts this.
  type StreamCursor = { qid: int, loaded: int, fetchInFlight: bool, eof: bool }

  /// Rust: struct TxInfo { has_active_query: bool, qid: QueryId, streaming: bool,
  ///                       loaded: usize, fetch_in_flight: bool, eof: bool }
  /// (idiomatic Rust: `InTransaction { active: Option<TxQuery> }`; when
  /// `hasActiveQuery == false` all other fields are normalised to 0/false.)
  type TxInfo = {
    hasActiveQuery: bool,
    qid: int,
    streaming: bool,
    loaded: int,
    fetchInFlight: bool,
    eof: bool,
  }

  /// Rust: struct CancelInfo { qid: QueryId, return_to_tx: bool }
  type CancelInfo = { qid: int, returnToTx: bool }

  /// Rust: enum SessionState { Idle, Executing(QueryId), StreamingReadOnly(StreamCursor),
  ///                           InTransaction(TxInfo), Cancelling(CancelInfo), Disconnected }
  type SessionState =
    | Idle
    | Executing(int)
    | StreamingReadOnly(StreamCursor)
    | InTransaction(TxInfo)
    | Cancelling(CancelInfo)
    | Disconnected

  /// Rows visible in the result grid (ResultTable) of this tab.
  type Grid = { qid: int, rows: int }

  /// Rust: struct CoreState { tab, mode, session, session_connected, next_qid, grid }
  type CoreState = {
    tab: TabState,
    mode: SessionMode,
    session: SessionState,
    sessionConnected: bool,
    nextQid: int,
    grid: Grid,
  }

  /// Rust: struct PageEvent { qid: QueryId, count: usize, eof: bool }
  type PageEvent = { qid: int, count: int, eof: bool }

  /// Rust: enum Input — user commands + driver events.
  type Input =
    | OpenTab(SessionMode)
    | SetMode(SessionMode)
    | ExecuteQuery
    | ReceivePage(PageEvent)
    | RequestFetchNext
    | RequestCancel
    | ReceiveCancelled(int)
    | ReceiveError(int)
    | BeginTx
    | CommitTx
    | RollbackTx
    | RequestCloseTab
    | ConfirmCloseCommit
    | ConfirmCloseRollback
    | CancelClosePrompt
    | ConnectionLost
    | Reconnect

  /// Rust: enum Effect — commands for the thin async interpreter / UI.
  /// Terminal effects (exactly one per QueryId): QueryFinished | QueryCancelled | QueryFailed.
  type Effect =
    | OpenSession                              // connect the per-tab session (lazy)
    | CloseSession                             // drop the per-tab session connection
    | StartQuery({ qid: int, inTx: bool })     // inTx=false: autocommit (portal in internal BEGIN READ ONLY); clears grid
    | FetchNext(int)                           // query_portal(next page)
    | SendCancel(int)                          // out-of-band CancelToken::cancel_query
    | ReleasePortal(int)                       // close portal (+ ROLLBACK internal READ ONLY tx if any)
    | AppendRows({ qid: int, count: int })     // push ResultPage into the grid
    | TxBegin                                  // BEGIN (explicit user tx)
    | TxCommit                                 // COMMIT
    | TxRollback                               // ROLLBACK
    | QueryFinished(int)                       // terminal
    | QueryCancelled(int)                      // terminal
    | QueryFailed(int)                         // terminal
    | ShowClosePrompt
    | HideClosePrompt
    | TabClosed
    | NotifyConnectionLost(bool)               // arg: an explicit user transaction was lost

  // ===========================================================================
  // Pure helpers
  // ===========================================================================

  pure val NO_EFFECTS: List[Effect] = List()
  pure val EMPTY_GRID: Grid = { qid: 0, rows: 0 }

  pure val TX_IDLE: SessionState = InTransaction({
    hasActiveQuery: false, qid: 0, streaming: false, loaded: 0, fetchInFlight: false, eof: false,
  })

  pure def txActive(q: int): SessionState = InTransaction({
    hasActiveQuery: true, qid: q, streaming: false, loaded: 0, fetchInFlight: false, eof: false,
  })

  /// The core state of a tab slot before any tab is opened (Rust: CoreState::closed()).
  pure val CLOSED_CORE: CoreState = {
    tab: Closed,
    mode: AutoCommit,
    session: Idle,
    sessionConnected: false,
    nextQid: 1,
    grid: EMPTY_GRID,
  }

  /// QueryId currently owned by the session (0 = none). Events for any other
  /// qid are stale.
  pure def activeQid(ss: SessionState): int = match ss {
    | Executing(q) => q
    | StreamingReadOnly(st) => st.qid
    | InTransaction(t) => if (t.hasActiveQuery) t.qid else 0
    | Cancelling(c) => c.qid
    | _ => 0
  }

  /// An explicit user transaction is open (closing the tab must prompt).
  pure def isUserTxOpen(ss: SessionState): bool = match ss {
    | InTransaction(_) => true
    | Cancelling(c) => c.returnToTx
    | _ => false
  }

  pure def isCancelling(ss: SessionState): bool = match ss {
    | Cancelling(_) => true
    | _ => false
  }

  pure def isOpenTab(i: Input): bool = match i {
    | OpenTab(_) => true
    | _ => false
  }

  /// qid carried by a driver event (0 for user inputs).
  pure def eventQid(i: Input): int = match i {
    | ReceivePage(p) => p.qid
    | ReceiveCancelled(q) => q
    | ReceiveError(q) => q
    | _ => 0
  }

  /// qid of a terminal effect (0 if not terminal).
  pure def terminalQid(e: Effect): int = match e {
    | QueryFinished(q) => q
    | QueryCancelled(q) => q
    | QueryFailed(q) => q
    | _ => 0
  }

  /// qid whose result/terminal status an effect mutates (0 = none).
  pure def resultQid(e: Effect): int = match e {
    | AppendRows(a) => a.qid
    | QueryFinished(q) => q
    | QueryCancelled(q) => q
    | QueryFailed(q) => q
    | _ => 0
  }

  pure def hasEffect(effs: List[Effect], e: Effect): bool =
    effs.foldl(false, (acc, x) => acc or x == e)

  pure def countTerminalsFor(effs: List[Effect], q: int): int =
    effs.foldl(0, (acc, x) => if (terminalQid(x) == q) acc + 1 else acc)

  pure def hasStartQuery(effs: List[Effect]): bool =
    effs.foldl(false, (acc, x) => acc or (match x { | StartQuery(_) => true | _ => false }))

  pure def noop(s: CoreState): (CoreState, List[Effect]) = (s, NO_EFFECTS)

  /// Session state the query returns to once it settles.
  pure def settledSession(ss: SessionState): SessionState = match ss {
    | InTransaction(_) => TX_IDLE
    | Cancelling(c) => if (c.returnToTx) TX_IDLE else Idle
    | _ => Idle
  }

  /// Settle the active query `q` with exactly one terminal effect.
  pure def settle(s: CoreState, q: int, terminal: Effect): (CoreState, List[Effect]) =
    ({ ...s, session: settledSession(s.session) }, List(ReleasePortal(q), terminal))

  /// Settle on an EOF page: append its rows, then release + exactly one terminal.
  pure def settleWithRows(s: CoreState, app: Effect, q: int, terminal: Effect): (CoreState, List[Effect]) =
    ({ ...s, session: settledSession(s.session) }, List(app, ReleasePortal(q), terminal))

  /// Effects that abort the active query when the tab/session is torn down.
  pure def abortActive(ss: SessionState): List[Effect] = match ss {
    | Executing(q) => List(SendCancel(q), ReleasePortal(q), QueryCancelled(q))
    | StreamingReadOnly(st) =>
        if (st.fetchInFlight) List(SendCancel(st.qid), ReleasePortal(st.qid), QueryCancelled(st.qid))
        else List(ReleasePortal(st.qid), QueryCancelled(st.qid))
    | InTransaction(t) =>
        if (not(t.hasActiveQuery)) NO_EFFECTS
        else if (not(t.streaming) or t.fetchInFlight) List(SendCancel(t.qid), ReleasePortal(t.qid), QueryCancelled(t.qid))
        else List(ReleasePortal(t.qid), QueryCancelled(t.qid))
    | Cancelling(c) => List(ReleasePortal(c.qid), QueryCancelled(c.qid))
    | _ => NO_EFFECTS
  }

  /// Tear the tab down. `txEffect` (if `hasTxEffect`) = TxCommit / TxRollback when a user tx is open.
  /// (Built with `append` rather than `concat`: cheaper for Apalache.)
  pure def closeNow(s: CoreState, txEffect: Effect, hasTxEffect: bool): (CoreState, List[Effect]) = {
    val e1 = abortActive(s.session)
    val e2 = if (hasTxEffect) e1.append(txEffect) else e1
    val e3 = if (s.sessionConnected) e2.append(CloseSession) else e2
    (
      { ...s, tab: Closed, session: Idle, sessionConnected: false, grid: EMPTY_GRID },
      e3.append(TabClosed)
    )
  }

  // ===========================================================================
  // Per-input handlers
  // ===========================================================================

  pure def onOpenTab(s: CoreState, m: SessionMode): (CoreState, List[Effect]) =
    if (s.tab != Closed) noop(s)
    else (
      { tab: Open, mode: m, session: Idle, sessionConnected: false, nextQid: s.nextQid, grid: EMPTY_GRID },
      NO_EFFECTS
    )

  pure def onSetMode(s: CoreState, m: SessionMode): (CoreState, List[Effect]) =
    if (s.tab != Open) noop(s)
    else if (s.session == Idle or s.session == Disconnected) ({ ...s, mode: m }, NO_EFFECTS)
    else noop(s)

  pure def onExecute(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab != Open) noop(s)
    else {
      val q = s.nextQid
      val started = { ...s, nextQid: q + 1, sessionConnected: true, grid: { qid: q, rows: 0 } }
      match s.session {
        | Idle =>
            // lazy session open: OpenSession only on the first query of the tab
            if (s.mode == ManualCommit)
              ({ ...started, session: txActive(q) },
               if (s.sessionConnected) List(TxBegin, StartQuery({ qid: q, inTx: true }))
               else List(OpenSession, TxBegin, StartQuery({ qid: q, inTx: true })))
            else
              ({ ...started, session: Executing(q) },
               if (s.sessionConnected) List(StartQuery({ qid: q, inTx: false }))
               else List(OpenSession, StartQuery({ qid: q, inTx: false })))
        // Supersede an idle portal: release it, settle old qid, start new.
        | StreamingReadOnly(st) =>
            if (st.fetchInFlight) noop(s)
            else
              ({ ...started, session: Executing(q) },
               List(ReleasePortal(st.qid), QueryCancelled(st.qid), StartQuery({ qid: q, inTx: false })))
        | InTransaction(t) =>
            if (not(t.hasActiveQuery))
              ({ ...started, session: txActive(q) }, List(StartQuery({ qid: q, inTx: true })))
            else if (t.streaming and not(t.fetchInFlight))
              ({ ...started, session: txActive(q) },
               List(ReleasePortal(t.qid), QueryCancelled(t.qid), StartQuery({ qid: q, inTx: true })))
            else noop(s)
        // Executing / Cancelling: server busy -> ignored. Disconnected: needs Reconnect.
        | _ => noop(s)
      }
    }

  pure def onPage(s: CoreState, p: PageEvent): (CoreState, List[Effect]) =
    if (p.qid == 0 or p.qid != activeQid(s.session)) noop(s) // stale
    else {
      val app = AppendRows({ qid: p.qid, count: p.count })
      val s1 = { ...s, grid: { ...s.grid, rows: s.grid.rows + p.count } }
      match s.session {
        | Executing(q) =>
            if (p.eof) settleWithRows(s1, app, q, QueryFinished(q))
            else ({ ...s1, session: StreamingReadOnly({ qid: q, loaded: p.count, fetchInFlight: false, eof: false }) },
                  List(app))
        | StreamingReadOnly(st) =>
            if (not(st.fetchInFlight)) noop(s) // unsolicited page: ignore
            else if (p.eof) settleWithRows(s1, app, st.qid, QueryFinished(st.qid))
            else ({ ...s1, session: StreamingReadOnly({ ...st, loaded: st.loaded + p.count, fetchInFlight: false }) },
                  List(app))
        | InTransaction(t) =>
            if (t.streaming and not(t.fetchInFlight)) noop(s) // unsolicited page: ignore
            else if (p.eof) settleWithRows(s1, app, t.qid, QueryFinished(t.qid))
            else ({ ...s1, session: InTransaction({ ...t, streaming: true, loaded: t.loaded + p.count, fetchInFlight: false }) },
                  List(app))
        // Cancel/EOF race: rows that already arrived are shown; EOF wins and
        // settles the query as Finished (a late Cancelled is then stale).
        | Cancelling(c) =>
            if (p.eof) settleWithRows(s1, app, c.qid, QueryFinished(c.qid))
            else (s1, List(app))
        | _ => noop(s)
      }
    }

  pure def onFetchNext(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab != Open) noop(s)
    else match s.session {
      | StreamingReadOnly(st) =>
          if (st.fetchInFlight or st.eof) noop(s)
          else ({ ...s, session: StreamingReadOnly({ ...st, fetchInFlight: true }) }, List(FetchNext(st.qid)))
      | InTransaction(t) =>
          if (not(t.hasActiveQuery) or not(t.streaming) or t.fetchInFlight or t.eof) noop(s)
          else ({ ...s, session: InTransaction({ ...t, fetchInFlight: true }) }, List(FetchNext(t.qid)))
      | _ => noop(s)
    }

  pure def onCancel(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab != Open) noop(s)
    else match s.session {
      | Executing(q) =>
          ({ ...s, session: Cancelling({ qid: q, returnToTx: false }) }, List(SendCancel(q)))
      | StreamingReadOnly(st) =>
          ({ ...s, session: Cancelling({ qid: st.qid, returnToTx: false }) }, List(SendCancel(st.qid)))
      | InTransaction(t) =>
          if (not(t.hasActiveQuery)) noop(s)
          else ({ ...s, session: Cancelling({ qid: t.qid, returnToTx: true }) }, List(SendCancel(t.qid)))
      // Already Cancelling: a second click must NOT send a second cancel.
      | _ => noop(s)
    }

  /// Cancelled / Error from the driver for the active query (any active state:
  /// covers solicited cancels, statement_timeout and admin cancels).
  pure def onQueryOutcome(s: CoreState, q: int, terminal: Effect): (CoreState, List[Effect]) =
    if (q == 0 or q != activeQid(s.session)) noop(s) // stale / duplicate
    else settle(s, q, terminal)

  pure def onBegin(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == Open and s.session == Idle and s.sessionConnected) ({ ...s, session: TX_IDLE }, List(TxBegin))
    else noop(s)

  pure def onCommit(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == Open and s.session == TX_IDLE) ({ ...s, session: Idle }, List(TxCommit))
    else noop(s)

  pure def onRollback(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == Open and s.session == TX_IDLE) ({ ...s, session: Idle }, List(TxRollback))
    else noop(s)

  pure def onRequestClose(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab != Open) noop(s)
    else if (isUserTxOpen(s.session)) ({ ...s, tab: ClosePromptPending }, List(ShowClosePrompt))
    // No user tx (Idle / Executing / StreamingReadOnly / non-tx Cancelling /
    // Disconnected): internal portal is released & rolled back, close directly.
    else closeNow(s, TabClosed, false)

  pure def onConfirmCommit(s: CoreState): (CoreState, List[Effect]) =
    // Commit is only offered when no statement is running inside the tx.
    if (s.tab == ClosePromptPending and s.session == TX_IDLE) closeNow(s, TxCommit, true)
    else noop(s)

  pure def onConfirmRollback(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == ClosePromptPending and isUserTxOpen(s.session)) closeNow(s, TxRollback, true)
    else noop(s)

  pure def onCancelPrompt(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == ClosePromptPending) ({ ...s, tab: Open }, List(HideClosePrompt))
    else noop(s)

  pure def onConnectionLost(s: CoreState): (CoreState, List[Effect]) =
    if (not(s.sessionConnected)) noop(s)
    else {
      val q = activeQid(s.session)
      val e1 = if (q > 0) List(QueryFailed(q)) else NO_EFFECTS
      val e2 = if (s.tab == ClosePromptPending) e1.append(HideClosePrompt) else e1
      (
        { ...s,
          tab: if (s.tab == ClosePromptPending) Open else s.tab,
          session: Disconnected,
          sessionConnected: false },
        e2.append(NotifyConnectionLost(isUserTxOpen(s.session)))
      )
    }

  pure def onReconnect(s: CoreState): (CoreState, List[Effect]) =
    if (s.tab == Open and s.session == Disconnected)
      ({ ...s, session: Idle, sessionConnected: true }, List(OpenSession))
    else noop(s)

  // ===========================================================================
  // THE pure Sans-I/O transition function  (Rust: db_core::session::step)
  // ===========================================================================

  pure def coreStep(s: CoreState, inp: Input): (CoreState, List[Effect]) = match inp {
    | OpenTab(m) => onOpenTab(s, m)
    | SetMode(m) => onSetMode(s, m)
    | ExecuteQuery => onExecute(s)
    | ReceivePage(p) => onPage(s, p)
    | RequestFetchNext => onFetchNext(s)
    | RequestCancel => onCancel(s)
    | ReceiveCancelled(q) => onQueryOutcome(s, q, QueryCancelled(q))
    | ReceiveError(q) => onQueryOutcome(s, q, QueryFailed(q))
    | BeginTx => onBegin(s)
    | CommitTx => onCommit(s)
    | RollbackTx => onRollback(s)
    | RequestCloseTab => onRequestClose(s)
    | ConfirmCloseCommit => onConfirmCommit(s)
    | ConfirmCloseRollback => onConfirmRollback(s)
    | CancelClosePrompt => onCancelPrompt(s)
    | ConnectionLost => onConnectionLost(s)
    | Reconnect => onReconnect(s)
  }

  // ===========================================================================
  // Ghost / environment bookkeeping (not part of the Rust core)
  // ===========================================================================

  pure def bumpTerminals(m: int -> int, effs: List[Effect]): int -> int =
    effs.foldl(m, (acc, e) => {
      val q = terminalQid(e)
      if (q > 0 and acc.keys().contains(q)) acc.set(q, acc.get(q) + 1) else acc
    })

  pure def clearAll(m: int -> int): int -> int = m.keys().mapBy(_ => 0)

  /// Driver-side outstanding page requests.
  pure def envAfter(m: int -> int, inp: Input, effs: List[Effect]): int -> int = {
    val afterInput0 = match inp {
      | ReceivePage(p) =>
          if (m.keys().contains(p.qid) and m.get(p.qid) > 0) m.set(p.qid, m.get(p.qid) - 1) else m
      | ReceiveError(q) => if (m.keys().contains(q)) m.set(q, 0) else m
      | ConnectionLost => clearAll(m)
      | _ => m
    }
    // a closed session drops every outstanding request (CloseSession is never
    // followed by a request effect in the same step)
    val afterInput = if (hasEffect(effs, CloseSession)) clearAll(afterInput0) else afterInput0
    effs.foldl(afterInput, (acc, e) => match e {
      | StartQuery(r) => if (acc.keys().contains(r.qid)) acc.set(r.qid, acc.get(r.qid) + 1) else acc
      | FetchNext(q) => if (acc.keys().contains(q)) acc.set(q, acc.get(q) + 1) else acc
      | _ => acc
    })
  }

  // ===========================================================================
  // State machine
  // ===========================================================================

  var s: CoreState
  var lastInput: Input
  var lastEffects: List[Effect]
  // ghosts
  var prev: CoreState
  var terminalEventsEmitted: int -> int
  var executedSinceOpen: bool
  // environment
  var inFlight: int -> int

  /// Commit the result `r == coreStep(s, inp)` of one Sans-I/O step.
  /// Actions pass the per-input handler result directly (`coreStep` dispatches
  /// to exactly that handler, so this is definitionally identical); this keeps
  /// the Apalache encoding small by not inlining the 17-way match per action.
  action applyResult(inp: Input, r: (CoreState, List[Effect])): bool = {
    val effs = r._2
    all {
      s' = r._1,
      lastInput' = inp,
      lastEffects' = effs,
      prev' = s,
      terminalEventsEmitted' = bumpTerminals(terminalEventsEmitted, effs),
      executedSinceOpen' =
        if (isOpenTab(inp) and s.tab == Closed) false
        else (executedSinceOpen or (inp == ExecuteQuery and hasStartQuery(effs))),
      inFlight' = envAfter(inFlight, inp, effs),
    }
  }

  /// Generic form (any input through the public `coreStep`).
  action applyInput(inp: Input): bool = applyResult(inp, coreStep(s, inp))

  /// The initial state is literally `coreStep(CLOSED_CORE, OpenTab(m))`.
  action initWith(m: SessionMode): bool = {
    val r = coreStep(CLOSED_CORE, OpenTab(m))
    all {
      s' = r._1,
      lastInput' = OpenTab(m),
      lastEffects' = r._2,
      prev' = CLOSED_CORE,
      terminalEventsEmitted' = QIDS.mapBy(_ => 0),
      executedSinceOpen' = false,
      inFlight' = QIDS.mapBy(_ => 0),
    }
  }

  action init = nondet m = Set(AutoCommit, ManualCommit).oneOf() initWith(m)

  // ---- user actions --------------------------------------------------------

  action openTab(m: SessionMode): bool = all { s.tab == Closed, applyResult(OpenTab(m), onOpenTab(s, m)) }
  action setMode(m: SessionMode): bool = applyResult(SetMode(m), onSetMode(s, m))
  action executeQuery: bool = all { s.nextQid <= MAX_QID, applyResult(ExecuteQuery, onExecute(s)) }
  action requestFetchNext: bool = applyResult(RequestFetchNext, onFetchNext(s))
  action requestCancel: bool = applyResult(RequestCancel, onCancel(s))
  action beginTx: bool = applyResult(BeginTx, onBegin(s))
  action commitTx: bool = applyResult(CommitTx, onCommit(s))
  action rollbackTx: bool = applyResult(RollbackTx, onRollback(s))
  action requestCloseTab: bool = applyResult(RequestCloseTab, onRequestClose(s))
  action confirmCloseCommit: bool = applyResult(ConfirmCloseCommit, onConfirmCommit(s))
  action confirmCloseRollback: bool = applyResult(ConfirmCloseRollback, onConfirmRollback(s))
  action cancelClosePrompt: bool = applyResult(CancelClosePrompt, onCancelPrompt(s))
  action reconnect: bool = applyResult(Reconnect, onReconnect(s))

  // ---- driver / environment events ------------------------------------------

  action receivePage(qid: int, count: int, eof: bool): bool = all {
    QIDS.contains(qid),
    inFlight.get(qid) > 0,
    count >= 0,
    count > 0 or eof,
    {
      val p = { qid: qid, count: count, eof: eof }
      applyResult(ReceivePage(p), onPage(s, p))
    },
  }
  action receiveCancelled(qid: int): bool = all {
    QIDS.contains(qid), qid < s.nextQid, applyResult(ReceiveCancelled(qid), onQueryOutcome(s, qid, QueryCancelled(qid))),
  }
  action receiveError(qid: int): bool = all {
    QIDS.contains(qid), qid < s.nextQid, applyResult(ReceiveError(qid), onQueryOutcome(s, qid, QueryFailed(qid))),
  }
  action connectionLost: bool = all { s.sessionConnected, applyResult(ConnectionLost, onConnectionLost(s)) }

  action step = any {
    nondet m = Set(AutoCommit, ManualCommit).oneOf() any { openTab(m), setMode(m) },
    executeQuery,
    nondet q = QIDS.oneOf()
    nondet c = PAGE_COUNTS.oneOf()
    nondet e = Bool.oneOf()
    receivePage(q, c, e),
    requestFetchNext,
    requestCancel,
    nondet q = QIDS.oneOf() receiveCancelled(q),
    nondet q = QIDS.oneOf() receiveError(q),
    beginTx,
    commitTx,
    rollbackTx,
    requestCloseTab,
    confirmCloseCommit,
    confirmCloseRollback,
    cancelClosePrompt,
    connectionLost,
    reconnect,
  }

  // ===========================================================================
  // Invariants (the 6 mandatory ones)
  // ===========================================================================

  /// (1) Every QueryId produces AT MOST one terminal event (closes the spike's
  /// duplicate `QueryCancelled` bug), and — stronger — every issued query that
  /// is no longer active has produced EXACTLY one, while the active one has
  /// produced none yet.
  val InvExactOnceTerminal = and {
    QIDS.forall(q => terminalEventsEmitted.get(q) <= 1),
    QIDS.forall(q => (q < s.nextQid and q != activeQid(s.session)) implies terminalEventsEmitted.get(q) == 1),
    activeQid(s.session) > 0 implies terminalEventsEmitted.get(activeQid(s.session)) == 0,
  }

  /// (2) A driver event (Page / Cancelled / Error) whose qid is not the active
  /// qid leaves the whole core state (session, grid rows, tab, ...) untouched
  /// and emits no effect. In addition, no step ever emits a row/terminal
  /// effect for a qid other than the query that was active before the step.
  val InvStaleIgnored = and {
    {
      val q = eventQid(lastInput)
      (q > 0 and q != activeQid(prev.session)) implies (s == prev and lastEffects == NO_EFFECTS)
    },
    lastEffects.foldl(true, (ok, e) => ok and (resultQid(e) == 0 or resultQid(e) == activeQid(prev.session))),
  }

  /// (3) `fetchInFlight` only while streaming with eof == false, and never more
  /// than one page request outstanding (checked against the driver-side
  /// environment counter, per qid — including stale ones).
  val InvSingleFetchInFlight = and {
    QIDS.forall(q => inFlight.get(q) <= 1),
    match s.session {
      | Executing(q) => inFlight.get(q) == 1
      | StreamingReadOnly(st) => and {
          not(st.eof),
          inFlight.get(st.qid) == (if (st.fetchInFlight) 1 else 0),
        }
      | InTransaction(t) =>
          if (not(t.hasActiveQuery)) and { not(t.fetchInFlight), not(t.streaming) }
          else if (t.streaming) and {
            not(t.eof),
            inFlight.get(t.qid) == (if (t.fetchInFlight) 1 else 0),
          }
          else and { not(t.fetchInFlight), inFlight.get(t.qid) == 1 }
      | Cancelling(c) => inFlight.get(c.qid) <= 1
      | _ => true
    },
  }

  /// (4) The tab is never Closed while an explicit user transaction is open;
  /// leaving a user tx to Closed happens only via an explicit
  /// ConfirmCloseCommit (with COMMIT) or ConfirmCloseRollback (with ROLLBACK).
  /// The prompt is only ever pending while a user tx is open.
  /// StreamingReadOnly is NOT a user tx: it closes directly (portal released).
  val InvNoCloseWithOpenTx = and {
    s.tab == Closed implies not(isUserTxOpen(s.session)),
    s.tab == ClosePromptPending implies isUserTxOpen(s.session),
    (s.tab == Closed and prev.tab != Closed and isUserTxOpen(prev.session)) implies or {
      lastInput == ConfirmCloseCommit and hasEffect(lastEffects, TxCommit),
      lastInput == ConfirmCloseRollback and hasEffect(lastEffects, TxRollback),
    },
  }

  /// Results of the inputs that must settle a `Cancelling(qid)` state:
  /// Cancelled, Error, EOF page (race; empty and non-empty), ConnectionLost.
  /// (Handlers are called directly; `coreStep` dispatches to exactly these.)
  pure def settlingResults(st: CoreState, q: int): List[(CoreState, List[Effect])] = List(
    onQueryOutcome(st, q, QueryCancelled(q)),
    onQueryOutcome(st, q, QueryFailed(q)),
    onPage(st, { qid: q, count: 0, eof: true }),
    onPage(st, { qid: q, count: 1, eof: true }),
    onConnectionLost(st),
  )

  /// (5) From every reachable Cancelling state, each of Cancelled / Error /
  /// EOF-page (race) / ConnectionLost leaves Cancelling with exactly one
  /// terminal effect for that qid (no deadlock, no double terminal). Entering
  /// Cancelling always emits exactly the out-of-band SendCancel, and a
  /// connection exists (so the driver can answer).
  val InvCancelAlwaysSettles = match s.session {
    | Cancelling(c) => and {
        s.sessionConnected,
        isCancelling(prev.session) or lastEffects == List(SendCancel(c.qid)),
        settlingResults(s, c.qid).foldl(true, (ok, r) =>
          ok and not(isCancelling(r._1.session)) and countTerminalsFor(r._2, c.qid) == 1),
      }
    | _ => true
  }

  /// (6) Lazy session open: opening a tab never connects; the session is only
  /// connected after an ExecuteQuery was accepted in this tab; OpenSession is
  /// only emitted by ExecuteQuery or an explicit Reconnect.
  val InvLazySessionOpen = and {
    isOpenTab(lastInput) implies (not(s.sessionConnected) and lastEffects == NO_EFFECTS),
    s.sessionConnected implies executedSinceOpen,
    hasEffect(lastEffects, OpenSession) implies (lastInput == ExecuteQuery or lastInput == Reconnect),
  }

  val InvAll = and {
    InvExactOnceTerminal,
    InvStaleIgnored,
    InvSingleFetchInFlight,
    InvNoCloseWithOpenTx,
    InvCancelAlwaysSettles,
    InvLazySessionOpen,
  }

  // ===========================================================================
  // Witnesses for random simulation (`quint run --witnesses=...`): each must be
  // hit in some samples, proving the invariants are not vacuous.
  // ===========================================================================

  val WitFetchInFlight = match s.session {
    | StreamingReadOnly(st) => st.fetchInFlight
    | _ => false
  }
  val WitCancelEofRace = isCancelling(prev.session) and (match lastInput {
    | ReceivePage(p) => p.eof and p.qid == activeQid(prev.session)
    | _ => false
  })
  val WitStaleEventIgnored = eventQid(lastInput) > 0 and eventQid(lastInput) != activeQid(prev.session)
  val WitStalePageIgnored = WitStaleEventIgnored and (match lastInput { | ReceivePage(_) => true | _ => false })
  val WitClosePrompt = s.tab == ClosePromptPending
  val WitClosedFromTx = s.tab == Closed and prev.tab == ClosePromptPending
  val WitLostWhileCancelling = lastInput == ConnectionLost and isCancelling(prev.session)
  val WitReconnected = lastInput == Reconnect and s.sessionConnected

  // ===========================================================================
  // Witness tests (deterministic runs; exported as ITF traces)
  // ===========================================================================

  /// openTab -> lazy connect on executeQuery -> page -> fetchNext -> EOF page -> closeTab
  run happyStreamTest =
    initWith(AutoCommit)
      .expect(and { s.tab == Open, not(s.sessionConnected), s.session == Idle, InvAll })
      .then(executeQuery)
      .expect(and {
        s.sessionConnected,
        s.session == Executing(1),
        lastEffects == List(OpenSession, StartQuery({ qid: 1, inTx: false })),
        InvAll,
      })
      .then(receivePage(1, 2, false))
      .expect(and {
        s.session == StreamingReadOnly({ qid: 1, loaded: 2, fetchInFlight: false, eof: false }),
        lastEffects == List(AppendRows({ qid: 1, count: 2 })),
        InvAll,
      })
      .then(requestFetchNext)
      .expect(and {
        s.session == StreamingReadOnly({ qid: 1, loaded: 2, fetchInFlight: true, eof: false }),
        lastEffects == List(FetchNext(1)),
        inFlight.get(1) == 1,
        InvAll,
      })
      // a second fetch request while one is in flight is ignored
      .then(requestFetchNext)
      .expect(and { lastEffects == NO_EFFECTS, inFlight.get(1) == 1, InvAll })
      .then(receivePage(1, 1, true))
      .expect(and {
        s.session == Idle,
        s.grid == { qid: 1, rows: 3 },
        lastEffects == List(AppendRows({ qid: 1, count: 1 }), ReleasePortal(1), QueryFinished(1)),
        terminalEventsEmitted.get(1) == 1,
        InvAll,
      })
      .then(requestCloseTab)
      .expect(and {
        s.tab == Closed,
        not(s.sessionConnected),
        lastEffects == List(CloseSession, TabClosed),
        InvAll,
      })

  /// executeQuery -> page -> fetchNext -> requestCancel -> EOF page wins the
  /// race -> duplicate (router + actor) Cancelled are stale -> exactly one
  /// terminal. Then the mirror race: Cancelled wins, the in-flight page is stale.
  run cancelEofRaceTest =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 2, false))
      .then(requestFetchNext)
      .then(requestCancel)
      .expect(and {
        s.session == Cancelling({ qid: 1, returnToTx: false }),
        lastEffects == List(SendCancel(1)),
        InvAll,
      })
      // double-click cancel: no second SendCancel
      .then(requestCancel)
      .expect(and { lastEffects == NO_EFFECTS, InvAll })
      .then(receivePage(1, 1, true))
      .expect(and {
        s.session == Idle,
        lastEffects == List(AppendRows({ qid: 1, count: 1 }), ReleasePortal(1), QueryFinished(1)),
        terminalEventsEmitted.get(1) == 1,
        InvAll,
      })
      .then(receiveCancelled(1))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, terminalEventsEmitted.get(1) == 1, InvAll })
      .then(receiveCancelled(1))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, terminalEventsEmitted.get(1) == 1, InvAll })
      // mirror race: Cancelled settles first, the page still in flight is stale
      .then(executeQuery)
      .expect(and { s.session == Executing(2), lastEffects == List(StartQuery({ qid: 2, inTx: false })), InvAll })
      .then(requestCancel)
      .then(receiveCancelled(2))
      .expect(and {
        s.session == Idle,
        lastEffects == List(ReleasePortal(2), QueryCancelled(2)),
        terminalEventsEmitted.get(2) == 1,
        InvAll,
      })
      .then(receiveCancelled(2))
      .expect(and { lastEffects == NO_EFFECTS, terminalEventsEmitted.get(2) == 1, InvAll })
      .then(receivePage(2, 2, false))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, s.grid == { qid: 2, rows: 0 }, InvAll })
      // Cancelling settled by an Error
      .then(executeQuery)
      .then(requestCancel)
      .then(receiveError(3))
      .expect(and {
        s.session == Idle,
        lastEffects == List(ReleasePortal(3), QueryFailed(3)),
        terminalEventsEmitted.get(3) == 1,
        InvAll,
      })

  /// beginTx -> requestCloseTab -> prompt -> cancelClosePrompt -> requestCloseTab
  /// -> confirmCloseRollback -> Closed; reopen (lazy again) in ManualCommit ->
  /// implicit BEGIN -> requestCloseTab -> confirmCloseCommit -> Closed.
  /// Plus: a StreamingReadOnly tab closes directly without prompt.
  run closeTabOpenTxTest =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 0, true))
      .then(beginTx)
      .expect(and { s.session == TX_IDLE, lastEffects == List(TxBegin), InvAll })
      .then(requestCloseTab)
      .expect(and { s.tab == ClosePromptPending, lastEffects == List(ShowClosePrompt), InvAll })
      // modal prompt: other user inputs are ignored
      .then(executeQuery)
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      .then(cancelClosePrompt)
      .expect(and { s.tab == Open, s.session == TX_IDLE, lastEffects == List(HideClosePrompt), InvAll })
      .then(requestCloseTab)
      .then(confirmCloseRollback)
      .expect(and {
        s.tab == Closed,
        lastEffects == List(TxRollback, CloseSession, TabClosed),
        InvAll,
      })
      .then(openTab(ManualCommit))
      .expect(and { s.tab == Open, not(s.sessionConnected), InvAll })
      .then(executeQuery)
      .expect(and {
        s.session == txActive(2),
        lastEffects == List(OpenSession, TxBegin, StartQuery({ qid: 2, inTx: true })),
        InvAll,
      })
      .then(requestCloseTab)
      .expect(and { s.tab == ClosePromptPending, InvAll })
      // commit is not offered while a statement runs inside the tx
      .then(confirmCloseCommit)
      .expect(and { lastEffects == NO_EFFECTS, s.tab == ClosePromptPending, InvAll })
      .then(receivePage(2, 1, true))
      .expect(and {
        s.session == TX_IDLE,
        s.tab == ClosePromptPending,
        terminalEventsEmitted.get(2) == 1,
        InvAll,
      })
      .then(confirmCloseCommit)
      .expect(and {
        s.tab == Closed,
        lastEffects == List(TxCommit, CloseSession, TabClosed),
        InvAll,
      })
      // StreamingReadOnly (internal portal) closes directly, no prompt
      .then(openTab(AutoCommit))
      .then(executeQuery)
      .then(receivePage(3, 2, false))
      .then(requestCloseTab)
      .expect(and {
        s.tab == Closed,
        lastEffects == List(ReleasePortal(3), QueryCancelled(3), CloseSession, TabClosed),
        terminalEventsEmitted.get(3) == 1,
        InvAll,
      })

  /// Stale page/cancel/error bursts are ignored; connectionLost while
  /// Cancelling-in-tx and while InTransaction; reconnect and continue.
  run staleAndDisconnectTest =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 2, false))
      // supersede: new query releases the idle portal of qid 1
      .then(executeQuery)
      .expect(and {
        s.session == Executing(2),
        lastEffects == List(ReleasePortal(1), QueryCancelled(1), StartQuery({ qid: 2, inTx: false })),
        s.grid == { qid: 2, rows: 0 },
        InvAll,
      })
      .then(receiveError(1))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      .then(receiveCancelled(1))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      .then(receiveCancelled(2))
      .expect(and { s.session == Idle, lastEffects == List(ReleasePortal(2), QueryCancelled(2)), InvAll })
      // late first page for 2 (stale) after an unsolicited cancel
      .then(receivePage(2, 2, true))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      // explicit tx, query inside it, cancel, then the connection drops
      .then(beginTx)
      .then(executeQuery)
      .expect(and { s.session == txActive(3), lastEffects == List(StartQuery({ qid: 3, inTx: true })), InvAll })
      .then(requestCancel)
      .expect(and { s.session == Cancelling({ qid: 3, returnToTx: true }), InvAll })
      .then(connectionLost)
      .expect(and {
        s.session == Disconnected,
        not(s.sessionConnected),
        lastEffects == List(QueryFailed(3), NotifyConnectionLost(true)),
        terminalEventsEmitted.get(3) == 1,
        InvAll,
      })
      // stale events from the dead connection
      .then(receiveCancelled(3))
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      .then(executeQuery)
      .expect(and { lastEffects == NO_EFFECTS, s == prev, InvAll })
      .then(reconnect)
      .expect(and { s.session == Idle, s.sessionConnected, lastEffects == List(OpenSession), InvAll })
      .then(beginTx)
      .then(connectionLost)
      .expect(and {
        s.session == Disconnected,
        lastEffects == List(NotifyConnectionLost(true)),
        InvAll,
      })
      .then(reconnect)
      .then(executeQuery)
      .then(receivePage(4, 1, true))
      .expect(and {
        s.session == Idle,
        terminalEventsEmitted.get(4) == 1,
        QIDS.forall(q => q < s.nextQid implies terminalEventsEmitted.get(q) == 1),
        InvAll,
      })

  /// The generic `coreStep` dispatch (the Rust `step` signature) produces the
  /// same trace as the per-handler actions used everywhere else.
  run coreStepDispatchTest =
    initWith(AutoCommit)
      .then(applyInput(ExecuteQuery))
      .expect(and { s.session == Executing(1), lastEffects == List(OpenSession, StartQuery({ qid: 1, inTx: false })) })
      .then(applyInput(ReceivePage({ qid: 1, count: 2, eof: false })))
      .then(applyInput(RequestFetchNext))
      .expect(lastEffects == List(FetchNext(1)))
      .then(applyInput(RequestCancel))
      .then(applyInput(ReceivePage({ qid: 1, count: 1, eof: true })))
      .expect(and { s.session == Idle, lastEffects == List(AppendRows({ qid: 1, count: 1 }), ReleasePortal(1), QueryFinished(1)) })
      .then(applyInput(ReceiveCancelled(1)))
      .expect(and { s == prev, lastEffects == NO_EFFECTS, terminalEventsEmitted.get(1) == 1, InvAll })

  // ===========================================================================
  // Conformance traces: the exact input sequences of the tests above, without
  // intermediate `.expect`s (Quint 0.25 records the state before every
  // `.then`/`.expect`, so intermediate expects duplicate states and a trailing
  // `.then` would be dropped; one trailing `.expect` records it). Exported to
  // specs/traces/session_*.itf.json; each state is one Sans-I/O step.
  // ===========================================================================

  run happyStreamTrace =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 2, false))
      .then(requestFetchNext)
      .then(requestFetchNext)
      .then(receivePage(1, 1, true))
      .then(requestCloseTab)
      .expect(InvAll) // records the final state in ITF (Quint 0.25 quirk)

  run cancelEofRaceTrace =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 2, false))
      .then(requestFetchNext)
      .then(requestCancel)
      .then(requestCancel)
      .then(receivePage(1, 1, true))
      .then(receiveCancelled(1))
      .then(receiveCancelled(1))
      .then(executeQuery)
      .then(requestCancel)
      .then(receiveCancelled(2))
      .then(receiveCancelled(2))
      .then(receivePage(2, 2, false))
      .then(executeQuery)
      .then(requestCancel)
      .then(receiveError(3))
      .expect(InvAll) // records the final state in ITF (Quint 0.25 quirk)

  run closeTabOpenTxTrace =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 0, true))
      .then(beginTx)
      .then(requestCloseTab)
      .then(executeQuery)
      .then(cancelClosePrompt)
      .then(requestCloseTab)
      .then(confirmCloseRollback)
      .then(openTab(ManualCommit))
      .then(executeQuery)
      .then(requestCloseTab)
      .then(confirmCloseCommit)
      .then(receivePage(2, 1, true))
      .then(confirmCloseCommit)
      .then(openTab(AutoCommit))
      .then(executeQuery)
      .then(receivePage(3, 2, false))
      .then(requestCloseTab)
      .expect(InvAll) // records the final state in ITF (Quint 0.25 quirk)

  run staleAndDisconnectTrace =
    initWith(AutoCommit)
      .then(executeQuery)
      .then(receivePage(1, 2, false))
      .then(executeQuery)
      .then(receiveError(1))
      .then(receiveCancelled(1))
      .then(receiveCancelled(2))
      .then(receivePage(2, 2, true))
      .then(beginTx)
      .then(executeQuery)
      .then(requestCancel)
      .then(connectionLost)
      .then(receiveCancelled(3))
      .then(executeQuery)
      .then(reconnect)
      .then(beginTx)
      .then(connectionLost)
      .then(reconnect)
      .then(executeQuery)
      .then(receivePage(4, 1, true))
      .expect(InvAll) // records the final state in ITF (Quint 0.25 quirk)
}
