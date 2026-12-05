//! Phase 3 edit/commit/rollback/RLS & explicit transaction integration tests.
//!
//! Includes:
//! - Offline deterministic `Q2` (`EditQueue`) and `Q1` (`SessionCore` close-tab guard) tests
//!   that always run during `cargo test --workspace`.
//! - Live PostgreSQL integration tests gated on the `DATABASE_URL` environment variable
//!   (printing a skip notice and returning cleanly when unset).

use std::sync::Arc;

use db_core::driver::{ConnectionConfig, Credentials, DbDriver, DbError, DbSession};
use db_core::edit_queue::{
    CommitFailure, EditQueueEffect, EditQueueInput, EditQueueState, GridEditState, PendingEdits,
    RejectReason, Row, RowEdit, RowId, Rows, SqlBatch, SqlStmt, TableGrants, Value, render_sql,
    step as edit_step, view_of,
};
use db_core::session::{
    QueryId, SessionCore, SessionEffect, SessionInput, SessionMode, SessionState, TabState,
    step as session_step,
};
use db_pg::{INITIAL_PAGE_ROWS, PgDriver, connection_config_from_url};
use db_sql::dialect::{Dialect, quote_ident};
use db_transport::DirectTransport;

const ALL_GRANTS: TableGrants = TableGrants {
    can_insert: true,
    can_update: true,
    can_delete: true,
};

const READ_ONLY_GRANTS: TableGrants = TableGrants {
    can_insert: false,
    can_update: false,
    can_delete: false,
};

fn row(cells: &[(&str, Value)]) -> Row {
    cells.iter().map(|(c, v)| ((*c).to_string(), *v)).collect()
}

fn live_pg_config(test_name: &str) -> Option<(ConnectionConfig, Credentials)> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("[integration::pg_edit_tx] skipping {test_name}: DATABASE_URL is not set");
            return None;
        }
    };
    let parsed = connection_config_from_url(&url)
        .unwrap_or_else(|e| panic!("invalid DATABASE_URL for {test_name}: {e}"));
    Some(parsed)
}

/// Convert a deterministic `Q2` [`SqlBatch`] into executable PostgreSQL statements
/// ordered strictly by `RowId` using `db_sql::dialect::quote_ident`.
fn sql_statements_for_batch(table: &str, pk_col: &str, batch: &SqlBatch) -> Vec<String> {
    let q_table = quote_ident(Dialect::Postgres, table).expect("valid table ident");
    let q_pk = quote_ident(Dialect::Postgres, pk_col).expect("valid pk ident");

    batch
        .values()
        .map(|stmt| match stmt {
            SqlStmt::Update { row, set } => {
                let assignments: Vec<String> = set
                    .iter()
                    .map(|(col, val)| {
                        let q_col = quote_ident(Dialect::Postgres, col).expect("valid col ident");
                        format!("{q_col} = {val}")
                    })
                    .collect();
                format!(
                    "UPDATE {q_table} SET {} WHERE {q_pk} = {row}",
                    assignments.join(", ")
                )
            }
            SqlStmt::Insert { row, values } => {
                let mut cols = vec![q_pk.clone()];
                let mut vals = vec![row.to_string()];
                for (col, val) in values {
                    cols.push(quote_ident(Dialect::Postgres, col).expect("valid col ident"));
                    vals.push(val.to_string());
                }
                format!(
                    "INSERT INTO {q_table} ({}) VALUES ({})",
                    cols.join(", "),
                    vals.join(", ")
                )
            }
            SqlStmt::Delete(row) => format!("DELETE FROM {q_table} WHERE {q_pk} = {row}"),
        })
        .collect()
}

async fn fetch_rows_from_pg(session: &mut dyn DbSession, table: &str) -> Rows {
    let q_table = quote_ident(Dialect::Postgres, table).expect("valid table ident");
    let sql = format!("SELECT id, a, b FROM {q_table} ORDER BY id");
    let res = session
        .execute_query(&sql, INITIAL_PAGE_ROWS)
        .await
        .expect("SELECT verification query failed");
    let page = res
        .first_page
        .expect("expected first_page from SELECT")
        .page;

    let mut rows = Rows::new();
    for idx in 0..page.row_count {
        let id: RowId = page
            .full_value_text(idx, 0)
            .expect("missing id")
            .parse()
            .expect("id should parse as i64");
        let a: Value = page
            .full_value_text(idx, 1)
            .expect("missing a")
            .parse()
            .expect("a should parse as i64");
        let b: Value = page
            .full_value_text(idx, 2)
            .expect("missing b")
            .parse()
            .expect("b should parse as i64");
        rows.insert(id, row(&[("a", a), ("b", b)]));
    }
    rows
}

