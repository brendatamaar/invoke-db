// -*- mode: Bluespec; -*-
/**
 * Q2 — Grid Edit Queue & Review SQL (Invoke DB)
 *
 * Formal model of the inline-edit queue of the result grid:
 * pending edits -> SQL review modal -> commit / rollback, with grant gating
 * and server-side rejection (Postgres RLS / triggers).
 *
 * References: docs/PRD.md (Result grid, Keamanan), docs/PLAN.md §3.A Q2,
 * docs/PHASES.md Tahap V (V.2) and Phase 3.
 *
 * ---------------------------------------------------------------------------
 * Sans-I/O alignment (crates/db-core)
 * ---------------------------------------------------------------------------
 * The whole decision logic lives in ONE pure function
 *
 *     stepPure(s: EditQueueState, i: Input): StepResult   // { state, effects }
 *
 * which is the 1-to-1 counterpart of
 *
 *     fn step(state: &EditQueueState, input: Input) -> (EditQueueState, Vec<Effect>)
 *
 * The Quint actions below only (1) pick an Input nondeterministically and
 * (2) copy the result of `stepPure` into the state variables. Every Input is
 * accepted by `step` in every phase (the Rust `step` is total): an Input that
 * is not legal in the current phase produces exactly `[Rejected(reason)]`
 * and leaves the core state untouched.
 *
 * Conformance replay of an ITF trace (states s_0 .. s_n):
 *     for k in 1..=n:
 *         (next, effects) = step(core(s_{k-1}), s_k.lastInput)
 *         assert next    == core(s_k)
 *         assert effects == s_k.lastEffects
 * where core(s) = { editState, serverRows, pendingEdits, reviewedSqlSnapshot,
 *                   executedSql, grants, lastFailure }.
 * Variables prefixed `pre` are ghost variables (copy of the pre-state) used
 * only to state transition invariants; Rust ignores them.
 *
 * Rejection precedence (Rust must check in this exact order):
 *   draft mutations (stageX, discard): DraftFrozen -> NotPermitted -> row checks
 *   phase transitions: InvalidTransition
 */
module edit_queue {

  // =========================================================================
  // Domain types
  // =========================================================================

  type RowId = int
  type Col = str
  type Value = int
  /// One grid row: column -> cell value.
  type Row = Col -> Value
  /// Server-side table contents: rowId -> (col -> value). The key set of the
  /// map is exactly the set of rows that exist on the server.
  type Rows = RowId -> Row

  type Option[a] = Some(a) | None

  type GridEditState = Clean | Dirty | Reviewing | Committing | Failed

  /// One pending mutation per row (coalesced per row, ordered by RowId).
  ///  - Update(cells): only the changed cells, never a cell equal to the
  ///    server value (normalised at stage time, so a no-op edit disappears).
  ///  - Insert(cells): full row values of a not-yet-persisted row.
  ///  - Delete: delete an existing server row.
  type RowEdit = Update(Row) | Insert(Row) | Delete
  type PendingEdits = RowId -> RowEdit

  /// Deterministic representation of the SQL shown in the review modal and
  /// executed in one transaction. Rust renders it ordered by RowId
  /// (BTreeMap), so map equality == textual SQL equality.
  type SqlStmt =
    | SqlUpdate({ row: RowId, set: Row })     // UPDATE t SET <set> WHERE pk = row
    | SqlInsert({ row: RowId, values: Row })  // INSERT INTO t (<cols>) VALUES (<values>)
    | SqlDelete(RowId)                        // DELETE FROM t WHERE pk = row
  type SqlBatch = RowId -> SqlStmt

  /// Grant flags from has_table_privilege / information_schema (UI hint only;
  /// the server still decides — see CommitPermissionDenied).
  type Grants = { canInsert: bool, canUpdate: bool, canDelete: bool }

  type CommitFailure = PermissionDenied | OtherError

  type RejectReason =
    | DraftFrozen        // draft mutation while Reviewing / Committing
    | NotPermitted       // grant flag for this mutation kind is false
    | RowNotFound        // update/delete on a row absent from the grid view
    | RowExists          // insert with an id already used (server or draft)
    | NoSuchEdit         // discard on a row without a pending edit
    | InvalidTransition  // input not legal in the current GridEditState

  // =========================================================================
  // Sans-I/O interface: Input, Effect, State, StepResult
  // =========================================================================

  type Input =
    | NoInput                                              // only in the initial state
    | StageUpdate({ row: RowId, col: Col, value: Value })
    | StageInsert({ row: RowId, values: Row })
    | StageDelete(RowId)
    | DiscardSingleEdit(RowId)
    | OpenReview
    | CloseReview
    | ConfirmCommit
    | CommitSucceeded          // driver: COMMIT ok
    | CommitPermissionDenied   // driver: SQLSTATE 42501 / RLS / trigger raise
    | CommitOtherError         // driver: any other error (tx rolled back)
    | RollbackLocal

  type Effect =
    | Rejected(RejectReason)
    | RefreshGrid                 // re-render grid view from (serverRows, pendingEdits)
    | OpenReviewModal(SqlBatch)   // show exactly this SQL to the user
    | CloseReviewModal
    | ExecuteBatch(SqlBatch)      // driver: BEGIN; stmts ordered by RowId; COMMIT (ROLLBACK on error)
    | ShowCommitError(CommitFailure)

