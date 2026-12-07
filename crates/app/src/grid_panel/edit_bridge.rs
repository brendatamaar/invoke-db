//! `Q2` EditQueue bridge, deterministic SQL batch rendering, and grant/RLS enforcement.
//!
//! All draft mutations and phase transitions route strictly through
//! [`db_core::edit_queue::step`], preserving every formal `Q2` invariant:
//! - `InvReviewedEqualsExecuted`
//! - `InvFrozenDuringReviewAndCommit`
//! - `InvRollbackRestoresServerState`
//! - `InvGrantEnforcement`
//! - `InvRlsFailurePreservesDraft`

use std::collections::HashMap;

use db_core::driver::DbEngine;
use db_core::edit_queue::{
    EditQueueEffect, EditQueueInput, EditQueueState, GridEditState, RejectReason, Row, RowEdit,
    RowId, Rows, SqlBatch, SqlStmt, TableGrants, Value, step,
};
use db_core::import::{SqlValue, push_literal, qualified_table};
use db_core::schema::{ColumnPrivileges, SchemaCache};
use db_core::storage::ResultTable;
use db_sql::dialect::quote_ident;
use ui_kit::{CellOverride, RowVisualState, VirtualGridState};

use crate::param_ui::dialect_for_engine;

/// Tuple overlay returned by [`GridEditController::build_grid_overlay`] for
/// [`VirtualGridState::set_edit_overlay`].
pub type GridEditOverlay = (
    HashMap<usize, RowVisualState>,
    HashMap<(usize, usize), CellOverride>,
    Vec<Vec<Option<String>>>,
);

/// Target table metadata required to generate deterministic SQL DML statements
/// from inline grid edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableTableTarget {
    /// Decides how identifiers and literals are quoted.
    pub engine: DbEngine,
    pub schema: String,
    pub table: String,
    pub pk_column: String,
    pub pk_col_index: usize,
    pub column_names: Vec<String>,
    pub column_types: Vec<String>,
}

impl EditableTableTarget {
    /// Discover an editable target by matching a table's primary key column in
    /// `schema_cache` against the columns present in `result_table`.
    ///
    /// Returns `None` if the table is not in `schema_cache`, has no primary key,
    /// or the primary key column is not present in `result_table`.
    pub fn discover(
        engine: DbEngine,
        schema: &str,
        table: &str,
        result_table: &ResultTable,
        schema_cache: &SchemaCache,
    ) -> Option<Self> {
        let info = schema_cache.get_table(schema, table)?;
        let pk_col = info.columns.iter().find(|c| c.is_primary_key)?;
        let pk_col_index = result_table
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&pk_col.name))?;

        let column_names = result_table
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let column_types = result_table
            .columns
            .iter()
            .map(|c| c.type_name.clone())
            .collect();

        Some(Self {
            engine,
            schema: info.schema.clone(),
            table: info.name.clone(),
            pk_column: result_table.columns[pk_col_index].name.clone(),
            pk_col_index,
            column_names,
            column_types,
        })
    }
}

/// Deterministic, append-only bijective mapping between real SQL cell values
/// (`Option<String>`, where `None` is SQL `NULL`) and `Q2`'s [`Value`] (`i64`).
///
/// Because IDs are never reused or mutated, any `Q2` [`SqlBatch`] snapshot
/// always renders back to the exact same SQL literals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueInterner {
    to_id: HashMap<Option<String>, Value>,
    by_id: Vec<Option<String>>,
}

impl ValueInterner {
    /// Reserved canonical [`Value`] ID representing SQL `NULL`.
    pub const NULL_VALUE: Value = 0;

    pub fn new() -> Self {
        let mut to_id = HashMap::new();
        to_id.insert(None, Self::NULL_VALUE);
        Self {
            to_id,
            by_id: vec![None],
        }
    }

    /// Intern `value`, returning its deterministic [`Value`] ID.
    ///
    /// Equal values (including `None` for `NULL`) always receive the same ID so
    /// `Q2`'s no-op normalization detects reverting a cell back to its server value.
    pub fn intern(&mut self, value: Option<String>) -> Value {
        if let Some(&id) = self.to_id.get(&value) {
            return id;
        }
        let id = i64::try_from(self.by_id.len()).expect("ValueInterner capacity exceeded i64::MAX");
        self.by_id.push(value.clone());
        self.to_id.insert(value, id);
        id
    }

    /// Look up the [`Value`] ID for `value` without mutating the interner.
    pub fn lookup(&self, value: &Option<String>) -> Option<Value> {
        self.to_id.get(value).copied()
    }

    /// Resolve a [`Value`] ID back to its interned `Option<String>` slot.
    ///
    /// Returns `None` only if `id` was never interned.
    pub fn try_resolve(&self, id: Value) -> Option<&Option<String>> {
        let idx = usize::try_from(id).ok()?;
        self.by_id.get(idx)
    }

    /// Resolve a [`Value`] ID into its SQL text (`None` for SQL `NULL`).
    pub fn resolve(&self, id: Value) -> Option<String> {
        self.try_resolve(id).and_then(Clone::clone)
    }

    /// Resolve a [`Value`] ID into a borrowed string slice (`None` for SQL `NULL`).
    pub fn resolve_str(&self, id: Value) -> Option<&str> {
        self.try_resolve(id).and_then(|opt| opt.as_deref())
    }

    /// Total number of distinct interned values (including `NULL` at index 0).
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Whether no non-NULL values have been interned yet.
    pub fn is_empty(&self) -> bool {
        self.by_id.len() <= 1
    }
}

impl Default for ValueInterner {
    fn default() -> Self {
        Self::new()
    }
}