// =============================================================================
// Offline deterministic Phase 3 Q2 & Q1 tests (always run)
// =============================================================================

#[test]
fn offline_q2_edit_review_commit_and_local_rollback() {
    let initial = Rows::from([
        (1, row(&[("a", 10), ("b", 100)])),
        (2, row(&[("a", 20), ("b", 200)])),
    ]);
    let mut state = EditQueueState::new(initial.clone(), ALL_GRANTS);

    // Stage Update + Insert + Delete -> Dirty.
    let (next, effs) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "a".into(),
            value: 99,
        },
    );
    assert_eq!(effs, vec![EditQueueEffect::RefreshGrid]);
    state = next;

    let (next, effs) = edit_step(
        &state,
        EditQueueInput::StageInsert {
            row: 3,
            values: row(&[("a", 30), ("b", 300)]),
        },
    );
    assert_eq!(effs, vec![EditQueueEffect::RefreshGrid]);
    state = next;

    let (next, effs) = edit_step(&state, EditQueueInput::StageDelete(2));
    assert_eq!(effs, vec![EditQueueEffect::RefreshGrid]);
    state = next;
    assert_eq!(state.edit_state, GridEditState::Dirty);

    // OpenReview freezes the draft and snapshots deterministic SQL.
    let expected_batch = render_sql(&state.pending_edits);
    let (next, effs) = edit_step(&state, EditQueueInput::OpenReview);
    assert_eq!(
        effs,
        vec![EditQueueEffect::OpenReviewModal(expected_batch.clone())]
    );
    state = next;
    assert_eq!(state.edit_state, GridEditState::Reviewing);
    assert_eq!(state.reviewed_sql_snapshot, Some(expected_batch.clone()));

    // Draft mutations are rejected while frozen (`DraftFrozen`).
    let (same, rej_effs) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "b".into(),
            value: 123,
        },
    );
    assert_eq!(same, state);
    assert_eq!(rej_effs, vec![EditQueueEffect::Rejected(RejectReason::DraftFrozen)]);

    // ConfirmCommit emits the EXACT reviewed batch (`InvReviewedEqualsExecuted`).
    let (next, effs) = edit_step(&state, EditQueueInput::ConfirmCommit);
    assert_eq!(effs, vec![EditQueueEffect::ExecuteBatch(expected_batch.clone())]);
    state = next;
    assert_eq!(state.edit_state, GridEditState::Committing);
    assert_eq!(state.executed_sql, state.reviewed_sql_snapshot);

    // CommitSucceeded applies the batch to server_rows and returns to Clean.
    let (next, effs) = edit_step(&state, EditQueueInput::CommitSucceeded);
    assert_eq!(
        effs,
        vec![
            EditQueueEffect::CloseReviewModal,
            EditQueueEffect::RefreshGrid,
        ]
    );
    state = next;
    assert_eq!(state.edit_state, GridEditState::Clean);
    assert!(state.pending_edits.is_empty());
    let committed_rows = Rows::from([
        (1, row(&[("a", 99), ("b", 100)])),
        (3, row(&[("a", 30), ("b", 300)])),
    ]);
    assert_eq!(state.server_rows, committed_rows);

    // Local rollback restores the grid view back to server_rows without touching the server.
    let (next, _) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "b".into(),
            value: 555,
        },
    );
    let (next, _) = edit_step(&next, EditQueueInput::StageDelete(3));
    let (next, _) = edit_step(&next, EditQueueInput::OpenReview);
    let (next, effs) = edit_step(&next, EditQueueInput::CloseReview);
    assert_eq!(effs, vec![EditQueueEffect::CloseReviewModal]);
    assert_eq!(next.edit_state, GridEditState::Dirty);

    let (rolled_back, effs) = edit_step(&next, EditQueueInput::RollbackLocal);
    assert_eq!(effs, vec![EditQueueEffect::RefreshGrid]);
    assert_eq!(rolled_back.edit_state, GridEditState::Clean);
    assert!(rolled_back.pending_edits.is_empty());
    assert_eq!(rolled_back.server_rows, committed_rows);
    assert_eq!(
        view_of(&rolled_back.server_rows, &rolled_back.pending_edits),
        committed_rows
    );
}