  type EditQueueState = {
    editState: GridEditState,
    serverRows: Rows,
    pendingEdits: PendingEdits,
    reviewedSqlSnapshot: Option[SqlBatch],
    executedSql: Option[SqlBatch],
    grants: Grants,
    lastFailure: Option[CommitFailure],
  }

  type StepResult = { state: EditQueueState, effects: List[Effect] }

  // =========================================================================
  // Bounded universe (for simulation and Apalache)
  // =========================================================================

  pure val COLS: Set[Col] = Set("a", "b")
  pure val ROW_IDS: Set[RowId] = Set(1, 2, 3)
  pure val VALUES: Set[Value] = Set(0, 1, 2)

  pure val INITIAL_SERVER_ROWS: Rows = Map(
    1 -> Map("a" -> 0, "b" -> 0),
    2 -> Map("a" -> 1, "b" -> 1),
  )

  pure val ALL_GRANTS: Grants = { canInsert: true, canUpdate: true, canDelete: true }

  // =========================================================================
  // Pure helpers
  // =========================================================================

  pure def isFrozen(p: GridEditState): bool = p == Reviewing or p == Committing

  pure def isUpdate(e: RowEdit): bool = match e { | Update(_) => true | Insert(_) => false | Delete => false }
  pure def isInsert(e: RowEdit): bool = match e { | Update(_) => false | Insert(_) => true | Delete => false }
  pure def isDelete(e: RowEdit): bool = match e { | Update(_) => false | Insert(_) => false | Delete => true }

  pure def isSqlInsert(st: SqlStmt): bool =
    match st { | SqlUpdate(_) => false | SqlInsert(_) => true | SqlDelete(_) => false }
  pure def isSqlDelete(st: SqlStmt): bool =
    match st { | SqlUpdate(_) => false | SqlInsert(_) => false | SqlDelete(_) => true }

  pure def isSome(o: Option[SqlBatch]): bool = match o { | Some(_) => true | None => false }

  pure def isRejectedEffect(e: Effect): bool = match e {
    | Rejected(_) => true
    | RefreshGrid => false
    | OpenReviewModal(_) => false
    | CloseReviewModal => false
    | ExecuteBatch(_) => false
    | ShowCommitError(_) => false
  }

  pure def hasRejection(effs: List[Effect]): bool =
    effs.foldl(false, (acc, e) => acc or isRejectedEffect(e))

  /// `effs` is exactly `[Rejected(why)]` (tag-level check, cheap for Apalache).
  pure def onlyRejected(effs: List[Effect], why: RejectReason): bool = and {
    effs.length() == 1,
    effs.foldl(false, (acc, e) => acc or match e {
      | Rejected(r) => r == why
      | RefreshGrid => false
      | OpenReviewModal(_) => false
      | CloseReviewModal => false
      | ExecuteBatch(_) => false
      | ShowCommitError(_) => false
    }),
  }

  pure def showsCommitError(effs: List[Effect], why: CommitFailure): bool =
    effs.foldl(false, (acc, e) => acc or match e {
      | Rejected(_) => false
      | RefreshGrid => false
      | OpenReviewModal(_) => false
      | CloseReviewModal => false
      | ExecuteBatch(_) => false
      | ShowCommitError(f) => f == why
    })

  /// Some effect `ExecuteBatch(b)` with `Some(b) == expected`.
  pure def executesBatch(effs: List[Effect], expected: Option[SqlBatch]): bool =
    effs.foldl(false, (acc, e) => acc or match e {
      | Rejected(_) => false
      | RefreshGrid => false
      | OpenReviewModal(_) => false
      | CloseReviewModal => false
      | ExecuteBatch(b) => Some(b) == expected
      | ShowCommitError(_) => false
    })

  /// Some effect `OpenReviewModal(b)` with `Some(b) == expected`.
  pure def showsReview(effs: List[Effect], expected: Option[SqlBatch]): bool =
    effs.foldl(false, (acc, e) => acc or match e {
      | Rejected(_) => false
      | RefreshGrid => false
      | OpenReviewModal(b) => Some(b) == expected
      | CloseReviewModal => false
      | ExecuteBatch(_) => false
      | ShowCommitError(_) => false
    })

  /// Remove one key from a map.
  pure def removeKey(m: PendingEdits, k: RowId): PendingEdits =
    m.keys().exclude(Set(k)).mapBy(x => m.get(x))

  pure def removeCol(m: Row, k: Col): Row =
    m.keys().exclude(Set(k)).mapBy(x => m.get(x))

  /// Overlay changed cells on top of a base row.
  pure def overlay(base: Row, changes: Row): Row =
    base.keys().mapBy(c => if (changes.keys().contains(c)) changes.get(c) else base.get(c))

  /// Effective grid view = server rows with the pending draft applied.
  pure def viewOf(server: Rows, pending: PendingEdits): Rows = {
    val deleted = pending.keys().filter(r => isDelete(pending.get(r)))
    val inserted = pending.keys().filter(r => isInsert(pending.get(r)))
    server.keys().exclude(deleted).union(inserted).mapBy(r =>
      if (pending.keys().contains(r))
        match pending.get(r) {
          | Update(m) => overlay(server.get(r), m)
          | Insert(m) => m
          | Delete => server.get(r)
        }
      else server.get(r)
    )
  }