/// Controller bridging a grid result table and `SchemaCache` privileges onto the
/// formal `Q2` Sans-I/O [`EditQueueState`] machine.
#[derive(Debug, Clone)]
pub struct GridEditController {
    queue: EditQueueState,
    target: EditableTableTarget,
    interner: ValueInterner,
    column_privileges: HashMap<String, ColumnPrivileges>,
    server_row_ids: Vec<RowId>,
    draft_insert_order: Vec<RowId>,
    next_draft_row_id: RowId,
    pub last_reviewed_sql_text: Option<String>,
    pub last_executed_sql_text: Option<String>,
    pub rls_error_detail: Option<String>,
    pub last_error_detail: Option<String>,
}

impl GridEditController {
    /// Initialize a clean `Q2` [`EditQueueState`] from a loaded [`ResultTable`]
    /// and table/column privileges stored in [`SchemaCache`].
    ///
    /// If the target table is absent from `schema_cache`, defaults safely to
    /// read-only (`can_insert = false, can_update = false, can_delete = false`).
    pub fn from_table_and_schema(
        target: EditableTableTarget,
        table: &ResultTable,
        schema_cache: &SchemaCache,
    ) -> Self {
        let mut column_privileges = HashMap::new();
        let grants = if let Some(info) = schema_cache.get_table(&target.schema, &target.table) {
            for col in &info.columns {
                if let Some(cp) = col.privileges {
                    column_privileges.insert(col.name.to_ascii_lowercase(), cp);
                }
            }
            TableGrants {
                can_insert: info.privileges.can_insert,
                can_update: info.privileges.can_update,
                can_delete: info.privileges.can_delete,
            }
        } else {
            TableGrants {
                can_insert: false,
                can_update: false,
                can_delete: false,
            }
        };

        let mut interner = ValueInterner::new();
        let mut server_rows = Rows::new();
        let mut server_row_ids = Vec::with_capacity(table.row_count());

        for row_idx in 0..table.row_count() {
            let row_id = (row_idx as RowId) + 1;
            let mut row_map = Row::new();
            for (col_idx, col_name) in target.column_names.iter().enumerate() {
                let raw = table.full_value_text(row_idx, col_idx);
                let val_id = interner.intern(raw);
                row_map.insert(col_name.clone(), val_id);
            }
            server_rows.insert(row_id, row_map);
            server_row_ids.push(row_id);
        }

        Self {
            queue: EditQueueState::new(server_rows, grants),
            target,
            interner,
            column_privileges,
            server_row_ids,
            draft_insert_order: Vec::new(),
            next_draft_row_id: -1,
            last_reviewed_sql_text: None,
            last_executed_sql_text: None,
            rls_error_detail: None,
            last_error_detail: None,
        }
    }

    pub fn state(&self) -> &EditQueueState {
        &self.queue
    }

    pub fn target(&self) -> &EditableTableTarget {
        &self.target
    }

    pub fn interner(&self) -> &ValueInterner {
        &self.interner
    }

    pub fn edit_state(&self) -> GridEditState {
        self.queue.edit_state
    }

    pub fn grants(&self) -> TableGrants {
        self.queue.grants
    }

    pub fn can_insert(&self) -> bool {
        self.queue.grants.can_insert
    }

    pub fn can_update(&self) -> bool {
        self.queue.grants.can_update
    }

    pub fn can_delete(&self) -> bool {
        self.queue.grants.can_delete
    }

    /// Enforce BOTH table-level `can_update` AND column-level `ColumnPrivileges::can_update`.
    pub fn can_edit_column(&self, col_name: &str) -> bool {
        if !self.queue.grants.can_update {
            return false;
        }
        match self.column_privileges.get(&col_name.to_ascii_lowercase()) {
            Some(cp) => cp.can_update,
            None => true,
        }
    }

    /// Convenience privilege check by grid column index.
    pub fn can_edit_column_index(&self, col_idx: usize) -> bool {
        self.target
            .column_names
            .get(col_idx)
            .is_some_and(|name| self.can_edit_column(name))
    }

    pub fn pending_count(&self) -> usize {
        self.queue.pending_edits.len()
    }

    pub fn is_dirty(&self) -> bool {
        !self.queue.pending_edits.is_empty()
    }

    pub fn is_frozen(&self) -> bool {
        matches!(
            self.queue.edit_state,
            GridEditState::Reviewing | GridEditState::Committing
        )
    }

    pub fn last_reviewed_sql(&self) -> Option<&str> {
        self.last_reviewed_sql_text.as_deref()
    }

    pub fn last_executed_sql(&self) -> Option<&str> {
        self.last_executed_sql_text.as_deref()
    }

    pub fn rls_error_detail(&self) -> Option<&str> {
        self.rls_error_detail.as_deref()
    }

    pub fn last_error_detail(&self) -> Option<&str> {
        self.last_error_detail.as_deref()
    }

    /// Map a 0-based grid row index (server row or appended draft insert row) to its `Q2` [`RowId`].
    pub fn row_id_for_grid_row(&self, row_idx: usize) -> Option<RowId> {
        if row_idx < self.server_row_ids.len() {
            return Some(self.server_row_ids[row_idx]);
        }
        let draft_idx = row_idx - self.server_row_ids.len();
        self.active_draft_insert_ids().get(draft_idx).copied()
    }

    fn active_draft_insert_ids(&self) -> Vec<RowId> {
        self.draft_insert_order
            .iter()
            .copied()
            .filter(|id| matches!(self.queue.pending_edits.get(id), Some(RowEdit::Insert(_))))
            .collect()
    }

    fn clear_stale_review_and_errors(&mut self) {
        self.last_reviewed_sql_text = None;
        self.last_executed_sql_text = None;
        self.rls_error_detail = None;
        self.last_error_detail = None;
    }