#[test]
fn offline_q2_grant_denied_and_rls_permission_denied_recovery() {
    let initial = Rows::from([
        (1, row(&[("a", 10), ("b", 100)])),
        (2, row(&[("a", 20), ("b", 200)])),
    ]);

    // 1. Read-only grants reject all mutation kinds cleanly (`InvGrantEnforcement`).
    let ro = EditQueueState::new(initial.clone(), READ_ONLY_GRANTS);
    for input in [
        EditQueueInput::StageUpdate {
            row: 1,
            col: "a".into(),
            value: 11,
        },
        EditQueueInput::StageInsert {
            row: 3,
            values: row(&[("a", 30), ("b", 300)]),
        },
        EditQueueInput::StageDelete(2),
    ] {
        let (same, effs) = edit_step(&ro, input);
        assert_eq!(same, ro);
        assert_eq!(
            effs,
            vec![EditQueueEffect::Rejected(RejectReason::NotPermitted)]
        );
    }

    // 2. RLS `CommitPermissionDenied` preserves draft in `Failed`, then discard + retry succeeds.
    let mut state = EditQueueState::new(initial.clone(), ALL_GRANTS);
    let (next, _) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "a".into(),
            value: 111,
        },
    );
    let (next, _) = edit_step(
        &next,
        EditQueueInput::StageUpdate {
            row: 2,
            col: "a".into(),
            value: 222,
        },
    );
    let expected_draft = next.pending_edits.clone();
    let (next, _) = edit_step(&next, EditQueueInput::OpenReview);
    let (next, _) = edit_step(&next, EditQueueInput::ConfirmCommit);
    state = next;

    let (failed, effs) = edit_step(&state, EditQueueInput::CommitPermissionDenied);
    assert_eq!(
        effs,
        vec![
            EditQueueEffect::CloseReviewModal,
            EditQueueEffect::ShowCommitError(CommitFailure::PermissionDenied),
        ]
    );
    assert_eq!(failed.edit_state, GridEditState::Failed);
    assert_eq!(failed.last_failure, Some(CommitFailure::PermissionDenied));
    assert_eq!(failed.server_rows, initial);
    assert_eq!(failed.pending_edits, expected_draft);

    // Discard the protected row (1) and retry committing row (2).
    let (next, effs) = edit_step(&failed, EditQueueInput::DiscardSingleEdit(1));
    assert_eq!(effs, vec![EditQueueEffect::RefreshGrid]);
    assert_eq!(next.edit_state, GridEditState::Dirty);
    assert_eq!(
        next.pending_edits,
        PendingEdits::from([(2, RowEdit::Update(row(&[("a", 222)])))])
    );

    let (next, _) = edit_step(&next, EditQueueInput::OpenReview);
    let (next, _) = edit_step(&next, EditQueueInput::ConfirmCommit);
    let (done, _) = edit_step(&next, EditQueueInput::CommitSucceeded);
    assert_eq!(done.edit_state, GridEditState::Clean);
    assert_eq!(
        done.server_rows,
        Rows::from([
            (1, row(&[("a", 10), ("b", 100)])),
            (2, row(&[("a", 222), ("b", 200)])),
        ])
    );
}

