//! Q2 Sans-I/O grid inline-edit queue and SQL review state machine.
//!
//! 1-to-1 translation of `specs/quint/edit_queue.qnt` (`stepPure`, `viewOf`,
//! `renderSql`, `applyBatch` and every helper). [`step`] is total: an input
//! that is not legal in the current phase yields exactly
//! `[Rejected(reason)]` and leaves the state untouched.
//!
//! Rejection precedence (checked in this exact order):
//! - draft mutations (stage*, discard): `DraftFrozen` -> `NotPermitted` -> row checks
//! - phase transitions: `InvalidTransition`

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type RowId = i64;
pub type Col = String;
pub type Value = i64;
/// One grid row: column -> cell value.
pub type Row = BTreeMap<Col, Value>;
/// Server-side table contents. The key set is exactly the set of rows that
/// exist on the server.
pub type Rows = BTreeMap<RowId, Row>;

/// Phase of the grid's edit draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GridEditState {
    Clean,
    Dirty,
    Reviewing,
    Committing,
    Failed,
}

impl GridEditState {
    /// Quint `isFrozen`: the draft is immutable while reviewing / committing.
    fn is_frozen(self) -> bool {
        matches!(self, Self::Reviewing | Self::Committing)
    }
}

/// One pending mutation per row (coalesced per row, ordered by `RowId`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowEdit {
    /// Only the changed cells; never a cell equal to the server value
    /// (normalised at stage time, so a no-op edit disappears).
    Update(Row),
    /// Full row values of a not-yet-persisted row.
    Insert(Row),
    /// Delete an existing server row.
    Delete,
}

pub type PendingEdits = BTreeMap<RowId, RowEdit>;

/// Deterministic representation of one SQL statement of the review batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlStmt {
    /// `UPDATE t SET <set> WHERE pk = row`
    Update { row: RowId, set: Row },
    /// `INSERT INTO t (<cols>) VALUES (<values>)`
    Insert { row: RowId, values: Row },
    /// `DELETE FROM t WHERE pk = row`
    Delete(RowId),
}

/// SQL shown in the review modal and executed in one transaction, ordered by
/// `RowId`, so map equality == textual SQL equality.
pub type SqlBatch = BTreeMap<RowId, SqlStmt>;