    /// Stage an inline cell update through `db_core::edit_queue::step`.
    ///
    /// Preserves `Q2` rejection precedence: `DraftFrozen` -> `NotPermitted`
    /// (table or column grant) -> `RowNotFound`.
    pub fn stage_update(
        &mut self,
        row_idx: usize,
        col_idx: usize,
        new_value: Option<String>,
    ) -> Result<Vec<EditQueueEffect>, String> {
        let col_name = self
            .target
            .column_names
            .get(col_idx)
            .ok_or_else(|| format!("Column index {col_idx} is out of range"))?
            .clone();

        // Check DraftFrozen & table-level NotPermitted via Q2 first so precedence matches spec.
        if self.is_frozen() || !self.queue.grants.can_update {
            let (_, effects) = step(
                &self.queue,
                EditQueueInput::StageUpdate {
                    row: 0,
                    col: col_name,
                    value: ValueInterner::NULL_VALUE,
                },
            );
            return Err(format_rejected_effects(&effects));
        }

        // Enforce column-level UPDATE privilege from SchemaCache.
        if !self.can_edit_column(&col_name) {
            return Err(format!(
                "Not permitted: column '{col_name}' does not grant UPDATE privilege"
            ));
        }

        let row_id = self
            .row_id_for_grid_row(row_idx)
            .ok_or_else(|| format!("Row index {row_idx} not found"))?;
        let val_id = self.interner.intern(new_value);

        let (next, effects) = step(
            &self.queue,
            EditQueueInput::StageUpdate {
                row: row_id,
                col: col_name,
                value: val_id,
            },
        );
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.clear_stale_review_and_errors();
        Ok(effects)
    }

    /// Stage a new draft inserted row with a unique negative [`RowId`],
    /// routed strictly through `db_core::edit_queue::step`.
    pub fn stage_insert(
        &mut self,
        values: Vec<Option<String>>,
    ) -> Result<Vec<EditQueueEffect>, String> {
        if self.is_frozen() || !self.queue.grants.can_insert {
            let (_, effects) = step(
                &self.queue,
                EditQueueInput::StageInsert {
                    row: self.next_draft_row_id,
                    values: Row::new(),
                },
            );
            return Err(format_rejected_effects(&effects));
        }

        if values.len() != self.target.column_names.len() {
            return Err(format!(
                "Inserted row has {} value(s), expected {} column(s)",
                values.len(),
                self.target.column_names.len()
            ));
        }

        let row_id = self.next_draft_row_id;
        let mut row_map = Row::new();
        for (col_name, val) in self.target.column_names.iter().zip(values) {
            let val_id = self.interner.intern(val);
            row_map.insert(col_name.clone(), val_id);
        }

        let (next, effects) = step(
            &self.queue,
            EditQueueInput::StageInsert {
                row: row_id,
                values: row_map,
            },
        );
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.draft_insert_order.push(row_id);
        self.next_draft_row_id -= 1;
        self.clear_stale_review_and_errors();
        Ok(effects)
    }

    /// Convenience helper for toolbar `+ Insert Row`: stages a blank all-NULL draft row.
    pub fn stage_blank_insert(&mut self) -> Result<Vec<EditQueueEffect>, String> {
        let blanks = vec![None; self.target.column_names.len()];
        self.stage_insert(blanks)
    }

    /// Stage a row deletion routed strictly through `db_core::edit_queue::step`.
    pub fn stage_delete(&mut self, row_idx: usize) -> Result<Vec<EditQueueEffect>, String> {
        if self.is_frozen() || !self.queue.grants.can_delete {
            let (_, effects) = step(&self.queue, EditQueueInput::StageDelete(0));
            return Err(format_rejected_effects(&effects));
        }

        let row_id = self
            .row_id_for_grid_row(row_idx)
            .ok_or_else(|| format!("Row index {row_idx} not found"))?;

        let (next, effects) = step(&self.queue, EditQueueInput::StageDelete(row_id));
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.clear_stale_review_and_errors();
        Ok(effects)
    }

    /// Discard pending edits for a single grid row (server row edit or draft insert).
    pub fn discard_row_edit(&mut self, row_idx: usize) -> Result<Vec<EditQueueEffect>, String> {
        if self.is_frozen() {
            let (_, effects) = step(&self.queue, EditQueueInput::DiscardSingleEdit(0));
            return Err(format_rejected_effects(&effects));
        }

        let row_id = self
            .row_id_for_grid_row(row_idx)
            .ok_or_else(|| format!("Row index {row_idx} not found"))?;

        let (next, effects) = step(&self.queue, EditQueueInput::DiscardSingleEdit(row_id));
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.draft_insert_order
            .retain(|id| self.queue.pending_edits.contains_key(id));
        self.clear_stale_review_and_errors();
        Ok(effects)
    }