  /// Deterministic SQL rendering of the draft (one statement per row).
  pure def renderSql(pending: PendingEdits): SqlBatch =
    pending.keys().mapBy(r =>
      match pending.get(r) {
        | Update(m) => SqlUpdate({ row: r, set: m })
        | Insert(m) => SqlInsert({ row: r, values: m })
        | Delete => SqlDelete(r)
      }
    )

  /// Effect of a successfully committed batch on the server.
  pure def applyBatch(server: Rows, batch: SqlBatch): Rows = {
    val deleted = batch.keys().filter(r => isSqlDelete(batch.get(r)))
    val inserted = batch.keys().filter(r => isSqlInsert(batch.get(r)))
    server.keys().exclude(deleted).union(inserted).mapBy(r =>
      if (batch.keys().contains(r))
        match batch.get(r) {
          | SqlUpdate(u) => overlay(server.get(r), u.set)
          | SqlInsert(ins) => ins.values
          | SqlDelete(_) => server.get(r)
        }
      else server.get(r)
    )
  }

  /// Is `row` a visible row in the grid view (server row not deleted, or a
  /// draft insert)?
  pure def rowVisible(s: EditQueueState, row: RowId): bool =
    if (s.pendingEdits.keys().contains(row))
      not(isDelete(s.pendingEdits.get(row)))
    else s.serverRows.keys().contains(row)

  pure def reject(s: EditQueueState, why: RejectReason): StepResult =
    { state: s, effects: [Rejected(why)] }

  /// Commit an accepted draft mutation: phase follows emptiness of the draft,
  /// any stale review snapshot / receipt / failure is discarded.
  pure def withDraft(s: EditQueueState, pending: PendingEdits): StepResult = {
    state: s.with("pendingEdits", pending)
            .with("editState", if (pending.keys() == Set()) Clean else Dirty)
            .with("reviewedSqlSnapshot", None)
            .with("executedSql", None)
            .with("lastFailure", None),
    effects: [RefreshGrid],
  }

  // =========================================================================
  // The pure Sans-I/O transition function  (== Rust `step`)
  // =========================================================================

  pure def stepStageUpdate(s: EditQueueState, row: RowId, col: Col, value: Value): StepResult =
    if (isFrozen(s.editState)) reject(s, DraftFrozen)
    else if (not(s.grants.canUpdate)) reject(s, NotPermitted)
    else if (not(rowVisible(s, row))) reject(s, RowNotFound)
    else if (s.pendingEdits.keys().contains(row) and isInsert(s.pendingEdits.get(row)))
      // editing a cell of a not-yet-persisted row folds into its INSERT
      match s.pendingEdits.get(row) {
        | Insert(m) => withDraft(s, s.pendingEdits.put(row, Insert(m.put(col, value))))
        | Update(_) => reject(s, RowNotFound)   // unreachable
        | Delete => reject(s, RowNotFound)      // unreachable
      }
    else {
      // existing server row, possibly with a previous Update
      val prev: Row = if (s.pendingEdits.keys().contains(row))
                        match s.pendingEdits.get(row) {
                          | Update(m) => m
                          | Insert(m) => m     // unreachable
                          | Delete => Map()    // unreachable
                        }
                      else Map()
      val changes: Row =
        if (s.serverRows.get(row).get(col) == value) removeCol(prev, col)   // back to server value
        else prev.put(col, value)
      if (changes.keys() == Set()) withDraft(s, removeKey(s.pendingEdits, row))
      else withDraft(s, s.pendingEdits.put(row, Update(changes)))
    }

  pure def stepStageInsert(s: EditQueueState, row: RowId, values: Row): StepResult =
    if (isFrozen(s.editState)) reject(s, DraftFrozen)
    else if (not(s.grants.canInsert)) reject(s, NotPermitted)
    else if (s.serverRows.keys().contains(row) or s.pendingEdits.keys().contains(row)) reject(s, RowExists)
    else withDraft(s, s.pendingEdits.put(row, Insert(values)))

  pure def stepStageDelete(s: EditQueueState, row: RowId): StepResult =
    if (isFrozen(s.editState)) reject(s, DraftFrozen)
    else if (not(s.grants.canDelete)) reject(s, NotPermitted)
    // only persisted, not-yet-deleted rows; a draft insert is removed with DiscardSingleEdit
    else if (not(s.serverRows.keys().contains(row))) reject(s, RowNotFound)
    else if (s.pendingEdits.keys().contains(row) and isDelete(s.pendingEdits.get(row))) reject(s, RowNotFound)
    else withDraft(s, s.pendingEdits.put(row, Delete))

  pure def stepDiscard(s: EditQueueState, row: RowId): StepResult =
    if (isFrozen(s.editState)) reject(s, DraftFrozen)
    else if (not(s.pendingEdits.keys().contains(row))) reject(s, NoSuchEdit)
    else withDraft(s, removeKey(s.pendingEdits, row))

  pure def stepOpenReview(s: EditQueueState): StepResult =
    if (s.editState == Dirty or s.editState == Failed) {
      val batch = renderSql(s.pendingEdits)
      {
        state: s.with("editState", Reviewing)
                .with("reviewedSqlSnapshot", Some(batch))
                .with("executedSql", None)
                .with("lastFailure", None),
        effects: [OpenReviewModal(batch)],
      }
    } else reject(s, InvalidTransition)