/// Grant flags (UI hint only; the server still decides).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TableGrants {
    pub can_insert: bool,
    pub can_update: bool,
    pub can_delete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommitFailure {
    PermissionDenied,
    OtherError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RejectReason {
    /// Draft mutation while Reviewing / Committing.
    DraftFrozen,
    /// Grant flag for this mutation kind is false.
    NotPermitted,
    /// Update/delete on a row absent from the grid view.
    RowNotFound,
    /// Insert with an id already used (server or draft).
    RowExists,
    /// Discard on a row without a pending edit.
    NoSuchEdit,
    /// Input not legal in the current phase.
    InvalidTransition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditQueueInput {
    StageUpdate {
        row: RowId,
        col: Col,
        value: Value,
    },
    StageInsert {
        row: RowId,
        values: Row,
    },
    StageDelete(RowId),
    DiscardSingleEdit(RowId),
    OpenReview,
    CloseReview,
    ConfirmCommit,
    /// Driver: COMMIT ok.
    CommitSucceeded,
    /// Driver: SQLSTATE 42501 / RLS / trigger raise.
    CommitPermissionDenied,
    /// Driver: any other error (tx rolled back).
    CommitOtherError,
    RollbackLocal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditQueueEffect {
    Rejected(RejectReason),
    /// Re-render the grid view from (`server_rows`, `pending_edits`).
    RefreshGrid,
    /// Show exactly this SQL to the user.
    OpenReviewModal(SqlBatch),
    CloseReviewModal,
    /// Driver: BEGIN; statements ordered by `RowId`; COMMIT (ROLLBACK on error).
    ExecuteBatch(SqlBatch),
    ShowCommitError(CommitFailure),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditQueueState {
    pub edit_state: GridEditState,
    pub server_rows: Rows,
    pub pending_edits: PendingEdits,
    pub reviewed_sql_snapshot: Option<SqlBatch>,
    pub executed_sql: Option<SqlBatch>,
    pub grants: TableGrants,
    pub last_failure: Option<CommitFailure>,
}

impl EditQueueState {
    /// A clean queue over the given server rows (Quint `initWith`).
    #[must_use]
    pub fn new(server_rows: Rows, grants: TableGrants) -> Self {
        Self {
            edit_state: GridEditState::Clean,
            server_rows,
            pending_edits: PendingEdits::new(),
            reviewed_sql_snapshot: None,
            executed_sql: None,
            grants,
            last_failure: None,
        }
    }
}

type StepResult = (EditQueueState, Vec<EditQueueEffect>);

// =============================================================================
// Pure helpers
// =============================================================================

/// Overlay changed cells on top of a base row. Only the base row's columns
/// are kept (Quint `overlay`).
fn overlay(base: &Row, changes: &Row) -> Row {
    base.iter()
        .map(|(c, v)| (c.clone(), *changes.get(c).unwrap_or(v)))
        .collect()
}

/// Effective grid view = server rows with the pending draft applied.
#[must_use]
pub fn view_of(server: &Rows, pending: &PendingEdits) -> Rows {
    let mut out = Rows::new();
    for (r, row) in server {
        match pending.get(r) {
            Some(RowEdit::Delete) => {}
            Some(RowEdit::Update(m)) => {
                out.insert(*r, overlay(row, m));
            }
            Some(RowEdit::Insert(m)) => {
                out.insert(*r, m.clone());
            }
            None => {
                out.insert(*r, row.clone());
            }
        }
    }
    for (r, e) in pending {
        if let RowEdit::Insert(m) = e {
            out.insert(*r, m.clone());
        }
    }
    out
}

/// Deterministic SQL rendering of the draft (one statement per row).
#[must_use]
pub fn render_sql(pending: &PendingEdits) -> SqlBatch {
    pending
        .iter()
        .map(|(r, e)| {
            let stmt = match e {
                RowEdit::Update(m) => SqlStmt::Update {
                    row: *r,
                    set: m.clone(),
                },
                RowEdit::Insert(m) => SqlStmt::Insert {
                    row: *r,
                    values: m.clone(),
                },
                RowEdit::Delete => SqlStmt::Delete(*r),
            };
            (*r, stmt)
        })
        .collect()
}

/// Effect of a successfully committed batch on the server (Quint `applyBatch`).
fn apply_batch(server: &Rows, batch: &SqlBatch) -> Rows {
    let mut out = Rows::new();
    for (r, row) in server {
        match batch.get(r) {
            Some(SqlStmt::Delete(_)) => {}
            Some(SqlStmt::Update { set, .. }) => {
                out.insert(*r, overlay(row, set));
            }
            Some(SqlStmt::Insert { values, .. }) => {
                out.insert(*r, values.clone());
            }
            None => {
                out.insert(*r, row.clone());
            }
        }
    }
    for (r, stmt) in batch {
        if let SqlStmt::Insert { values, .. } = stmt {
            out.insert(*r, values.clone());
        }
    }
    out
}

/// Is `row` visible in the grid view (server row not deleted, or a draft insert)?
fn row_visible(s: &EditQueueState, row: RowId) -> bool {
    match s.pending_edits.get(&row) {
        Some(e) => !matches!(e, RowEdit::Delete),
        None => s.server_rows.contains_key(&row),
    }
}

fn reject(s: &EditQueueState, why: RejectReason) -> StepResult {
    (s.clone(), vec![EditQueueEffect::Rejected(why)])
}

/// Commit an accepted draft mutation: phase follows emptiness of the draft,
/// any stale review snapshot / receipt / failure is discarded.
fn with_draft(s: &EditQueueState, pending: PendingEdits) -> StepResult {
    let edit_state = if pending.is_empty() {
        GridEditState::Clean
    } else {
        GridEditState::Dirty
    };
    (
        EditQueueState {
            edit_state,
            pending_edits: pending,
            reviewed_sql_snapshot: None,
            executed_sql: None,
            last_failure: None,
            ..s.clone()
        },
        vec![EditQueueEffect::RefreshGrid],
    )
}

// =============================================================================
// Per-input handlers
// =============================================================================

fn step_stage_update(s: &EditQueueState, row: RowId, col: Col, value: Value) -> StepResult {
    if s.edit_state.is_frozen() {
        return reject(s, RejectReason::DraftFrozen);
    }
    if !s.grants.can_update {
        return reject(s, RejectReason::NotPermitted);
    }
    if !row_visible(s, row) {
        return reject(s, RejectReason::RowNotFound);
    }
    let mut pending = s.pending_edits.clone();
    match s.pending_edits.get(&row) {
        // Editing a cell of a not-yet-persisted row folds into its INSERT.
        Some(RowEdit::Insert(m)) => {
            let mut m = m.clone();
            m.insert(col, value);
            pending.insert(row, RowEdit::Insert(m));
            with_draft(s, pending)
        }
        // Unreachable: `row_visible` excludes deleted rows.
        Some(RowEdit::Delete) => reject(s, RejectReason::RowNotFound),
        // Existing server row, possibly with a previous Update.
        prev_edit => {
            let mut changes = match prev_edit {
                Some(RowEdit::Update(m)) => m.clone(),
                _ => Row::new(),
            };
            let server_value = s.server_rows.get(&row).and_then(|r| r.get(&col));
            if server_value == Some(&value) {
                // Back to the server value: the cell edit disappears.
                changes.remove(&col);
            } else {
                changes.insert(col, value);
            }
            if changes.is_empty() {
                pending.remove(&row);
            } else {
                pending.insert(row, RowEdit::Update(changes));
            }
            with_draft(s, pending)
        }
    }
}

fn step_stage_insert(s: &EditQueueState, row: RowId, values: Row) -> StepResult {
    if s.edit_state.is_frozen() {
        reject(s, RejectReason::DraftFrozen)
    } else if !s.grants.can_insert {
        reject(s, RejectReason::NotPermitted)
    } else if s.server_rows.contains_key(&row) || s.pending_edits.contains_key(&row) {
        reject(s, RejectReason::RowExists)
    } else {
        let mut pending = s.pending_edits.clone();
        pending.insert(row, RowEdit::Insert(values));
        with_draft(s, pending)
    }
}

fn step_stage_delete(s: &EditQueueState, row: RowId) -> StepResult {
    if s.edit_state.is_frozen() {
        reject(s, RejectReason::DraftFrozen)
    } else if !s.grants.can_delete {
        reject(s, RejectReason::NotPermitted)
    } else if !s.server_rows.contains_key(&row)
        // Only persisted, not-yet-deleted rows; a draft insert is removed with DiscardSingleEdit.
        || matches!(s.pending_edits.get(&row), Some(RowEdit::Delete))
    {
        reject(s, RejectReason::RowNotFound)
    } else {
        let mut pending = s.pending_edits.clone();
        pending.insert(row, RowEdit::Delete);
        with_draft(s, pending)
    }
}

fn step_discard(s: &EditQueueState, row: RowId) -> StepResult {
    if s.edit_state.is_frozen() {
        reject(s, RejectReason::DraftFrozen)
    } else if !s.pending_edits.contains_key(&row) {
        reject(s, RejectReason::NoSuchEdit)
    } else {
        let mut pending = s.pending_edits.clone();
        pending.remove(&row);
        with_draft(s, pending)
    }
}

fn step_open_review(s: &EditQueueState) -> StepResult {
    if matches!(s.edit_state, GridEditState::Dirty | GridEditState::Failed) {
        let batch = render_sql(&s.pending_edits);
        (
            EditQueueState {
                edit_state: GridEditState::Reviewing,
                reviewed_sql_snapshot: Some(batch.clone()),
                executed_sql: None,
                last_failure: None,
                ..s.clone()
            },
            vec![EditQueueEffect::OpenReviewModal(batch)],
        )
    } else {
        reject(s, RejectReason::InvalidTransition)
    }
}

fn step_close_review(s: &EditQueueState) -> StepResult {
    if s.edit_state == GridEditState::Reviewing {
        (
            EditQueueState {
                edit_state: GridEditState::Dirty,
                reviewed_sql_snapshot: None,
                ..s.clone()
            },
            vec![EditQueueEffect::CloseReviewModal],
        )
    } else {
        reject(s, RejectReason::InvalidTransition)
    }
}

/// Executes exactly the reviewed snapshot (never re-renders the draft).
fn step_confirm_commit(s: &EditQueueState) -> StepResult {
    match (&s.edit_state, &s.reviewed_sql_snapshot) {
        (GridEditState::Reviewing, Some(batch)) => (
            EditQueueState {
                edit_state: GridEditState::Committing,
                executed_sql: Some(batch.clone()),
                ..s.clone()
            },
            vec![EditQueueEffect::ExecuteBatch(batch.clone())],
        ),
        _ => reject(s, RejectReason::InvalidTransition),
    }
}

/// Server applied the batch. `reviewed_sql_snapshot` / `executed_sql` are kept
/// as the commit receipt until the next draft mutation or `RollbackLocal`.
fn step_commit_succeeded(s: &EditQueueState) -> StepResult {
    match (&s.edit_state, &s.executed_sql) {
        (GridEditState::Committing, Some(batch)) => (
            EditQueueState {
                edit_state: GridEditState::Clean,
                server_rows: apply_batch(&s.server_rows, batch),
                pending_edits: PendingEdits::new(),
                ..s.clone()
            },
            vec![
                EditQueueEffect::CloseReviewModal,
                EditQueueEffect::RefreshGrid,
            ],
        ),
        _ => reject(s, RejectReason::InvalidTransition),
    }
}

/// Server rejected the transaction: nothing applied, draft kept for inspection.
fn step_commit_failed(s: &EditQueueState, why: CommitFailure) -> StepResult {
    if s.edit_state == GridEditState::Committing {
        (
            EditQueueState {
                edit_state: GridEditState::Failed,
                last_failure: Some(why),
                ..s.clone()
            },
            vec![
                EditQueueEffect::CloseReviewModal,
                EditQueueEffect::ShowCommitError(why),
            ],
        )
    } else {
        reject(s, RejectReason::InvalidTransition)
    }
}

fn step_rollback_local(s: &EditQueueState) -> StepResult {
    if matches!(
        s.edit_state,
        GridEditState::Clean | GridEditState::Dirty | GridEditState::Failed
    ) {
        (
            EditQueueState {
                edit_state: GridEditState::Clean,
                pending_edits: PendingEdits::new(),
                reviewed_sql_snapshot: None,
                executed_sql: None,
                last_failure: None,
                ..s.clone()
            },
            vec![EditQueueEffect::RefreshGrid],
        )
    } else {
        reject(s, RejectReason::InvalidTransition)
    }
}

/// Total, pure transition function of the edit queue (Quint `stepPure`).
#[must_use]
pub fn step(
    state: &EditQueueState,
    input: EditQueueInput,
) -> (EditQueueState, Vec<EditQueueEffect>) {
    match input {
        EditQueueInput::StageUpdate { row, col, value } => {
            step_stage_update(state, row, col, value)
        }
        EditQueueInput::StageInsert { row, values } => step_stage_insert(state, row, values),
        EditQueueInput::StageDelete(row) => step_stage_delete(state, row),
        EditQueueInput::DiscardSingleEdit(row) => step_discard(state, row),
        EditQueueInput::OpenReview => step_open_review(state),
        EditQueueInput::CloseReview => step_close_review(state),
        EditQueueInput::ConfirmCommit => step_confirm_commit(state),
        EditQueueInput::CommitSucceeded => step_commit_succeeded(state),
        EditQueueInput::CommitPermissionDenied => {
            step_commit_failed(state, CommitFailure::PermissionDenied)
        }
        EditQueueInput::CommitOtherError => step_commit_failed(state, CommitFailure::OtherError),
        EditQueueInput::RollbackLocal => step_rollback_local(state),
    }
}

#[cfg(test)]
mod tests {
    use super::EditQueueEffect as E;
    use super::EditQueueInput as I;
    use super::*;

    fn row(cells: &[(&str, Value)]) -> Row {
        cells.iter().map(|(c, v)| ((*c).to_owned(), *v)).collect()
    }

    fn initial_server_rows() -> Rows {
        Rows::from([
            (1, row(&[("a", 0), ("b", 0)])),
            (2, row(&[("a", 1), ("b", 1)])),
        ])
    }

    const ALL: TableGrants = TableGrants {
        can_insert: true,
        can_update: true,
        can_delete: true,
    };

    fn upd(r: RowId, c: &str, v: Value) -> EditQueueInput {
        I::StageUpdate {
            row: r,
            col: c.to_owned(),
            value: v,
        }
    }

    fn ins(r: RowId, cells: &[(&str, Value)]) -> EditQueueInput {
        I::StageInsert {
            row: r,
            values: row(cells),
        }
    }

    /// Applies inputs and checks every Q2 invariant after each step.
    struct Harness {
        s: EditQueueState,
    }

    impl Harness {
        fn new(grants: TableGrants) -> Self {
            Self {
                s: EditQueueState::new(initial_server_rows(), grants),
            }
        }

        fn apply(&mut self, input: EditQueueInput) -> Vec<EditQueueEffect> {
            let pre = self.s.clone();
            let (next, effs) = step(&pre, input.clone());
            check(&pre, &input, &next, &effs);
            self.s = next;
            effs
        }
    }

    fn check(pre: &EditQueueState, input: &EditQueueInput, s: &EditQueueState, effs: &[E]) {
        let rejected = effs.iter().any(|e| matches!(e, E::Rejected(_)));
        let accepted = !rejected;
        if rejected {
            assert_eq!(effs.len(), 1);
            assert_eq!(s, pre, "rejected input changed state");
        }
        // InvReviewedEqualsExecuted
        if s.executed_sql.is_some() {
            assert_eq!(s.executed_sql, s.reviewed_sql_snapshot);
        }
        if matches!(
            s.edit_state,
            GridEditState::Committing | GridEditState::Failed
        ) {
            assert!(s.executed_sql.is_some());
        }
        if matches!(
            s.edit_state,
            GridEditState::Reviewing | GridEditState::Committing | GridEditState::Failed
        ) {
            assert_eq!(s.reviewed_sql_snapshot, Some(render_sql(&s.pending_edits)));
        }
        if *input == I::OpenReview && accepted {
            assert_eq!(
                Some(effs),
                s.reviewed_sql_snapshot
                    .clone()
                    .map(|b| vec![E::OpenReviewModal(b)])
                    .as_deref()
            );
        }
        if *input == I::ConfirmCommit && accepted {
            let b = s.executed_sql.clone().expect("executed");
            assert_eq!(effs, [E::ExecuteBatch(b)]);
        }
        if *input == I::CommitSucceeded && accepted {
            let b = s.executed_sql.clone().expect("receipt");
            assert_eq!(s.reviewed_sql_snapshot.as_ref(), Some(&b));
            assert_eq!(s.server_rows, apply_batch(&pre.server_rows, &b));
        }
        // InvFrozenDuringReviewAndCommit
        if pre.edit_state.is_frozen() {
            if !(*input == I::CommitSucceeded && accepted) {
                assert_eq!(s.pending_edits, pre.pending_edits);
            }
            if matches!(
                input,
                I::StageUpdate { .. }
                    | I::StageInsert { .. }
                    | I::StageDelete(_)
                    | I::DiscardSingleEdit(_)
            ) {
                assert_eq!(effs, [E::Rejected(RejectReason::DraftFrozen)]);
            }
        }
        // InvRollbackRestoresServerState
        if *input == I::RollbackLocal && accepted {
            assert_eq!(s.edit_state, GridEditState::Clean);
            assert!(s.pending_edits.is_empty());
            assert!(s.reviewed_sql_snapshot.is_none() && s.executed_sql.is_none());
            assert_eq!(s.server_rows, pre.server_rows);
        }
        if s.edit_state == GridEditState::Clean {
            assert_eq!(view_of(&s.server_rows, &s.pending_edits), s.server_rows);
        }
        // InvGrantEnforcement
        if accepted {
            match input {
                I::StageUpdate { .. } => assert!(s.grants.can_update),
                I::StageInsert { .. } => assert!(s.grants.can_insert),
                I::StageDelete(_) => assert!(s.grants.can_delete),
                _ => {}
            }
        }
        for e in s.pending_edits.values() {
            match e {
                RowEdit::Update(_) => assert!(s.grants.can_update),
                RowEdit::Insert(_) => assert!(s.grants.can_insert),
                RowEdit::Delete => assert!(s.grants.can_delete),
            }
        }
        // InvRlsFailurePreservesDraft
        if *input == I::CommitPermissionDenied && accepted {
            assert_eq!(s.edit_state, GridEditState::Failed);
            assert_eq!(s.last_failure, Some(CommitFailure::PermissionDenied));
            assert_eq!(s.server_rows, pre.server_rows);
            assert_eq!(s.pending_edits, pre.pending_edits);
            assert!(!s.pending_edits.is_empty());
            assert_eq!(
                effs,
                [
                    E::CloseReviewModal,
                    E::ShowCommitError(CommitFailure::PermissionDenied)
                ]
            );
        }
        if s.edit_state == GridEditState::Failed {
            assert!(!s.pending_edits.is_empty());
            assert!(s.last_failure.is_some());
        }
        // InvPhaseConsistent
        assert_eq!(
            s.edit_state == GridEditState::Clean,
            s.pending_edits.is_empty()
        );
        if s.edit_state == GridEditState::Dirty {
            assert!(s.reviewed_sql_snapshot.is_none() && s.executed_sql.is_none());
        }
        if s.edit_state == GridEditState::Reviewing {
            assert!(s.executed_sql.is_none());
        }
        assert_eq!(
            s.last_failure.is_some(),
            s.edit_state == GridEditState::Failed
        );
        for (r, e) in &s.pending_edits {
            match e {
                RowEdit::Update(m) => {
                    let server = s.server_rows.get(r).expect("update on server row");
                    assert!(!m.is_empty());
                    assert!(m.iter().all(|(c, v)| server.get(c) != Some(v)));
                }
                RowEdit::Insert(_) => assert!(!s.server_rows.contains_key(r)),
                RowEdit::Delete => assert!(s.server_rows.contains_key(r)),
            }
        }
        // InvServerOnlyChangesOnCommit
        if !(*input == I::CommitSucceeded && accepted) {
            assert_eq!(s.server_rows, pre.server_rows);
        }
        // InvBatchMatchesView
        if s.edit_state.is_frozen() {
            assert_eq!(
                apply_batch(&s.server_rows, &render_sql(&s.pending_edits)),
                view_of(&s.server_rows, &s.pending_edits)
            );
        }
    }

    #[test]
    fn new_is_clean() {
        let s = EditQueueState::new(initial_server_rows(), ALL);
        assert_eq!(s.edit_state, GridEditState::Clean);
        assert!(s.pending_edits.is_empty());
        assert!(s.reviewed_sql_snapshot.is_none());
        assert!(s.executed_sql.is_none());
        assert!(s.last_failure.is_none());
    }

    #[test]
    fn commit_happy() {
        let mut h = Harness::new(ALL);
        assert_eq!(h.apply(upd(1, "a", 2)), vec![E::RefreshGrid]);
        h.apply(ins(3, &[("a", 2), ("b", 2)]));
        assert_eq!(h.apply(I::StageDelete(2)), vec![E::RefreshGrid]);
        assert_eq!(h.s.edit_state, GridEditState::Dirty);
        assert_eq!(
            view_of(&h.s.server_rows, &h.s.pending_edits),
            Rows::from([
                (1, row(&[("a", 2), ("b", 0)])),
                (3, row(&[("a", 2), ("b", 2)]))
            ])
        );
        let expected = SqlBatch::from([
            (
                1,
                SqlStmt::Update {
                    row: 1,
                    set: row(&[("a", 2)]),
                },
            ),
            (2, SqlStmt::Delete(2)),
            (
                3,
                SqlStmt::Insert {
                    row: 3,
                    values: row(&[("a", 2), ("b", 2)]),
                },
            ),
        ]);
        assert_eq!(
            h.apply(I::OpenReview),
            vec![E::OpenReviewModal(expected.clone())]
        );
        assert_eq!(h.s.edit_state, GridEditState::Reviewing);
        assert_eq!(h.s.reviewed_sql_snapshot, Some(expected.clone()));
        assert_eq!(
            h.apply(I::ConfirmCommit),
            vec![E::ExecuteBatch(expected.clone())]
        );
        assert_eq!(h.s.edit_state, GridEditState::Committing);
        assert_eq!(
            h.apply(I::CommitSucceeded),
            vec![E::CloseReviewModal, E::RefreshGrid]
        );
        assert_eq!(h.s.edit_state, GridEditState::Clean);
        assert_eq!(
            h.s.server_rows,
            Rows::from([
                (1, row(&[("a", 2), ("b", 0)])),
                (3, row(&[("a", 2), ("b", 2)]))
            ])
        );
        // Commit receipt kept.
        assert_eq!(h.s.executed_sql, Some(expected.clone()));
        assert_eq!(h.s.reviewed_sql_snapshot, Some(expected));
        // A new draft clears the receipt.
        h.apply(upd(3, "b", 0));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(3, RowEdit::Update(row(&[("b", 0)])))])
        );
        assert!(h.s.reviewed_sql_snapshot.is_none() && h.s.executed_sql.is_none());
        // Back to the server value: normalised away.
        h.apply(upd(3, "b", 2));
        assert_eq!(h.s.edit_state, GridEditState::Clean);
        assert!(h.s.pending_edits.is_empty());
    }

    #[test]
    fn rollback_local() {
        let mut h = Harness::new(ALL);
        h.apply(upd(2, "b", 0));
        h.apply(I::StageDelete(1));
        h.apply(ins(3, &[("a", 1), ("b", 1)]));
        h.apply(I::OpenReview);
        assert_eq!(
            h.apply(upd(2, "a", 2)),
            vec![E::Rejected(RejectReason::DraftFrozen)]
        );
        assert_eq!(
            h.apply(I::RollbackLocal),
            vec![E::Rejected(RejectReason::InvalidTransition)]
        );
        assert_eq!(h.apply(I::CloseReview), vec![E::CloseReviewModal]);
        assert_eq!(h.s.edit_state, GridEditState::Dirty);
        assert!(h.s.reviewed_sql_snapshot.is_none());
        assert_eq!(h.apply(I::RollbackLocal), vec![E::RefreshGrid]);
        assert_eq!(h.s, EditQueueState::new(initial_server_rows(), ALL));
        // RollbackLocal from Clean is accepted too.
        assert_eq!(h.apply(I::RollbackLocal), vec![E::RefreshGrid]);
    }

    #[test]
    fn rls_permission_denied_then_retry_then_rollback() {
        let mut h = Harness::new(ALL);
        h.apply(upd(1, "b", 1));
        h.apply(I::StageDelete(2));
        h.apply(I::OpenReview);
        h.apply(I::ConfirmCommit);
        assert_eq!(
            h.apply(I::CommitPermissionDenied),
            vec![
                E::CloseReviewModal,
                E::ShowCommitError(CommitFailure::PermissionDenied)
            ]
        );
        assert_eq!(h.s.edit_state, GridEditState::Failed);
        assert_eq!(h.s.server_rows, initial_server_rows());
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(1, RowEdit::Update(row(&[("b", 1)]))), (2, RowEdit::Delete)])
        );
        assert_eq!(h.s.reviewed_sql_snapshot, h.s.executed_sql);
        // Retry: re-review the same draft.
        h.apply(I::OpenReview);
        assert_eq!(h.s.edit_state, GridEditState::Reviewing);
        assert!(h.s.executed_sql.is_none() && h.s.last_failure.is_none());
        h.apply(I::ConfirmCommit);
        h.apply(I::CommitPermissionDenied);
        assert_eq!(h.s.edit_state, GridEditState::Failed);
        h.apply(I::RollbackLocal);
        assert_eq!(h.s, EditQueueState::new(initial_server_rows(), ALL));
    }

    #[test]
    fn other_error_discard_retry() {
        let mut h = Harness::new(ALL);
        h.apply(upd(1, "a", 1));
        h.apply(upd(2, "a", 0));
        h.apply(I::OpenReview);
        h.apply(I::ConfirmCommit);
        assert_eq!(
            h.apply(I::CommitOtherError),
            vec![
                E::CloseReviewModal,
                E::ShowCommitError(CommitFailure::OtherError)
            ]
        );
        assert_eq!(h.s.last_failure, Some(CommitFailure::OtherError));
        // Draft mutations are allowed from Failed.
        assert_eq!(h.apply(I::DiscardSingleEdit(2)), vec![E::RefreshGrid]);
        assert_eq!(h.s.edit_state, GridEditState::Dirty);
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(1, RowEdit::Update(row(&[("a", 1)])))])
        );
        assert!(h.s.last_failure.is_none());
        h.apply(I::OpenReview);
        h.apply(I::ConfirmCommit);
        h.apply(I::CommitSucceeded);
        assert_eq!(
            h.s.server_rows,
            Rows::from([
                (1, row(&[("a", 1), ("b", 0)])),
                (2, row(&[("a", 1), ("b", 1)]))
            ])
        );
    }

    #[test]
    fn grant_denied() {
        let none = TableGrants {
            can_insert: false,
            can_update: false,
            can_delete: false,
        };
        let mut h = Harness::new(none);
        let np = vec![E::Rejected(RejectReason::NotPermitted)];
        assert_eq!(h.apply(upd(1, "a", 2)), np);
        // NotPermitted wins over the row checks.
        assert_eq!(h.apply(upd(99, "a", 2)), np);
        assert_eq!(h.apply(ins(3, &[("a", 0), ("b", 0)])), np);
        assert_eq!(h.apply(ins(1, &[("a", 0)])), np);
        assert_eq!(h.apply(I::StageDelete(1)), np);
        assert_eq!(h.apply(I::StageDelete(99)), np);
        assert_eq!(h.s.edit_state, GridEditState::Clean);
        assert_eq!(
            h.apply(I::OpenReview),
            vec![E::Rejected(RejectReason::InvalidTransition)]
        );
    }

    #[test]
    fn partial_grants_and_row_checks() {
        let mut h = Harness::new(TableGrants {
            can_insert: true,
            can_update: false,
            can_delete: true,
        });
        assert_eq!(
            h.apply(ins(1, &[("a", 0), ("b", 0)])),
            vec![E::Rejected(RejectReason::RowExists)]
        );
        h.apply(ins(3, &[("a", 0), ("b", 0)]));
        assert_eq!(h.s.edit_state, GridEditState::Dirty);
        // Duplicate draft insert.
        assert_eq!(
            h.apply(ins(3, &[("a", 9)])),
            vec![E::Rejected(RejectReason::RowExists)]
        );
        assert_eq!(
            h.apply(upd(3, "a", 1)),
            vec![E::Rejected(RejectReason::NotPermitted)]
        );
        assert_eq!(
            h.apply(I::StageDelete(3)),
            vec![E::Rejected(RejectReason::RowNotFound)]
        );
        h.apply(I::StageDelete(1));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([
                (1, RowEdit::Delete),
                (3, RowEdit::Insert(row(&[("a", 0), ("b", 0)])))
            ])
        );
        assert_eq!(
            h.apply(I::StageDelete(1)),
            vec![E::Rejected(RejectReason::RowNotFound)]
        );
        assert_eq!(
            h.apply(I::DiscardSingleEdit(2)),
            vec![E::Rejected(RejectReason::NoSuchEdit)]
        );
        h.apply(I::DiscardSingleEdit(3));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(1, RowEdit::Delete)])
        );
        h.apply(I::DiscardSingleEdit(1));
        assert_eq!(h.s.edit_state, GridEditState::Clean);
    }

    #[test]
    fn draft_frozen_precedes_everything() {
        let mut h = Harness::new(ALL);
        h.apply(upd(1, "a", 1));
        h.apply(I::OpenReview);
        let frozen = vec![E::Rejected(RejectReason::DraftFrozen)];
        // DraftFrozen wins over NotPermitted and the row checks (grants revoked
        // directly on a copy: not a reachable state, but precedence is total).
        let no_grants = EditQueueState {
            grants: TableGrants {
                can_insert: false,
                can_update: false,
                can_delete: false,
            },
            ..h.s.clone()
        };
        for input in [
            upd(99, "a", 1),
            ins(1, &[]),
            I::StageDelete(99),
            I::DiscardSingleEdit(99),
        ] {
            assert_eq!(step(&no_grants, input), (no_grants.clone(), frozen.clone()));
        }
        assert_eq!(h.apply(upd(99, "a", 1)), frozen);
        assert_eq!(h.apply(ins(1, &[])), frozen);
        h.apply(I::ConfirmCommit);
        assert_eq!(h.apply(upd(1, "a", 2)), frozen);
        assert_eq!(h.apply(I::DiscardSingleEdit(1)), frozen);
        // Phase transitions while committing.
        let inv = vec![E::Rejected(RejectReason::InvalidTransition)];
        assert_eq!(h.apply(I::OpenReview), inv);
        assert_eq!(h.apply(I::CloseReview), inv);
        assert_eq!(h.apply(I::ConfirmCommit), inv);
        assert_eq!(h.apply(I::RollbackLocal), inv);
    }

    #[test]
    fn update_on_deleted_or_missing_row_is_row_not_found() {
        let mut h = Harness::new(ALL);
        assert_eq!(
            h.apply(upd(9, "a", 1)),
            vec![E::Rejected(RejectReason::RowNotFound)]
        );
        h.apply(I::StageDelete(1));
        assert_eq!(
            h.apply(upd(1, "a", 1)),
            vec![E::Rejected(RejectReason::RowNotFound)]
        );
    }

    #[test]
    fn update_then_delete_then_discard_restores_server_row() {
        let mut h = Harness::new(ALL);
        h.apply(upd(1, "a", 2));
        h.apply(I::StageDelete(1));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(1, RowEdit::Delete)])
        );
        h.apply(I::DiscardSingleEdit(1));
        assert_eq!(h.s.edit_state, GridEditState::Clean);
    }

    #[test]
    fn edit_draft_insert_folds_into_insert() {
        let mut h = Harness::new(ALL);
        h.apply(ins(3, &[("a", 0), ("b", 0)]));
        h.apply(upd(3, "b", 2));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(3, RowEdit::Insert(row(&[("a", 0), ("b", 2)])))])
        );
        h.apply(I::OpenReview);
        assert_eq!(
            h.s.reviewed_sql_snapshot,
            Some(SqlBatch::from([(
                3,
                SqlStmt::Insert {
                    row: 3,
                    values: row(&[("a", 0), ("b", 2)])
                }
            )]))
        );
        h.apply(I::ConfirmCommit);
        h.apply(I::CommitSucceeded);
        let mut expected = initial_server_rows();
        expected.insert(3, row(&[("a", 0), ("b", 2)]));
        assert_eq!(h.s.server_rows, expected);
    }

    #[test]
    fn stale_server_responses_rejected() {
        let mut h = Harness::new(ALL);
        let inv = vec![E::Rejected(RejectReason::InvalidTransition)];
        assert_eq!(h.apply(I::CommitSucceeded), inv);
        assert_eq!(h.apply(I::CommitPermissionDenied), inv);
        assert_eq!(h.apply(I::CommitOtherError), inv);
        assert_eq!(h.apply(I::CloseReview), inv);
        assert_eq!(h.apply(I::ConfirmCommit), inv);
        h.apply(upd(1, "a", 1));
        h.apply(I::OpenReview);
        assert_eq!(h.apply(I::CommitPermissionDenied), inv);
        assert_eq!(h.s.edit_state, GridEditState::Reviewing);
        h.apply(I::ConfirmCommit);
        h.apply(I::CommitSucceeded);
        assert_eq!(h.apply(I::CommitSucceeded), inv);
        assert_eq!(
            h.s.server_rows,
            Rows::from([
                (1, row(&[("a", 1), ("b", 0)])),
                (2, row(&[("a", 1), ("b", 1)]))
            ])
        );
    }

    #[test]
    fn view_of_overlay_keeps_only_base_columns() {
        let server = Rows::from([(1, row(&[("a", 0)]))]);
        let pending = PendingEdits::from([(1, RowEdit::Update(row(&[("a", 5), ("zz", 7)])))]);
        assert_eq!(
            view_of(&server, &pending),
            Rows::from([(1, row(&[("a", 5)]))])
        );
        // Update on a cell absent from the server row is staged (never equal).
        let mut h = Harness {
            s: EditQueueState::new(server, ALL),
        };
        h.apply(upd(1, "zz", 1));
        assert_eq!(
            h.s.pending_edits,
            PendingEdits::from([(1, RowEdit::Update(row(&[("zz", 1)])))])
        );
    }

    #[test]
    fn render_sql_is_ordered_by_row_id() {
        let pending = PendingEdits::from([
            (5, RowEdit::Delete),
            (-1, RowEdit::Insert(row(&[("a", 1)]))),
            (2, RowEdit::Update(row(&[("b", 3)]))),
        ]);
        let keys: Vec<_> = render_sql(&pending).into_keys().collect();
        assert_eq!(keys, vec![-1, 2, 5]);
    }

    /// Deterministic pseudo-random exploration checking every invariant.
    #[test]
    fn random_walk_preserves_invariants() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let cols = ["a", "b"];
        for _ in 0..400 {
            let grants = TableGrants {
                can_insert: rand(4) != 0,
                can_update: rand(4) != 0,
                can_delete: rand(4) != 0,
            };
            let mut h = Harness::new(grants);
            for _ in 0..40 {
                let r = (rand(3) + 1) as RowId;
                let v = rand(3) as Value;
                let input = match rand(11) {
                    0 | 1 => upd(r, cols[rand(2) as usize], v),
                    2 => ins(r, &[("a", v), ("b", v)]),
                    3 => I::StageDelete(r),
                    4 => I::DiscardSingleEdit(r),
                    5 => I::OpenReview,
                    6 => I::CloseReview,
                    7 => I::ConfirmCommit,
                    8 => [
                        I::CommitSucceeded,
                        I::CommitPermissionDenied,
                        I::CommitOtherError,
                    ][rand(3) as usize]
                        .clone(),
                    _ => I::RollbackLocal,
                };
                h.apply(input);
            }
        }
    }
}