    /// Transition to `Reviewing` (`OpenReview`), freeze the draft, render deterministic
    /// transactional SQL (`BEGIN; ... COMMIT;`), and record `last_reviewed_sql_text`.
    pub fn open_review(&mut self) -> Result<String, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::OpenReview);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        let batch = effects
            .iter()
            .find_map(|eff| match eff {
                EditQueueEffect::OpenReviewModal(batch) => Some(batch),
                _ => None,
            })
            .ok_or_else(|| "Q2 OpenReview did not emit OpenReviewModal".to_string())?;

        let rendered = self.render_batch_sql(batch)?;
        self.queue = next;
        self.last_reviewed_sql_text = Some(rendered.clone());
        self.last_executed_sql_text = None;
        self.rls_error_detail = None;
        self.last_error_detail = None;
        Ok(rendered)
    }

    /// Exit `Reviewing` back to `Dirty` (`CloseReview`) without committing.
    pub fn close_review(&mut self) -> Result<Vec<EditQueueEffect>, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::CloseReview);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.last_reviewed_sql_text = None;
        Ok(effects)
    }

    /// Confirm committing the reviewed snapshot (`ConfirmCommit`), render SQL from
    /// `ExecuteBatch(batch)`, and assert `InvReviewedEqualsExecuted`
    /// (`reviewed_sql == executed_sql`) before returning the exact SQL batch to execute.
    pub fn confirm_commit(&mut self) -> Result<String, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::ConfirmCommit);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        let batch = effects
            .iter()
            .find_map(|eff| match eff {
                EditQueueEffect::ExecuteBatch(batch) => Some(batch),
                _ => None,
            })
            .ok_or_else(|| "Q2 ConfirmCommit did not emit ExecuteBatch".to_string())?;

        let executed_sql = self.render_batch_sql(batch)?;

        // Formal Q2 invariant: InvReviewedEqualsExecuted.
        assert_eq!(
            self.last_reviewed_sql_text.as_deref(),
            Some(executed_sql.as_str()),
            "Q2 invariant InvReviewedEqualsExecuted violated: reviewed SQL differs from executed SQL"
        );

        self.queue = next;
        self.last_executed_sql_text = Some(executed_sql.clone());
        Ok(executed_sql)
    }

    /// Driver callback when `COMMIT` succeeds (`CommitSucceeded`).
    pub fn on_commit_succeeded(&mut self) -> Result<Vec<EditQueueEffect>, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::CommitSucceeded);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.draft_insert_order.clear();
        self.rls_error_detail = None;
        self.last_error_detail = None;
        Ok(effects)
    }

    /// Driver callback when the server rejects the transaction with `permission denied`
    /// (`SQLSTATE 42501` / Postgres RLS policy / trigger raise).
    ///
    /// Transitions to `GridEditState::Failed`, preserves all `pending_edits`
    /// (`InvRlsFailurePreservesDraft`), and records a clear user-facing explanation.
    pub fn on_commit_permission_denied(
        &mut self,
        server_message: String,
    ) -> Result<Vec<EditQueueEffect>, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::CommitPermissionDenied);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        let trimmed = server_message.trim();
        let detail = if trimmed.is_empty() {
            "Commit rejected by database server (SQLSTATE 42501: permission denied). \
             A Row-Level Security (RLS) policy or trigger blocked this transaction. \
             All pending draft edits were preserved so you can inspect, discard rows, or rollback locally."
                .to_string()
        } else {
            format!(
                "Commit rejected by database server (RLS / trigger permission denied): {trimmed}. \
                 All pending draft edits were preserved so you can inspect, discard rows, or rollback locally."
            )
        };

        self.queue = next;
        self.rls_error_detail = Some(detail);
        self.last_error_detail = Some(server_message);
        Ok(effects)
    }

    /// Driver callback for any non-permission commit failure (`CommitOtherError`).
    ///
    /// Transitions to `GridEditState::Failed` while preserving `pending_edits`.
    pub fn on_commit_other_error(
        &mut self,
        server_message: String,
    ) -> Result<Vec<EditQueueEffect>, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::CommitOtherError);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.rls_error_detail = None;
        self.last_error_detail = Some(server_message);
        Ok(effects)
    }

    /// Discard all pending local edits and restore the exact server state (`RollbackLocal`).
    pub fn rollback_local(&mut self) -> Result<Vec<EditQueueEffect>, String> {
        let (next, effects) = step(&self.queue, EditQueueInput::RollbackLocal);
        if let Some(reason) = rejected_reason(&effects) {
            return Err(format_reject_reason(reason));
        }

        self.queue = next;
        self.draft_insert_order.clear();
        self.clear_stale_review_and_errors();
        Ok(effects)
    }

    /// Convert the current `Q2` [`EditQueueState`] into the exact overlay arguments
    /// expected by [`VirtualGridState::set_edit_overlay`].
    pub fn build_grid_overlay(&self) -> GridEditOverlay {
        let mut row_states = HashMap::new();
        let mut cell_overrides = HashMap::new();
        let mut inserted_rows = Vec::new();

        for (grid_row_idx, &row_id) in self.server_row_ids.iter().enumerate() {
            match self.queue.pending_edits.get(&row_id) {
                None => {}
                Some(RowEdit::Delete) => {
                    row_states.insert(grid_row_idx, RowVisualState::Deleted);
                }
                Some(RowEdit::Update(changes)) => {
                    row_states.insert(grid_row_idx, RowVisualState::Updated);
                    for (col_name, &val_id) in changes {
                        if let Some(col_idx) = self
                            .target
                            .column_names
                            .iter()
                            .position(|c| c == col_name)
                        {
                            let resolved = self.interner.resolve(val_id);
                            cell_overrides.insert(
                                (grid_row_idx, col_idx),
                                CellOverride {
                                    display_text: resolved
                                        .clone()
                                        .unwrap_or_else(|| "NULL".to_string()),
                                    is_null: resolved.is_none(),
                                    is_dirty: true,
                                },
                            );
                        }
                    }
                }
                Some(RowEdit::Insert(_)) => {
                    row_states.insert(grid_row_idx, RowVisualState::Inserted);
                }
            }
        }

        let base_count = self.server_row_ids.len();
        for (draft_offset, &row_id) in self.active_draft_insert_ids().iter().enumerate() {
            if let Some(RowEdit::Insert(row_map)) = self.queue.pending_edits.get(&row_id) {
                let grid_row_idx = base_count + draft_offset;
                row_states.insert(grid_row_idx, RowVisualState::Inserted);
                let mut cells = Vec::with_capacity(self.target.column_names.len());
                for col_name in &self.target.column_names {
                    let resolved = row_map
                        .get(col_name)
                        .and_then(|&id| self.interner.resolve(id));
                    cells.push(resolved);
                }
                inserted_rows.push(cells);
            }
        }

        (row_states, cell_overrides, inserted_rows)
    }

    /// Push this controller's edit overlay and inline-edit capability into `grid`.
    pub fn sync_to_grid(&self, grid: &mut VirtualGridState) {
        let (row_states, cell_overrides, inserted_rows) = self.build_grid_overlay();
        grid.set_edit_overlay(row_states, cell_overrides, inserted_rows);
        grid.set_can_inline_edit(self.can_update() && !self.is_frozen());
    }

    /// Render a deterministic transaction script (`BEGIN;\n...\nCOMMIT;`), quoted
    /// for the target's engine,
    /// from a `Q2` [`SqlBatch`] ordered by [`RowId`].
    pub fn render_batch_sql(&self, batch: &SqlBatch) -> Result<String, String> {
        let engine = self.target.engine;
        let dialect = dialect_for_engine(engine);
        let table_ident =
            format_qualified_table(engine, &self.target.schema, &self.target.table)?;
        let pk_ident = quote_ident(dialect, &self.target.pk_column)
            .map_err(|e| format!("Invalid primary key column '{}': {e}", self.target.pk_column))?;
        let pk_type = self.column_type_for(&self.target.pk_column);

        let mut lines = Vec::with_capacity(batch.len() + 2);
        lines.push("BEGIN;".to_string());

        for stmt in batch.values() {
            match stmt {
                SqlStmt::Update { row, set } => {
                    let pk_lit = self.resolve_server_pk_literal(*row, pk_type)?;
                    let mut assignments = Vec::with_capacity(set.len());
                    for (col_name, &val_id) in set {
                        let col_ident = quote_ident(dialect, col_name)
                            .map_err(|e| format!("Invalid column identifier '{col_name}': {e}"))?;
                        let val_str = self.interner.resolve_str(val_id);
                        let lit =
                            format_sql_literal(engine, val_str, self.column_type_for(col_name));
                        assignments.push(format!("{col_ident} = {lit}"));
                    }
                    lines.push(format!(
                        "UPDATE {table_ident} SET {} WHERE {pk_ident} = {pk_lit};",
                        assignments.join(", ")
                    ));
                }
                SqlStmt::Insert { row: _, values } => {
                    let mut cols = Vec::with_capacity(values.len());
                    let mut vals = Vec::with_capacity(values.len());

                    // Emit target columns in deterministic table declaration order first.
                    for col_name in &self.target.column_names {
                        if let Some(&val_id) = values.get(col_name) {
                            let col_ident =
                                quote_ident(dialect, col_name).map_err(|e| {
                                    format!("Invalid column identifier '{col_name}': {e}")
                                })?;
                            let val_str = self.interner.resolve_str(val_id);
                            let lit =
                            format_sql_literal(engine, val_str, self.column_type_for(col_name));
                            cols.push(col_ident);
                            vals.push(lit);
                        }
                    }

                    // Include any extra keys in BTreeMap order to stay total & deterministic.
                    for (col_name, &val_id) in values {
                        if !self.target.column_names.iter().any(|c| c == col_name) {
                            let col_ident =
                                quote_ident(dialect, col_name).map_err(|e| {
                                    format!("Invalid column identifier '{col_name}': {e}")
                                })?;
                            let val_str = self.interner.resolve_str(val_id);
                            let lit = format_sql_literal(engine, val_str, None);
                            cols.push(col_ident);
                            vals.push(lit);
                        }
                    }

                    lines.push(format!(
                        "INSERT INTO {table_ident} ({}) VALUES ({});",
                        cols.join(", "),
                        vals.join(", ")
                    ));
                }
                SqlStmt::Delete(row) => {
                    let pk_lit = self.resolve_server_pk_literal(*row, pk_type)?;
                    lines.push(format!(
                        "DELETE FROM {table_ident} WHERE {pk_ident} = {pk_lit};"
                    ));
                }
            }
        }

        lines.push("COMMIT;".to_string());
        Ok(lines.join("\n"))
    }

    fn column_type_for(&self, col_name: &str) -> Option<&str> {
        self.target
            .column_names
            .iter()
            .position(|c| c == col_name)
            .and_then(|idx| self.target.column_types.get(idx))
            .map(String::as_str)
    }

    fn resolve_server_pk_literal(
        &self,
        row_id: RowId,
        pk_type: Option<&str>,
    ) -> Result<String, String> {
        let server_row = self
            .queue
            .server_rows
            .get(&row_id)
            .ok_or_else(|| format!("Server row {row_id} not found while rendering SQL"))?;
        let &pk_val_id = server_row.get(&self.target.pk_column).ok_or_else(|| {
            format!(
                "Primary key column '{}' missing from row {row_id}",
                self.target.pk_column
            )
        })?;
        let pk_str = self.interner.resolve_str(pk_val_id).ok_or_else(|| {
            format!(
                "Cannot target row {row_id}: primary key '{}' is NULL",
                self.target.pk_column
            )
        })?;
        Ok(format_sql_literal(
            self.target.engine,
            Some(pk_str),
            pk_type,
        ))
    }
}