  pure def stepCloseReview(s: EditQueueState): StepResult =
    if (s.editState == Reviewing) {
      state: s.with("editState", Dirty).with("reviewedSqlSnapshot", None),
      effects: [CloseReviewModal],
    } else reject(s, InvalidTransition)

  /// Executes exactly the reviewed snapshot (never re-renders the draft).
  pure def stepConfirmCommit(s: EditQueueState): StepResult =
    if (s.editState == Reviewing)
      match s.reviewedSqlSnapshot {
        | Some(batch) => {
            state: s.with("editState", Committing).with("executedSql", Some(batch)),
            effects: [ExecuteBatch(batch)],
          }
        | None => reject(s, InvalidTransition)   // unreachable
      }
    else reject(s, InvalidTransition)

  /// Server applied the batch. reviewedSqlSnapshot/executedSql are kept as
  /// the commit receipt until the next draft mutation or rollbackLocal.
  pure def stepCommitSucceeded(s: EditQueueState): StepResult =
    if (s.editState == Committing)
      match s.executedSql {
        | Some(batch) => {
            state: s.with("editState", Clean)
                    .with("serverRows", applyBatch(s.serverRows, batch))
                    .with("pendingEdits", Map()),
            effects: [CloseReviewModal, RefreshGrid],
          }
        | None => reject(s, InvalidTransition)   // unreachable
      }
    else reject(s, InvalidTransition)

  /// Server rejected the transaction: nothing applied, draft kept for inspection.
  pure def stepCommitFailed(s: EditQueueState, why: CommitFailure): StepResult =
    if (s.editState == Committing) {
      state: s.with("editState", Failed).with("lastFailure", Some(why)),
      effects: [CloseReviewModal, ShowCommitError(why)],
    } else reject(s, InvalidTransition)

  pure def stepRollbackLocal(s: EditQueueState): StepResult =
    if (s.editState == Clean or s.editState == Dirty or s.editState == Failed) {
      state: s.with("editState", Clean)
              .with("pendingEdits", Map())
              .with("reviewedSqlSnapshot", None)
              .with("executedSql", None)
              .with("lastFailure", None),
      effects: [RefreshGrid],
    } else reject(s, InvalidTransition)

  pure def stepPure(s: EditQueueState, i: Input): StepResult =
    match i {
      | NoInput => reject(s, InvalidTransition)
      | StageUpdate(u) => stepStageUpdate(s, u.row, u.col, u.value)
      | StageInsert(ins) => stepStageInsert(s, ins.row, ins.values)
      | StageDelete(r) => stepStageDelete(s, r)
      | DiscardSingleEdit(r) => stepDiscard(s, r)
      | OpenReview => stepOpenReview(s)
      | CloseReview => stepCloseReview(s)
      | ConfirmCommit => stepConfirmCommit(s)
      | CommitSucceeded => stepCommitSucceeded(s)
      | CommitPermissionDenied => stepCommitFailed(s, PermissionDenied)
      | CommitOtherError => stepCommitFailed(s, OtherError)
      | RollbackLocal => stepRollbackLocal(s)
    }

  // =========================================================================
  // State variables
  // =========================================================================

  var editState: GridEditState
  var serverRows: Rows
  var pendingEdits: PendingEdits
  var reviewedSqlSnapshot: Option[SqlBatch]
  var executedSql: Option[SqlBatch]
  var grants: Grants
  var lastFailure: Option[CommitFailure]
  // trace conformance
  var lastInput: Input
  var lastEffects: List[Effect]
  // ghost: pre-state of the last step (for transition invariants only)
  var prePhase: GridEditState
  var prePendingEdits: PendingEdits
  var preServerRows: Rows

  val core: EditQueueState = {
    editState: editState,
    serverRows: serverRows,
    pendingEdits: pendingEdits,
    reviewedSqlSnapshot: reviewedSqlSnapshot,
    executedSql: executedSql,
    grants: grants,
    lastFailure: lastFailure,
  }

  // =========================================================================
  // Actions
  // =========================================================================

  action initWith(g: Grants): bool = all {
    editState' = Clean,
    serverRows' = INITIAL_SERVER_ROWS,
    pendingEdits' = Map(),
    reviewedSqlSnapshot' = None,
    executedSql' = None,
    grants' = g,
    lastFailure' = None,
    lastInput' = NoInput,
    lastEffects' = List(),
    prePhase' = Clean,
    prePendingEdits' = Map(),
    preServerRows' = INITIAL_SERVER_ROWS,
  }

  action init = {
    nondet ci = Bool.oneOf()
    nondet cu = Bool.oneOf()
    nondet cd = Bool.oneOf()
    initWith({ canInsert: ci, canUpdate: cu, canDelete: cd })
  }

  /// Copy a StepResult into the state variables (the Sans-I/O shell).
  action applyResult(i: Input, r: StepResult): bool = all {
    editState' = r.state.editState,
    serverRows' = r.state.serverRows,
    pendingEdits' = r.state.pendingEdits,
    reviewedSqlSnapshot' = r.state.reviewedSqlSnapshot,
    executedSql' = r.state.executedSql,
    grants' = r.state.grants,
    lastFailure' = r.state.lastFailure,
    lastInput' = i,
    lastEffects' = r.effects,
    prePhase' = editState,
    prePendingEdits' = pendingEdits,
    preServerRows' = serverRows,
  }

  /// Feed one Input through the full dispatcher `stepPure` (== Rust `step`).
  action doStep(i: Input): bool = applyResult(i, stepPure(core, i))