#[test]
fn offline_q1_close_tab_guard_and_streaming_auto_rollback() {
    // 1. Open explicit user transaction -> ClosePromptPending -> Cancel -> Commit.
    let (core, _) = session_step(
        &SessionCore::closed(),
        SessionInput::OpenTab(SessionMode::ManualCommit),
    );
    let (core, effs) = session_step(&core, SessionInput::ExecuteQuery);
    assert!(effs.contains(&SessionEffect::TxBegin));
    let (core, _) = session_step(
        &core,
        SessionInput::ReceivePage {
            qid: QueryId(1),
            count: 2,
            eof: true,
        },
    );
    assert_eq!(core.session, SessionState::InTransaction { active: None });

    let (prompted, effs) = session_step(&core, SessionInput::RequestCloseTab);
    assert_eq!(prompted.tab, TabState::ClosePromptPending);
    assert_eq!(effs, vec![SessionEffect::ShowClosePrompt]);

    let (reopened, effs) = session_step(&prompted, SessionInput::CancelClosePrompt);
    assert_eq!(reopened.tab, TabState::Open);
    assert_eq!(effs, vec![SessionEffect::HideClosePrompt]);

    let (prompted_again, _) = session_step(&reopened, SessionInput::RequestCloseTab);
    let (closed_commit, effs) = session_step(&prompted_again, SessionInput::ConfirmCloseCommit);
    assert_eq!(closed_commit.tab, TabState::Closed);
    assert_eq!(
        effs,
        vec![
            SessionEffect::TxCommit,
            SessionEffect::CloseSession,
            SessionEffect::TabClosed,
        ]
    );

    // 2. Active query in tx blocks ConfirmCloseCommit, while ConfirmCloseRollback closes cleanly.
    let (core, _) = session_step(
        &SessionCore::closed(),
        SessionInput::OpenTab(SessionMode::ManualCommit),
    );
    let (core, _) = session_step(&core, SessionInput::ExecuteQuery);
    let (prompted, effs) = session_step(&core, SessionInput::RequestCloseTab);
    assert_eq!(prompted.tab, TabState::ClosePromptPending);
    assert_eq!(effs, vec![SessionEffect::ShowClosePrompt]);

    let (still_prompted, commit_effs) = session_step(&prompted, SessionInput::ConfirmCloseCommit);
    assert_eq!(still_prompted, prompted);
    assert!(commit_effs.is_empty());

    let (closed_rb, rb_effs) = session_step(&still_prompted, SessionInput::ConfirmCloseRollback);
    assert_eq!(closed_rb.tab, TabState::Closed);
    assert_eq!(
        rb_effs,
        vec![
            SessionEffect::SendCancel(QueryId(1)),
            SessionEffect::ReleasePortal(QueryId(1)),
            SessionEffect::QueryCancelled(QueryId(1)),
            SessionEffect::TxRollback,
            SessionEffect::CloseSession,
            SessionEffect::TabClosed,
        ]
    );

    // 3. StreamingReadOnly (autocommit open portal) auto-rolls back and closes WITHOUT prompt.
    let (core, _) = session_step(
        &SessionCore::closed(),
        SessionInput::OpenTab(SessionMode::AutoCommit),
    );
    let (core, _) = session_step(&core, SessionInput::ExecuteQuery);
    let (streaming, _) = session_step(
        &core,
        SessionInput::ReceivePage {
            qid: QueryId(1),
            count: 100,
            eof: false,
        },
    );
    assert!(matches!(streaming.session, SessionState::StreamingReadOnly(_)));

    let (closed_stream, effs) = session_step(&streaming, SessionInput::RequestCloseTab);
    assert_eq!(closed_stream.tab, TabState::Closed);
    assert!(!effs.contains(&SessionEffect::ShowClosePrompt));
    assert_eq!(
        effs,
        vec![
            SessionEffect::ReleasePortal(QueryId(1)),
            SessionEffect::QueryCancelled(QueryId(1)),
            SessionEffect::CloseSession,
            SessionEffect::TabClosed,
        ]
    );
}

// =============================================================================
// Live PostgreSQL Phase 3 integration tests (gated on DATABASE_URL)
// =============================================================================