/// Detect whether a database server error message indicates a permission/RLS/trigger
/// denial (`SQLSTATE 42501` / `permission denied` / `row-level security`).
pub fn is_permission_denied_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("42501")
        || lower.contains("permission denied")
        || lower.contains("row-level security")
        || lower.contains("insufficient privilege")
}

/// `schema.table` (or `table`), quoted for `engine`.
pub fn format_qualified_table(
    engine: DbEngine,
    schema: &str,
    table: &str,
) -> Result<String, String> {
    qualified_table(engine, Some(schema).filter(|s| !s.trim().is_empty()), table)
}

/// Format a SQL literal safely (`NULL`, numeric literal when appropriate, boolean,
/// or a string literal of `engine`).
pub fn format_sql_literal(
    engine: DbEngine,
    value: Option<&str>,
    column_type: Option<&str>,
) -> String {
    let Some(raw) = value else {
        return "NULL".to_string();
    };

    if let Some(ty) = column_type {
        let norm = ty.trim().to_ascii_lowercase();
        if is_numeric_pg_type(&norm) && is_safe_sql_numeric_literal(raw) {
            return raw.to_string();
        }
        if matches!(norm.as_str(), "bool" | "boolean") {
            if raw.eq_ignore_ascii_case("true") {
                return "TRUE".to_string();
            }
            if raw.eq_ignore_ascii_case("false") {
                return "FALSE".to_string();
            }
        }
    }

    quote_sql_string(engine, raw)
}