  // Per-input actions call the matching branch of `stepPure` directly. This is
  // semantically identical to `doStep(i)` (stepPure only dispatches on the
  // constructor of `i`) but avoids a symbolic 12-way `match` per transition
  // in Apalache. Equivalence is checked by simulating `stepViaDispatch`.
  action stageUpdate = {
    nondet r = ROW_IDS.oneOf()
    nondet c = COLS.oneOf()
    nondet v = VALUES.oneOf()
    applyResult(StageUpdate({ row: r, col: c, value: v }), stepStageUpdate(core, r, c, v))
  }
  action stageInsert = {
    nondet r = ROW_IDS.oneOf()
    nondet v = VALUES.oneOf()
    val values = COLS.mapBy(_ => v)
    applyResult(StageInsert({ row: r, values: values }), stepStageInsert(core, r, values))
  }
  action stageDelete = {
    nondet r = ROW_IDS.oneOf()
    applyResult(StageDelete(r), stepStageDelete(core, r))
  }
  action discardSingleEdit = {
    nondet r = ROW_IDS.oneOf()
    applyResult(DiscardSingleEdit(r), stepDiscard(core, r))
  }
  action openReview = applyResult(OpenReview, stepOpenReview(core))
  action closeReview = applyResult(CloseReview, stepCloseReview(core))
  action confirmCommit = applyResult(ConfirmCommit, stepConfirmCommit(core))
  action commitSucceeded = applyResult(CommitSucceeded, stepCommitSucceeded(core))
  action commitPermissionDenied =
    applyResult(CommitPermissionDenied, stepCommitFailed(core, PermissionDenied))
  action commitOtherError = applyResult(CommitOtherError, stepCommitFailed(core, OtherError))
  action rollbackLocal = applyResult(RollbackLocal, stepRollbackLocal(core))

  action step = any {
    stageUpdate,
    stageInsert,
    stageDelete,
    discardSingleEdit,
    openReview,
    closeReview,
    confirmCommit,
    commitSucceeded,
    commitPermissionDenied,
    commitOtherError,
    rollbackLocal,
  }

  /// Same transition relation, but every Input goes through `stepPure`.
  /// Simulated with `quint run --step=stepViaDispatch` (dispatcher check).
  action stepViaDispatch = {
    nondet r = ROW_IDS.oneOf()
    nondet c = COLS.oneOf()
    nondet v = VALUES.oneOf()
    nondet i = Set(
      StageUpdate({ row: r, col: c, value: v }),
      StageInsert({ row: r, values: COLS.mapBy(_ => v) }),
      StageDelete(r),
      DiscardSingleEdit(r),
      OpenReview,
      CloseReview,
      ConfirmCommit,
      CommitSucceeded,
      CommitPermissionDenied,
      CommitOtherError,
      RollbackLocal,
    ).oneOf()
    doStep(i)
  }

  // =========================================================================
  // Invariants
  // =========================================================================

  val lastRejected: bool = hasRejection(lastEffects)
  val lastAccepted: bool = not(lastRejected)

  /// 1. Zero discrepancy between the SQL the user reviewed and the SQL executed.
  val InvReviewedEqualsExecuted: bool = and {
    // whenever something was (or is being) executed, it is the reviewed snapshot
    isSome(executedSql) implies executedSql == reviewedSqlSnapshot,
    // committing / commit completed with failure: a batch is in flight / was sent
    (editState == Committing or editState == Failed) implies isSome(executedSql),
    // the snapshot always describes exactly the (frozen) draft
    (editState == Reviewing or editState == Committing or editState == Failed)
      implies reviewedSqlSnapshot == Some(renderSql(pendingEdits)),
    // the modal shows exactly the snapshot; the driver is sent exactly the snapshot
    (lastInput == OpenReview and lastAccepted) implies showsReview(lastEffects, reviewedSqlSnapshot),
    (lastInput == ConfirmCommit and lastAccepted) implies and {
      executesBatch(lastEffects, reviewedSqlSnapshot),
      executesBatch(lastEffects, executedSql),
    },
    // commit completed successfully: the server applied exactly the executed batch
    (lastInput == CommitSucceeded and lastAccepted) implies
      match executedSql {
        | Some(b) => and {
            reviewedSqlSnapshot == Some(b),
            serverRows == applyBatch(preServerRows, b),
          }
        | None => false
      },
  }

  /// 2. The draft is immutable while the review modal is open or a commit is in flight.
  val InvFrozenDuringReviewAndCommit: bool = and {
    // any step taken from Reviewing/Committing keeps the draft, except the
    // successful commit that flushes it to the server
    (isFrozen(prePhase) and not(lastInput == CommitSucceeded and lastAccepted))
      implies pendingEdits == prePendingEdits,
    // every draft-mutating input in a frozen phase is rejected with DraftFrozen
    isFrozen(prePhase) implies
      match lastInput {
        | StageUpdate(_) => onlyRejected(lastEffects, DraftFrozen)
        | StageInsert(_) => onlyRejected(lastEffects, DraftFrozen)
        | StageDelete(_) => onlyRejected(lastEffects, DraftFrozen)
        | DiscardSingleEdit(_) => onlyRejected(lastEffects, DraftFrozen)
        | _ => true
      },
  }