#[tokio::test]
async fn pg_edit_batch_commit_and_rollback() {
    let Some((config, creds)) = live_pg_config("pg_edit_batch_commit_and_rollback") else {
        return;
    };

    let driver = PgDriver::with_transport(Arc::new(DirectTransport::new()));
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");

    let table = "invokedb_p3_edit_batch";
    session
        .execute_query(
            &format!(
                "CREATE TEMP TABLE {table} (\
                    id BIGINT PRIMARY KEY, \
                    a BIGINT NOT NULL, \
                    b BIGINT NOT NULL\
                )"
            ),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("CREATE TEMP TABLE failed");
    session
        .execute_query(
            &format!("INSERT INTO {table} (id, a, b) VALUES (1, 10, 100), (2, 20, 200)"),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("seed INSERT failed");

    let initial_rows = fetch_rows_from_pg(session.as_mut(), table).await;
    assert_eq!(
        initial_rows,
        Rows::from([
            (1, row(&[("a", 10), ("b", 100)])),
            (2, row(&[("a", 20), ("b", 200)])),
        ])
    );

    // Build Q2 reviewed batch: UPDATE row 1, DELETE row 2, INSERT row 3.
    let state = EditQueueState::new(initial_rows.clone(), ALL_GRANTS);
    let (state, _) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "a".into(),
            value: 99,
        },
    );
    let (state, _) = edit_step(&state, EditQueueInput::StageDelete(2));
    let (state, _) = edit_step(
        &state,
        EditQueueInput::StageInsert {
            row: 3,
            values: row(&[("a", 30), ("b", 300)]),
        },
    );
    let (state, _) = edit_step(&state, EditQueueInput::OpenReview);
    let (state, effs) = edit_step(&state, EditQueueInput::ConfirmCommit);

    let batch = match effs.as_slice() {
        [EditQueueEffect::ExecuteBatch(batch)] => batch.clone(),
        other => panic!("expected ExecuteBatch effect, got {other:?}"),
    };
    let statements = sql_statements_for_batch(table, "id", &batch);
    assert_eq!(statements.len(), 3);

    // 1. Execute reviewed batch in an explicit tx and ROLLBACK -> table stays unchanged.
    session.begin_tx().await.expect("begin_tx (rollback) failed");
    for sql in &statements {
        let res = session
            .execute_query(sql, INITIAL_PAGE_ROWS)
            .await
            .unwrap_or_else(|e| panic!("statement failed during rollback test ({sql}): {e}"));
        assert_eq!(res.affected_rows, Some(1));
    }
    session.rollback_tx().await.expect("rollback_tx failed");

    let after_rollback = fetch_rows_from_pg(session.as_mut(), table).await;
    assert_eq!(after_rollback, initial_rows);

    // 2. Execute the exact same reviewed batch in an explicit tx and COMMIT -> exact rows persist.
    session.begin_tx().await.expect("begin_tx (commit) failed");
    for sql in &statements {
        let res = session
            .execute_query(sql, INITIAL_PAGE_ROWS)
            .await
            .unwrap_or_else(|e| panic!("statement failed during commit test ({sql}): {e}"));
        assert_eq!(res.affected_rows, Some(1));
    }
    session.commit_tx().await.expect("commit_tx failed");

    let (committed_state, _) = edit_step(&state, EditQueueInput::CommitSucceeded);
    assert_eq!(committed_state.edit_state, GridEditState::Clean);

    let after_commit = fetch_rows_from_pg(session.as_mut(), table).await;
    assert_eq!(after_commit, committed_state.server_rows);
    assert_eq!(
        after_commit,
        Rows::from([
            (1, row(&[("a", 99), ("b", 100)])),
            (3, row(&[("a", 30), ("b", 300)])),
        ])
    );

    session.close().await.expect("close failed");
}