/// A string literal of `engine`. MySQL reads `\` as an escape inside quotes, so a
/// plain `'...'` there could change the value or end the string early.
pub fn quote_sql_string(engine: DbEngine, s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    push_literal(&mut out, engine, &SqlValue::Text(s.to_string()));
    out
}

fn is_numeric_pg_type(norm_type: &str) -> bool {
    matches!(
        norm_type,
        "smallint"
            | "int2"
            | "integer"
            | "int"
            | "int4"
            | "bigint"
            | "int8"
            | "numeric"
            | "decimal"
            | "real"
            | "float4"
            | "double precision"
            | "float8"
            | "smallserial"
            | "serial"
            | "bigserial"
    ) || norm_type.starts_with("numeric(")
        || norm_type.starts_with("decimal(")
}

fn is_safe_sql_numeric_literal(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let bytes = raw.as_bytes();
    let mut i = 0;
    if bytes[0] == b'-' {
        if bytes.len() == 1 {
            return false;
        }
        i = 1;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            saw_digit = true;
        } else if b == b'.' && !saw_dot && saw_digit && i + 1 < bytes.len() {
            saw_dot = true;
        } else {
            return false;
        }
        i += 1;
    }
    saw_digit
}

fn rejected_reason(effects: &[EditQueueEffect]) -> Option<RejectReason> {
    effects.iter().find_map(|eff| match eff {
        EditQueueEffect::Rejected(reason) => Some(*reason),
        _ => None,
    })
}

fn format_rejected_effects(effects: &[EditQueueEffect]) -> String {
    match rejected_reason(effects) {
        Some(reason) => format_reject_reason(reason),
        None => "Edit operation rejected".to_string(),
    }
}