  /// 3. Local rollback restores the grid to exactly the server state.
  val InvRollbackRestoresServerState: bool = and {
    (lastInput == RollbackLocal and lastAccepted) implies and {
      editState == Clean,
      pendingEdits.keys() == Set(),
      reviewedSqlSnapshot == None,
      executedSql == None,
      viewOf(serverRows, pendingEdits) == serverRows,
      serverRows == preServerRows,
    },
    // Clean always means: grid view == server
    editState == Clean implies viewOf(serverRows, pendingEdits) == serverRows,
  }

  /// 4. A mutation kind can only be staged when its grant flag is true.
  val InvGrantEnforcement: bool = and {
    // per accepted input
    match lastInput {
      | StageUpdate(_) => lastAccepted implies grants.canUpdate
      | StageInsert(_) => lastAccepted implies grants.canInsert
      | StageDelete(_) => lastAccepted implies grants.canDelete
      | _ => true
    },
    // state-level: the draft never holds a mutation without its grant
    pendingEdits.keys().forall(r =>
      match pendingEdits.get(r) {
        | Update(_) => grants.canUpdate
        | Insert(_) => grants.canInsert
        | Delete => grants.canDelete
      }
    ),
  }

  /// 5. A server-side rejection (RLS / trigger) changes nothing on the server
  ///    and keeps the draft (and its reviewed SQL) for inspection / discard.
  val InvRlsFailurePreservesDraft: bool = and {
    (lastInput == CommitPermissionDenied and lastAccepted) implies and {
      editState == Failed,
      lastFailure == Some(PermissionDenied),
      serverRows == preServerRows,
      pendingEdits == prePendingEdits,
      pendingEdits.keys() != Set(),
      lastEffects.length() == 2,
      showsCommitError(lastEffects, PermissionDenied),
    },
    editState == Failed implies and {
      pendingEdits.keys() != Set(),
      lastFailure != None,
      reviewedSqlSnapshot == Some(renderSql(pendingEdits)),
    },
  }

  // ---- auxiliary invariants (structural sanity; also checked) -------------

  /// Phase / draft coherence.
  val InvPhaseConsistent: bool = and {
    (editState == Clean) implies pendingEdits.keys() == Set(),
    (editState != Clean) implies pendingEdits.keys() != Set(),
    (editState == Dirty) implies (reviewedSqlSnapshot == None and executedSql == None),
    (editState == Reviewing) implies executedSql == None,
    (lastFailure != None) iff (editState == Failed),
    // Update entries are normalised: never empty, never equal to the server value
    pendingEdits.keys().forall(r =>
      match pendingEdits.get(r) {
        | Update(m) => and {
            serverRows.keys().contains(r),
            m.keys() != Set(),
            m.keys().forall(c => m.get(c) != serverRows.get(r).get(c)),
          }
        | Insert(_) => not(serverRows.keys().contains(r))
        | Delete => serverRows.keys().contains(r)
      }
    ),
  }

  /// Only a successful commit changes the server; rejected inputs change nothing.
  val InvServerOnlyChangesOnCommit: bool = and {
    not(lastInput == CommitSucceeded and lastAccepted) implies serverRows == preServerRows,
    lastRejected implies and {
      editState == prePhase,
      pendingEdits == prePendingEdits,
      serverRows == preServerRows,
    },
  }

  /// Committing the reviewed batch yields exactly the grid view the user saw.
  val InvBatchMatchesView: bool =
    isFrozen(editState) implies
      applyBatch(serverRows, renderSql(pendingEdits)) == viewOf(serverRows, pendingEdits)

  // ---- witnesses (`quint run --witnesses ...` counts traces reaching them;
  //      a non-zero count proves the invariant antecedents are not vacuous)

  val WitSuccessfulCommit: bool = lastInput == CommitSucceeded and lastAccepted
  val WitMultiStmtCommit: bool =
    lastInput == CommitSucceeded and lastAccepted and prePendingEdits.keys().size() >= 2
  val WitPermissionDenied: bool = lastInput == CommitPermissionDenied and lastAccepted
  val WitOtherError: bool = lastInput == CommitOtherError and lastAccepted
  val WitRollbackFromFailed: bool =
    prePhase == Failed and lastInput == RollbackLocal and lastAccepted
  val WitRollbackDirtyDraft: bool =
    lastInput == RollbackLocal and lastAccepted and prePendingEdits.keys() != Set()
  val WitGrantRejection: bool = onlyRejected(lastEffects, NotPermitted)
  val WitFrozenRejection: bool = onlyRejected(lastEffects, DraftFrozen)
  val WitInsertCommitted: bool =
    lastInput == CommitSucceeded and lastAccepted and serverRows.keys().contains(3)

  // =========================================================================
  // Witness tests (deterministic runs)
  // Each `run` drives only real Inputs through `doStep` (== Rust `step`) and
  // checks intermediate states with `.expect`, so the exported ITF traces
  // contain no synthetic steps.
  // =========================================================================