#[tokio::test]
async fn pg_rls_or_trigger_permission_denied_preserves_draft() {
    let Some((config, creds)) =
        live_pg_config("pg_rls_or_trigger_permission_denied_preserves_draft")
    else {
        return;
    };

    let driver = PgDriver::with_transport(Arc::new(DirectTransport::new()));
    let mut session = driver
        .open_session(&config, &creds)
        .await
        .expect("open_session failed");

    let table = "invokedb_p3_rls_trigger";
    session
        .execute_query(
            &format!(
                "CREATE TEMP TABLE {table} (\
                    id BIGINT PRIMARY KEY, \
                    a BIGINT NOT NULL, \
                    b BIGINT NOT NULL\
                )"
            ),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("CREATE TEMP TABLE failed");
    session
        .execute_query(
            &format!("INSERT INTO {table} (id, a, b) VALUES (1, 10, 100), (2, 20, 200)"),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("seed INSERT failed");

    // Simulate a PostgreSQL RLS/trigger denial with SQLSTATE 42501 (`insufficient_privilege`)
    // on row 1, while row 2 remains writable.
    session
        .execute_query(
            "CREATE OR REPLACE FUNCTION pg_temp.invokedb_deny_protected_row() \
             RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
                 IF OLD.id = 1 THEN \
                     RAISE EXCEPTION 'permission denied by RLS/trigger policy for row %', OLD.id \
                         USING ERRCODE = '42501'; \
                 END IF; \
                 RETURN NEW; \
             END; \
             $$",
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("CREATE FUNCTION failed");
    session
        .execute_query(
            &format!(
                "CREATE TRIGGER trg_invokedb_deny_protected \
                 BEFORE UPDATE ON {table} \
                 FOR EACH ROW EXECUTE PROCEDURE pg_temp.invokedb_deny_protected_row()"
            ),
            INITIAL_PAGE_ROWS,
        )
        .await
        .expect("CREATE TRIGGER failed");

    let initial_rows = fetch_rows_from_pg(session.as_mut(), table).await;
    let state = EditQueueState::new(initial_rows.clone(), ALL_GRANTS);
    let (state, _) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 1,
            col: "a".into(),
            value: 111,
        },
    );
    let (state, _) = edit_step(
        &state,
        EditQueueInput::StageUpdate {
            row: 2,
            col: "a".into(),
            value: 222,
        },
    );
    let expected_draft = state.pending_edits.clone();

    let (state, _) = edit_step(&state, EditQueueInput::OpenReview);
    let (state, effs) = edit_step(&state, EditQueueInput::ConfirmCommit);
    let batch = match effs.as_slice() {
        [EditQueueEffect::ExecuteBatch(batch)] => batch.clone(),
        other => panic!("expected ExecuteBatch effect, got {other:?}"),
    };
    let statements = sql_statements_for_batch(table, "id", &batch);

    // Execute batch inside a transaction: row 1 update MUST fail with DbError::PermissionDenied.
    session.begin_tx().await.expect("begin_tx failed");
    let mut observed_err: Option<DbError> = None;
    for sql in &statements {
        if let Err(err) = session.execute_query(sql, INITIAL_PAGE_ROWS).await {
            observed_err = Some(err);
            break;
        }
    }
    assert!(
        matches!(observed_err, Some(DbError::PermissionDenied(_))),
        "expected DbError::PermissionDenied (42501), got {observed_err:?}"
    );
    session
        .rollback_tx()
        .await
        .expect("rollback_tx after permission denied failed");

    // Feed CommitPermissionDenied into Q2: Failed state preserves full draft while server stays intact.
    let (failed_state, fail_effs) = edit_step(&state, EditQueueInput::CommitPermissionDenied);
    assert_eq!(
        fail_effs,
        vec![
            EditQueueEffect::CloseReviewModal,
            EditQueueEffect::ShowCommitError(CommitFailure::PermissionDenied),
        ]
    );
    assert_eq!(failed_state.edit_state, GridEditState::Failed);
    assert_eq!(
        failed_state.last_failure,
        Some(CommitFailure::PermissionDenied)
    );
    assert_eq!(failed_state.pending_edits, expected_draft);
    assert_eq!(failed_state.server_rows, initial_rows);

    let rows_after_denied = fetch_rows_from_pg(session.as_mut(), table).await;
    assert_eq!(rows_after_denied, initial_rows);

    // Discard denied row 1, re-review, and commit row 2 cleanly.
    let (state, _) = edit_step(&failed_state, EditQueueInput::DiscardSingleEdit(1));
    let (state, _) = edit_step(&state, EditQueueInput::OpenReview);
    let (state, effs) = edit_step(&state, EditQueueInput::ConfirmCommit);
    let retry_batch = match effs.as_slice() {
        [EditQueueEffect::ExecuteBatch(batch)] => batch.clone(),
        other => panic!("expected retry ExecuteBatch, got {other:?}"),
    };
    let retry_stmts = sql_statements_for_batch(table, "id", &retry_batch);
    assert_eq!(retry_stmts.len(), 1);

    session.begin_tx().await.expect("retry begin_tx failed");
    for sql in &retry_stmts {
        let res = session
            .execute_query(sql, INITIAL_PAGE_ROWS)
            .await
            .unwrap_or_else(|e| panic!("retry statement failed ({sql}): {e}"));
        assert_eq!(res.affected_rows, Some(1));
    }
    session.commit_tx().await.expect("retry commit_tx failed");

    let (done, _) = edit_step(&state, EditQueueInput::CommitSucceeded);
    assert_eq!(done.edit_state, GridEditState::Clean);

    let final_rows = fetch_rows_from_pg(session.as_mut(), table).await;
    assert_eq!(final_rows, done.server_rows);
    assert_eq!(
        final_rows,
        Rows::from([
            (1, row(&[("a", 10), ("b", 100)])),
            (2, row(&[("a", 222), ("b", 200)])),
        ])
    );

    session.close().await.expect("close failed");
}