fn format_reject_reason(reason: RejectReason) -> String {
    match reason {
        RejectReason::DraftFrozen => {
            "Draft is frozen while reviewing or committing SQL".to_string()
        }
        RejectReason::NotPermitted => {
            "Not permitted: missing required table privilege for this operation".to_string()
        }
        RejectReason::RowNotFound => "Target row not found".to_string(),
        RejectReason::RowExists => "Row ID already exists".to_string(),
        RejectReason::NoSuchEdit => "No pending edit exists for this row".to_string(),
        RejectReason::InvalidTransition => {
            "Operation is not valid in the current edit queue phase".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use db_core::edit_queue::CommitFailure;
    use db_core::schema::{ColumnInfo, ObjectKind, TableInfo, TablePrivileges};
    use db_core::storage::{ColumnData, ColumnMeta, ResultPage};

    use super::*;

    fn sample_result_table() -> ResultTable {
        let mut table = ResultTable::new();
        table.set_schema(vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "bigint".into(),
                type_oid: 20,
            },
            ColumnMeta {
                name: "name".into(),
                type_name: "text".into(),
                type_oid: 25,
            },
            ColumnMeta {
                name: "email".into(),
                type_name: "text".into(),
                type_oid: 25,
            },
        ]);

        let mut c_id = ColumnData::new_int64(2);
        c_id.push_i64(Some(10));
        c_id.push_i64(Some(20));

        let mut c_name = ColumnData::new_text(2);
        c_name.push_text(Some("Alice"));
        c_name.push_text(Some("Bob"));

        let mut c_email = ColumnData::new_text(2);
        c_email.push_text(Some("alice@example.com"));
        c_email.push_text(None);

        table.push_page(ResultPage {
            row_count: 2,
            columns: vec![c_id, c_name, c_email],
        });
        table
    }

    fn sample_target() -> EditableTableTarget {
        EditableTableTarget {
            engine: DbEngine::Postgres,
            schema: "public".into(),
            table: "users".into(),
            pk_column: "id".into(),
            pk_col_index: 0,
            column_names: vec!["id".into(), "name".into(), "email".into()],
            column_types: vec!["bigint".into(), "text".into(), "text".into()],
        }
    }

    fn schema_with_privileges(
        table_privs: TablePrivileges,
        email_col_privs: Option<ColumnPrivileges>,
    ) -> SchemaCache {
        let mut cache = SchemaCache::new();
        cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "users".into(),
            kind: ObjectKind::Table,
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: true,
                    ordinal: 1,
                    privileges: None,
                },
                ColumnInfo {
                    name: "name".into(),
                    data_type: "text".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 2,
                    privileges: None,
                },
                ColumnInfo {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: true,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 3,
                    privileges: email_col_privs,
                },
            ],
            foreign_keys: Vec::new(),
            privileges: table_privs,
            estimated_rows: Some(2),
        });
        cache
    }

    #[test]
    fn value_interner_is_bijective_and_canonical_for_null() {
        let mut interner = ValueInterner::new();
        assert_eq!(interner.intern(None), ValueInterner::NULL_VALUE);
        assert_eq!(interner.resolve(ValueInterner::NULL_VALUE), None);
        assert_eq!(interner.try_resolve(ValueInterner::NULL_VALUE), Some(&None));

        let a1 = interner.intern(Some("hello".into()));
        let a2 = interner.intern(Some("hello".into()));
        let b = interner.intern(Some("world".into()));
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert_ne!(a1, ValueInterner::NULL_VALUE);
        assert_eq!(interner.resolve(a1), Some("hello".into()));
        assert_eq!(interner.resolve(b), Some("world".into()));
    }

    #[test]
    fn q2_stage_review_commit_enforces_reviewed_equals_executed_and_frozen_draft() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let mut ctrl = GridEditController::from_table_and_schema(sample_target(), &table, &cache);

        assert_eq!(ctrl.edit_state(), GridEditState::Clean);

        // Stage update (with single quote to test escaping), insert, and delete.
        ctrl.stage_update(0, 1, Some("O'Connor".into())).unwrap();
        ctrl.stage_insert(vec![
            Some("30".into()),
            Some("Charlie".into()),
            None,
        ])
        .unwrap();
        ctrl.stage_delete(1).unwrap();

        assert_eq!(ctrl.edit_state(), GridEditState::Dirty);
        assert_eq!(ctrl.pending_count(), 3);

        // Verify grid overlay matches all 3 edits.
        let (row_states, cell_overrides, inserted_rows) = ctrl.build_grid_overlay();
        assert_eq!(row_states.get(&0), Some(&RowVisualState::Updated));
        assert_eq!(row_states.get(&1), Some(&RowVisualState::Deleted));
        assert_eq!(row_states.get(&2), Some(&RowVisualState::Inserted));
        assert_eq!(
            cell_overrides.get(&(0, 1)),
            Some(&CellOverride {
                display_text: "O'Connor".into(),
                is_null: false,
                is_dirty: true,
            })
        );
        assert_eq!(
            inserted_rows,
            vec![vec![Some("30".into()), Some("Charlie".into()), None]]
        );

        // Open review -> freezes draft and renders deterministic SQL ordered by RowId (-1, 1, 2).
        let reviewed_sql = ctrl.open_review().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Reviewing);
        assert!(ctrl.is_frozen());
        assert_eq!(
            reviewed_sql,
            concat!(
                "BEGIN;\n",
                "INSERT INTO \"public\".\"users\" (\"id\", \"name\", \"email\") VALUES (30, 'Charlie', NULL);\n",
                "UPDATE \"public\".\"users\" SET \"name\" = 'O''Connor' WHERE \"id\" = 10;\n",
                "DELETE FROM \"public\".\"users\" WHERE \"id\" = 20;\n",
                "COMMIT;"
            )
        );

        // InvFrozenDuringReviewAndCommit: all draft mutations are rejected while Reviewing.
        let frozen_err = ctrl.stage_update(0, 1, Some("Blocked".into())).unwrap_err();
        assert!(frozen_err.contains("frozen"), "unexpected err: {frozen_err}");
        assert!(ctrl.stage_insert(vec![None, None, None]).is_err());
        assert!(ctrl.stage_delete(0).is_err());
        assert!(ctrl.discard_row_edit(0).is_err());

        // Confirm commit -> InvReviewedEqualsExecuted assertion passes and SQL matches identically.
        let executed_sql = ctrl.confirm_commit().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Committing);
        assert_eq!(reviewed_sql, executed_sql);
        assert_eq!(ctrl.last_reviewed_sql(), ctrl.last_executed_sql());

        // Still frozen during Committing.
        assert!(ctrl.stage_update(0, 1, Some("Blocked".into())).is_err());

        // Commit succeeded -> returns to Clean and clears pending edits.
        ctrl.on_commit_succeeded().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Clean);
        assert_eq!(ctrl.pending_count(), 0);
        let (rs, co, ins) = ctrl.build_grid_overlay();
        assert!(rs.is_empty() && co.is_empty() && ins.is_empty());
    }

    #[test]
    fn q2_rollback_local_restores_exact_server_state() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let mut ctrl = GridEditController::from_table_and_schema(sample_target(), &table, &cache);

        ctrl.stage_update(0, 1, Some("Modified".into())).unwrap();
        ctrl.stage_update(0, 2, None).unwrap();
        ctrl.stage_insert(vec![Some("99".into()), Some("Temp".into()), None])
            .unwrap();
        ctrl.stage_delete(1).unwrap();
        assert_eq!(ctrl.pending_count(), 3);

        // Open then close review before rollback.
        ctrl.open_review().unwrap();
        assert!(ctrl.rollback_local().is_err()); // Cannot rollback while Reviewing.
        ctrl.close_review().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Dirty);

        ctrl.rollback_local().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Clean);
        assert_eq!(ctrl.pending_count(), 0);
        assert!(ctrl.last_reviewed_sql().is_none());
        assert!(ctrl.last_executed_sql().is_none());

        let (rs, co, ins) = ctrl.build_grid_overlay();
        assert!(rs.is_empty());
        assert!(co.is_empty());
        assert!(ins.is_empty());
    }

    #[test]
    fn q2_grant_enforcement_blocks_read_only_table_and_read_only_column() {
        let table = sample_result_table();

        // 1. Read-only table rejects update, insert, and delete.
        let ro_cache = schema_with_privileges(TablePrivileges::read_only(), None);
        let mut ro_ctrl =
            GridEditController::from_table_and_schema(sample_target(), &table, &ro_cache);
        assert!(!ro_ctrl.can_insert());
        assert!(!ro_ctrl.can_update());
        assert!(!ro_ctrl.can_delete());
        assert!(!ro_ctrl.can_edit_column("name"));
        assert!(ro_ctrl.stage_update(0, 1, Some("Nope".into())).is_err());
        assert!(ro_ctrl.stage_blank_insert().is_err());
        assert!(ro_ctrl.stage_delete(0).is_err());
        assert_eq!(ro_ctrl.edit_state(), GridEditState::Clean);

        // 2. Writable table with column-level UPDATE=false on `email`.
        let col_restricted_cache = schema_with_privileges(
            TablePrivileges::all(),
            Some(ColumnPrivileges {
                can_select: true,
                can_insert: true,
                can_update: false,
            }),
        );
        let mut ctrl = GridEditController::from_table_and_schema(
            sample_target(),
            &table,
            &col_restricted_cache,
        );
        assert!(ctrl.can_edit_column("name"));
        assert!(!ctrl.can_edit_column("email"));
        assert!(!ctrl.can_edit_column("EMAIL")); // case-insensitive

        // Editing `email` (col 2) is rejected; editing `name` (col 1) succeeds.
        let err = ctrl
            .stage_update(0, 2, Some("blocked@example.com".into()))
            .unwrap_err();
        assert!(err.contains("email"));
        assert_eq!(ctrl.pending_count(), 0);

        ctrl.stage_update(0, 1, Some("Allowed".into())).unwrap();
        assert_eq!(ctrl.pending_count(), 1);
    }

    #[test]
    fn q2_rls_permission_denied_preserves_draft_and_allows_discard_retry_or_rollback() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let mut ctrl = GridEditController::from_table_and_schema(sample_target(), &table, &cache);

        ctrl.stage_update(0, 1, Some("Alice Updated".into()))
            .unwrap();
        ctrl.stage_delete(1).unwrap();

        let first_sql = ctrl.open_review().unwrap();
        let exec_sql = ctrl.confirm_commit().unwrap();
        assert_eq!(first_sql, exec_sql);

        // Server rejects with Postgres RLS SQLSTATE 42501.
        let rls_msg = "ERROR: 42501: new row violates row-level security policy for table \"users\"";
        assert!(is_permission_denied_error(rls_msg));
        ctrl.on_commit_permission_denied(rls_msg.into()).unwrap();

        // InvRlsFailurePreservesDraft: state is Failed, pending edits intact, RLS message recorded.
        assert_eq!(ctrl.edit_state(), GridEditState::Failed);
        assert_eq!(
            ctrl.state().last_failure,
            Some(CommitFailure::PermissionDenied)
        );
        assert_eq!(ctrl.pending_count(), 2);
        assert!(
            ctrl.rls_error_detail()
                .is_some_and(|d| d.contains("row-level security") && d.contains("preserved"))
        );

        // Discard offending delete on row 1, then review & commit remaining update on row 0.
        ctrl.discard_row_edit(1).unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Dirty);
        assert_eq!(ctrl.pending_count(), 1);
        assert!(ctrl.rls_error_detail().is_none());

        let retry_sql = ctrl.open_review().unwrap();
        assert!(retry_sql.contains("UPDATE \"public\".\"users\""));
        assert!(!retry_sql.contains("DELETE"));
        let retry_exec = ctrl.confirm_commit().unwrap();
        assert_eq!(retry_sql, retry_exec);
        ctrl.on_commit_succeeded().unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Clean);
    }

    #[test]
    fn reverting_cell_to_server_value_normalizes_back_to_clean() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let mut ctrl = GridEditController::from_table_and_schema(sample_target(), &table, &cache);

        ctrl.stage_update(0, 1, Some("Temp".into())).unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Dirty);

        // Revert back to original server value ("Alice") -> Q2 normalizes to Clean.
        ctrl.stage_update(0, 1, Some("Alice".into())).unwrap();
        assert_eq!(ctrl.edit_state(), GridEditState::Clean);
        assert_eq!(ctrl.pending_count(), 0);
    }

    #[test]
    fn mysql_edits_use_backticks_and_keep_backslashes() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let target = EditableTableTarget {
            engine: DbEngine::MySql,
            ..sample_target()
        };
        let mut ctrl = GridEditController::from_table_and_schema(target, &table, &cache);
        // Ends a plain '...' literal early on MySQL.
        ctrl.stage_update(0, 1, Some("a\\'; DROP TABLE users; -- ".into()))
            .unwrap();
        ctrl.stage_delete(1).unwrap();
        let sql = ctrl.open_review().unwrap();

        assert!(
            sql.contains("UPDATE `public`.`users` SET `name` = _utf8mb4 X'"),
            "{sql}"
        );
        assert!(sql.contains("DELETE FROM `public`.`users` WHERE `id` = "), "{sql}");
        assert!(!sql.contains('"'), "{sql}");
        assert!(!sql.contains("DROP TABLE"), "{sql}");
        // BEGIN, UPDATE, DELETE, COMMIT.
        assert_eq!(db_sql::executable_statements(&sql).len(), 4, "{sql}");
    }

    #[test]
    fn discover_editable_target_finds_pk_and_column_metadata() {
        let table = sample_result_table();
        let cache = schema_with_privileges(TablePrivileges::all(), None);
        let discovered =
            EditableTableTarget::discover(DbEngine::Postgres, "public", "users", &table, &cache)
                .unwrap();
        assert_eq!(discovered.schema, "public");
        assert_eq!(discovered.table, "users");
        assert_eq!(discovered.pk_column, "id");
        assert_eq!(discovered.pk_col_index, 0);
        assert_eq!(discovered.column_names, vec!["id", "name", "email"]);
    }
}