  /// stage update + insert + delete -> review -> commit -> success -> Clean
  run commitHappyTest =
    initWith(ALL_GRANTS)
      .then(doStep(StageUpdate({ row: 1, col: "a", value: 2 })))
      .then(doStep(StageInsert({ row: 3, values: Map("a" -> 2, "b" -> 2) })))
      .then(doStep(StageDelete(2)))
      .then(all {
        assert(and {
          editState == Dirty,
          lastEffects == [RefreshGrid],
          viewOf(serverRows, pendingEdits) ==
            Map(1 -> Map("a" -> 2, "b" -> 0), 3 -> Map("a" -> 2, "b" -> 2)),
        }),
        doStep(OpenReview),
      })
      .then(all {
        assert(and {
          editState == Reviewing,
          reviewedSqlSnapshot == Some(Map(
            1 -> SqlUpdate({ row: 1, set: Map("a" -> 2) }),
            2 -> SqlDelete(2),
            3 -> SqlInsert({ row: 3, values: Map("a" -> 2, "b" -> 2) }),
          )),
          lastEffects == [OpenReviewModal(renderSql(pendingEdits))],
        }),
        doStep(ConfirmCommit),
      })
      .then(all {
        assert(and {
          editState == Committing,
          executedSql == reviewedSqlSnapshot,
          lastEffects == [ExecuteBatch(renderSql(pendingEdits))],
        }),
        doStep(CommitSucceeded),
      })
      // the committed insert is now a normal server row; a new draft clears the receipt
      .then(all {
        assert(and {
          editState == Clean,
          pendingEdits.keys() == Set(),
          serverRows == Map(1 -> Map("a" -> 2, "b" -> 0), 3 -> Map("a" -> 2, "b" -> 2)),
          executedSql == reviewedSqlSnapshot,   // commit receipt
          lastEffects == [CloseReviewModal, RefreshGrid],
        }),
        doStep(StageUpdate({ row: 3, col: "b", value: 0 })),
      })
      // setting the cell back to the server value removes the edit (normalisation)
      .then(all {
        assert(and {
          editState == Dirty,
          pendingEdits == Map(3 -> Update(Map("b" -> 0))),
          reviewedSqlSnapshot == None,
          executedSql == None,
        }),
        doStep(StageUpdate({ row: 3, col: "b", value: 2 })),
      })
      .expect(and {
        editState == Clean,
        pendingEdits.keys() == Set(),
      })

  /// stage -> review -> (frozen) -> close review -> rollback -> Clean == server
  run rollbackLocalTest =
    initWith(ALL_GRANTS)
      .then(doStep(StageUpdate({ row: 2, col: "b", value: 0 })))
      .then(doStep(StageDelete(1)))
      .then(doStep(StageInsert({ row: 3, values: Map("a" -> 1, "b" -> 1) })))
      .then(doStep(OpenReview))
      .then(all {
        assert(editState == Reviewing),
        doStep(StageUpdate({ row: 2, col: "a", value: 2 })),   // draft is frozen
      })
      .then(all {
        assert(and {
          lastEffects == [Rejected(DraftFrozen)],
          editState == Reviewing,
          pendingEdits == prePendingEdits,
        }),
        doStep(RollbackLocal),   // must close the review first
      })
      .then(all {
        assert(lastEffects == [Rejected(InvalidTransition)]),
        doStep(CloseReview),
      })
      .then(all {
        assert(and {
          editState == Dirty,
          reviewedSqlSnapshot == None,
          lastEffects == [CloseReviewModal],
        }),
        doStep(RollbackLocal),
      })
      .expect(and {
        editState == Clean,
        pendingEdits.keys() == Set(),
        reviewedSqlSnapshot == None,
        serverRows == INITIAL_SERVER_ROWS,
        viewOf(serverRows, pendingEdits) == INITIAL_SERVER_ROWS,
        lastEffects == [RefreshGrid],
      })

  /// grant=true -> review -> commit -> RLS denies -> Failed (server unchanged,
  /// draft preserved) -> retry (re-review) denied again -> rollbackLocal
  run rlsPermissionDeniedTest =
    initWith(ALL_GRANTS)
      .then(doStep(StageUpdate({ row: 1, col: "b", value: 1 })))
      .then(doStep(StageDelete(2)))
      .then(doStep(OpenReview))
      .then(doStep(ConfirmCommit))
      .then(doStep(CommitPermissionDenied))
      .then(all {
        assert(and {
          editState == Failed,
          lastFailure == Some(PermissionDenied),
          serverRows == INITIAL_SERVER_ROWS,
          pendingEdits == Map(1 -> Update(Map("b" -> 1)), 2 -> Delete),
          reviewedSqlSnapshot == executedSql,
          lastEffects == [CloseReviewModal, ShowCommitError(PermissionDenied)],
        }),
        doStep(OpenReview),   // retry: re-review the same draft
      })
      .then(all {
        assert(and {
          editState == Reviewing,
          executedSql == None,
          lastFailure == None,
        }),
        doStep(ConfirmCommit),
      })
      .then(doStep(CommitPermissionDenied))
      .then(all {
        assert(and {
          editState == Failed,
          serverRows == INITIAL_SERVER_ROWS,
        }),
        doStep(RollbackLocal),
      })
      .expect(and {
        editState == Clean,
        pendingEdits.keys() == Set(),
        reviewedSqlSnapshot == None,
        executedSql == None,
        lastFailure == None,
        viewOf(serverRows, pendingEdits) == serverRows,
        serverRows == INITIAL_SERVER_ROWS,
      })

  /// Failed (other error) -> discard one edit -> Dirty -> review -> commit ok
  run otherErrorDiscardRetryTest =
    initWith(ALL_GRANTS)
      .then(doStep(StageUpdate({ row: 1, col: "a", value: 1 })))
      .then(doStep(StageUpdate({ row: 2, col: "a", value: 0 })))
      .then(doStep(OpenReview))
      .then(doStep(ConfirmCommit))
      .then(doStep(CommitOtherError))
      .then(all {
        assert(and {
          editState == Failed,
          lastFailure == Some(OtherError),
          serverRows == INITIAL_SERVER_ROWS,
          lastEffects == [CloseReviewModal, ShowCommitError(OtherError)],
        }),
        doStep(DiscardSingleEdit(2)),
      })
      .then(all {
        assert(and {
          editState == Dirty,
          pendingEdits == Map(1 -> Update(Map("a" -> 1))),
          reviewedSqlSnapshot == None,
          executedSql == None,
          lastFailure == None,
        }),
        doStep(OpenReview),
      })
      .then(doStep(ConfirmCommit))
      .then(doStep(CommitSucceeded))
      .expect(and {
        editState == Clean,
        serverRows == Map(1 -> Map("a" -> 1, "b" -> 0), 2 -> Map("a" -> 1, "b" -> 1)),
      })

  /// Grants false -> every stage input of that kind is rejected, state unchanged.
  run grantDeniedTest =
    initWith({ canInsert: false, canUpdate: false, canDelete: false })
      .then(doStep(StageUpdate({ row: 1, col: "a", value: 2 })))
      .then(all {
        assert(and { lastEffects == [Rejected(NotPermitted)], editState == Clean }),
        doStep(StageInsert({ row: 3, values: Map("a" -> 0, "b" -> 0) })),
      })
      .then(all {
        assert(lastEffects == [Rejected(NotPermitted)]),
        doStep(StageDelete(1)),
      })
      .then(all {
        assert(and {
          lastEffects == [Rejected(NotPermitted)],
          editState == Clean,
          pendingEdits.keys() == Set(),
        }),
        doStep(OpenReview),
      })
      .expect(lastEffects == [Rejected(InvalidTransition)])

  /// Partial grants: insert allowed, update/delete gated; row validity checks.
  run partialGrantAndRowChecksTest =
    initWith({ canInsert: true, canUpdate: false, canDelete: true })
      .then(doStep(StageInsert({ row: 1, values: Map("a" -> 0, "b" -> 0) })))
      .then(all {
        assert(lastEffects == [Rejected(RowExists)]),
        doStep(StageInsert({ row: 3, values: Map("a" -> 0, "b" -> 0) })),
      })
      .then(all {
        assert(editState == Dirty),
        doStep(StageUpdate({ row: 3, col: "a", value: 1 })),
      })
      .then(all {
        assert(lastEffects == [Rejected(NotPermitted)]),
        doStep(StageDelete(3)),   // draft insert: use DiscardSingleEdit instead
      })
      .then(all {
        assert(lastEffects == [Rejected(RowNotFound)]),
        doStep(StageDelete(1)),
      })
      .then(all {
        assert(pendingEdits == Map(1 -> Delete, 3 -> Insert(Map("a" -> 0, "b" -> 0)))),
        doStep(StageDelete(1)),   // already deleted
      })
      .then(all {
        assert(lastEffects == [Rejected(RowNotFound)]),
        doStep(DiscardSingleEdit(2)),
      })
      .then(all {
        assert(lastEffects == [Rejected(NoSuchEdit)]),
        doStep(DiscardSingleEdit(3)),
      })
      .then(all {
        assert(pendingEdits == Map(1 -> Delete)),
        doStep(DiscardSingleEdit(1)),
      })
      .expect(and { editState == Clean, pendingEdits.keys() == Set() })

  /// Editing a cell of a draft insert folds into its INSERT statement.
  run editDraftInsertTest =
    initWith(ALL_GRANTS)
      .then(doStep(StageInsert({ row: 3, values: Map("a" -> 0, "b" -> 0) })))
      .then(doStep(StageUpdate({ row: 3, col: "b", value: 2 })))
      .then(all {
        assert(pendingEdits == Map(3 -> Insert(Map("a" -> 0, "b" -> 2)))),
        doStep(OpenReview),
      })
      .then(all {
        assert(reviewedSqlSnapshot ==
          Some(Map(3 -> SqlInsert({ row: 3, values: Map("a" -> 0, "b" -> 2) })))),
        doStep(ConfirmCommit),
      })
      .then(doStep(CommitSucceeded))
      .expect(serverRows == INITIAL_SERVER_ROWS.put(3, Map("a" -> 0, "b" -> 2)))

  /// Server responses outside Committing are rejected (stale / duplicate).
  run staleServerResponseTest =
    initWith(ALL_GRANTS)
      .then(doStep(CommitSucceeded))
      .then(all {
        assert(lastEffects == [Rejected(InvalidTransition)]),
        doStep(StageUpdate({ row: 1, col: "a", value: 1 })),
      })
      .then(doStep(OpenReview))
      .then(doStep(CommitPermissionDenied))
      .then(all {
        assert(and {
          lastEffects == [Rejected(InvalidTransition)],
          editState == Reviewing,
        }),
        doStep(ConfirmCommit),
      })
      .then(doStep(CommitSucceeded))
      .then(doStep(CommitSucceeded))
      .expect(and {
        lastEffects == [Rejected(InvalidTransition)],
        serverRows == Map(1 -> Map("a" -> 1, "b" -> 0), 2 -> Map("a" -> 1, "b" -> 1)),
      })
}
