//! Quint ITF JSON trace parser and conformance replay engine for `db-core` (Q1-Q3).
//!
//! Replays every state transition recorded in `specs/traces/*.itf.json` against
//! the pure Sans-I/O `step(&State, Input) -> (State, Vec<Effect>)` functions,
//! verifying both `next_state` and the exact ordered `Vec<Effect>` while
//! ignoring Quint ghost/environment variables per `specs/VERIFICATION.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use db_core::connection::{
    self, ConnOwner, Fingerprint, ProfileCore, ProfileEffect, ProfileInput, ProfileState,
    SessionId, TransportKind,
};
use db_core::edit_queue::{
    self, CommitFailure, EditQueueEffect, EditQueueInput, EditQueueState, GridEditState,
    PendingEdits, RejectReason, Row, RowEdit, RowId, Rows, SqlBatch, SqlStmt, TableGrants,
};
use db_core::session::{
    self, CancelInfo, GridState, QueryId, SessionCore, SessionEffect, SessionInput, SessionMode,
    SessionState, StreamCursor, TabState, TxQuery,
};
use serde_json::Value;

/// Decode Quint/Apalache's tagged JSON encoding into ordinary JSON values.
pub fn decode_itf(value: &Value) -> Value {
    match value {
        Value::Array(xs) => Value::Array(xs.iter().map(decode_itf).collect()),
        Value::Object(o) if o.len() == 1 && o.contains_key("#bigint") => {
            let s = o["#bigint"].as_str().expect("#bigint must be a string");
            s.parse::<i64>()
                .map(Value::from)
                .or_else(|_| s.parse::<u64>().map(Value::from))
                .unwrap_or_else(|_| Value::String(s.to_owned()))
        }
        Value::Object(o) if o.len() == 1 && o.contains_key("#set") => Value::Array(
            o["#set"]
                .as_array()
                .expect("#set must be an array")
                .iter()
                .map(decode_itf)
                .collect(),
        ),
        Value::Object(o) if o.len() == 1 && o.contains_key("#tup") => Value::Array(
            o["#tup"]
                .as_array()
                .expect("#tup must be an array")
                .iter()
                .map(decode_itf)
                .collect(),
        ),
        Value::Object(o) if o.len() == 1 && o.contains_key("#map") => {
            let pairs = o["#map"].as_array().expect("#map must be an array");
            Value::Array(
                pairs
                    .iter()
                    .map(|p| {
                        let pair = p.as_array().expect("map entry must be pair");
                        assert_eq!(pair.len(), 2, "map entry must have two values");
                        Value::Array(pair.iter().map(decode_itf).collect())
                    })
                    .collect(),
            )
        }
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, v)| (k.clone(), decode_itf(v))).collect())
        }
        _ => value.clone(),
    }
}

fn tagged(v: &Value) -> (&str, &Value) {
    let tag = v
        .get("tag")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("expected sum-type object with `tag`, got: {v}"));
    let payload = v
        .get("value")
        .unwrap_or_else(|| panic!("expected sum-type object with `value`, got: {v}"));
    (tag, payload)
}

fn as_i64(v: &Value) -> i64 {
    if let Some(n) = v.as_i64() {
        return n;
    }
    if let Some(s) = v.get("#bigint").and_then(Value::as_str) {
        return s.parse::<i64>().expect("bigint fits in i64");
    }
    panic!("expected integer or #bigint, got: {v}");
}

fn as_u64(v: &Value) -> u64 {
    u64::try_from(as_i64(v)).unwrap_or_else(|_| panic!("expected non-negative u64, got: {v}"))
}

fn as_usize(v: &Value) -> usize {
    usize::try_from(as_i64(v)).unwrap_or_else(|_| panic!("expected non-negative usize, got: {v}"))
}

fn as_bool(v: &Value) -> bool {
    v.as_bool()
        .unwrap_or_else(|| panic!("expected bool, got: {v}"))
}

fn as_str(v: &Value) -> &str {
    v.as_str()
        .unwrap_or_else(|| panic!("expected string, got: {v}"))
}

fn field<'a>(obj: &'a Value, name: &str) -> &'a Value {
    obj.get(name)
        .unwrap_or_else(|| panic!("missing field `{name}` in: {obj}"))
}

fn map_entries(v: &Value) -> &[Value] {
    v.get("#map")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
        .unwrap_or_else(|| panic!("expected #map array, got: {v}"))
}

fn set_entries(v: &Value) -> &[Value] {
    v.get("#set")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
        .unwrap_or_else(|| panic!("expected #set array, got: {v}"))
}

fn load_states(path: &Path) -> Vec<Value> {
    let raw = fs::read(path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let root: Value = serde_json::from_slice(&raw)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
    root.get("states")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| panic!("missing `states` array in {}", path.display()))
}

// =============================================================================
// Q1 — session.qnt -> db_core::session
// =============================================================================

fn parse_session_mode(v: &Value) -> SessionMode {
    match tagged(v).0 {
        "AutoCommit" => SessionMode::AutoCommit,
        "ManualCommit" => SessionMode::ManualCommit,
        other => panic!("unknown SessionMode tag: {other}"),
    }
}

fn parse_tab_state(v: &Value) -> TabState {
    match tagged(v).0 {
        "Open" => TabState::Open,
        "ClosePromptPending" => TabState::ClosePromptPending,
        "Closed" => TabState::Closed,
        other => panic!("unknown TabState tag: {other}"),
    }
}

fn parse_session_state(v: &Value) -> SessionState {
    let (tag, payload) = tagged(v);
    match tag {
        "Idle" => SessionState::Idle,
        "Executing" => SessionState::Executing {
            qid: QueryId(as_u64(payload)),
        },
        "StreamingReadOnly" => SessionState::StreamingReadOnly(StreamCursor {
            qid: QueryId(as_u64(field(payload, "qid"))),
            loaded: as_usize(field(payload, "loaded")),
            fetch_in_flight: as_bool(field(payload, "fetchInFlight")),
            eof: as_bool(field(payload, "eof")),
        }),
        "InTransaction" => {
            if as_bool(field(payload, "hasActiveQuery")) {
                SessionState::InTransaction {
                    active: Some(TxQuery {
                        qid: QueryId(as_u64(field(payload, "qid"))),
                        streaming: as_bool(field(payload, "streaming")),
                        loaded: as_usize(field(payload, "loaded")),
                        fetch_in_flight: as_bool(field(payload, "fetchInFlight")),
                        eof: as_bool(field(payload, "eof")),
                    }),
                }
            } else {
                SessionState::InTransaction { active: None }
            }
        }
        "Cancelling" => SessionState::Cancelling(CancelInfo {
            qid: QueryId(as_u64(field(payload, "qid"))),
            return_to_tx: as_bool(field(payload, "returnToTx")),
        }),
        "Disconnected" => SessionState::Disconnected,
        other => panic!("unknown SessionState tag: {other}"),
    }
}

fn parse_session_core(state_obj: &Value) -> SessionCore {
    // Ignore ghost/environment vars: prev, terminalEventsEmitted, executedSinceOpen, inFlight.
    let s = field(state_obj, "s");
    let grid = field(s, "grid");
    SessionCore {
        tab: parse_tab_state(field(s, "tab")),
        mode: parse_session_mode(field(s, "mode")),
        session: parse_session_state(field(s, "session")),
        session_connected: as_bool(field(s, "sessionConnected")),
        next_qid: QueryId(as_u64(field(s, "nextQid"))),
        grid: GridState {
            qid: QueryId(as_u64(field(grid, "qid"))),
            rows: as_usize(field(grid, "rows")),
        },
    }
}

fn parse_session_input(v: &Value) -> SessionInput {
    let (tag, payload) = tagged(v);
    match tag {
        "OpenTab" => SessionInput::OpenTab(parse_session_mode(payload)),
        "SetMode" => SessionInput::SetMode(parse_session_mode(payload)),
        "ExecuteQuery" => SessionInput::ExecuteQuery,
        "ReceivePage" => SessionInput::ReceivePage {
            qid: QueryId(as_u64(field(payload, "qid"))),
            count: as_usize(field(payload, "count")),
            eof: as_bool(field(payload, "eof")),
        },
        "RequestFetchNext" => SessionInput::RequestFetchNext,
        "RequestCancel" => SessionInput::RequestCancel,
        "ReceiveCancelled" => SessionInput::ReceiveCancelled(QueryId(as_u64(payload))),
        "ReceiveError" => SessionInput::ReceiveError(QueryId(as_u64(payload))),
        "BeginTx" => SessionInput::BeginTx,
        "CommitTx" => SessionInput::CommitTx,
        "RollbackTx" => SessionInput::RollbackTx,
        "RequestCloseTab" => SessionInput::RequestCloseTab,
        "ConfirmCloseCommit" => SessionInput::ConfirmCloseCommit,
        "ConfirmCloseRollback" => SessionInput::ConfirmCloseRollback,
        "CancelClosePrompt" => SessionInput::CancelClosePrompt,
        "ConnectionLost" => SessionInput::ConnectionLost,
        "Reconnect" => SessionInput::Reconnect,
        other => panic!("unknown Q1 SessionInput tag: {other}"),
    }
}

fn parse_session_effect(v: &Value) -> SessionEffect {
    let (tag, payload) = tagged(v);
    match tag {
        "OpenSession" => SessionEffect::OpenSession,
        "CloseSession" => SessionEffect::CloseSession,
        "StartQuery" => SessionEffect::StartQuery {
            qid: QueryId(as_u64(field(payload, "qid"))),
            in_tx: as_bool(field(payload, "inTx")),
        },
        "FetchNext" => SessionEffect::FetchNext(QueryId(as_u64(payload))),
        "SendCancel" => SessionEffect::SendCancel(QueryId(as_u64(payload))),
        "ReleasePortal" => SessionEffect::ReleasePortal(QueryId(as_u64(payload))),
        "AppendRows" => SessionEffect::AppendRows {
            qid: QueryId(as_u64(field(payload, "qid"))),
            count: as_usize(field(payload, "count")),
        },
        "TxBegin" => SessionEffect::TxBegin,
        "TxCommit" => SessionEffect::TxCommit,
        "TxRollback" => SessionEffect::TxRollback,
        "QueryFinished" => SessionEffect::QueryFinished(QueryId(as_u64(payload))),
        "QueryCancelled" => SessionEffect::QueryCancelled(QueryId(as_u64(payload))),
        "QueryFailed" => SessionEffect::QueryFailed(QueryId(as_u64(payload))),
        "ShowClosePrompt" => SessionEffect::ShowClosePrompt,
        "HideClosePrompt" => SessionEffect::HideClosePrompt,
        "TabClosed" => SessionEffect::TabClosed,
        "NotifyConnectionLost" => SessionEffect::NotifyConnectionLost {
            tx_lost: as_bool(payload),
        },
        other => panic!("unknown Q1 SessionEffect tag: {other}"),
    }
}

/// Replay a Q1 (`session_*.itf.json`) trace from `SessionCore::closed()` through every state.
pub fn replay_session_trace(path: &Path) -> usize {
    let states = load_states(path);
    assert!(
        !states.is_empty(),
        "{}: trace has no states",
        path.display()
    );

    let mut current = SessionCore::closed();
    for (idx, st) in states.iter().enumerate() {
        let input = parse_session_input(field(st, "lastInput"));
        let expected_state = parse_session_core(st);
        let expected_effects: Vec<SessionEffect> = field(st, "lastEffects")
            .as_array()
            .expect("lastEffects array")
            .iter()
            .map(parse_session_effect)
            .collect();

        let (actual_state, actual_effects) = session::step(&current, input);
        assert_eq!(
            actual_state,
            expected_state,
            "Q1 state mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        assert_eq!(
            actual_effects,
            expected_effects,
            "Q1 effects mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        current = actual_state;
    }
    states.len()
}

// =============================================================================
// Q2 — edit_queue.qnt -> db_core::edit_queue
// =============================================================================

fn parse_row(v: &Value) -> Row {
    let mut row = BTreeMap::new();
    for pair in map_entries(v) {
        let arr = pair.as_array().expect("row map pair");
        row.insert(as_str(&arr[0]).to_owned(), as_i64(&arr[1]));
    }
    row
}

fn parse_rows(v: &Value) -> Rows {
    let mut rows = BTreeMap::new();
    for pair in map_entries(v) {
        let arr = pair.as_array().expect("rows map pair");
        rows.insert(as_i64(&arr[0]), parse_row(&arr[1]));
    }
    rows
}

fn parse_grid_edit_state(v: &Value) -> GridEditState {
    match tagged(v).0 {
        "Clean" => GridEditState::Clean,
        "Dirty" => GridEditState::Dirty,
        "Reviewing" => GridEditState::Reviewing,
        "Committing" => GridEditState::Committing,
        "Failed" => GridEditState::Failed,
        other => panic!("unknown GridEditState tag: {other}"),
    }
}

fn parse_row_edit(v: &Value) -> RowEdit {
    let (tag, payload) = tagged(v);
    match tag {
        "Update" => RowEdit::Update(parse_row(payload)),
        "Insert" => RowEdit::Insert(parse_row(payload)),
        "Delete" => RowEdit::Delete,
        other => panic!("unknown RowEdit tag: {other}"),
    }
}

fn parse_pending_edits(v: &Value) -> PendingEdits {
    let mut edits = BTreeMap::new();
    for pair in map_entries(v) {
        let arr = pair.as_array().expect("pendingEdits map pair");
        edits.insert(as_i64(&arr[0]), parse_row_edit(&arr[1]));
    }
    edits
}

fn parse_sql_stmt(v: &Value) -> SqlStmt {
    let (tag, payload) = tagged(v);
    match tag {
        "SqlUpdate" => SqlStmt::Update {
            row: as_i64(field(payload, "row")),
            set: parse_row(field(payload, "set")),
        },
        "SqlInsert" => SqlStmt::Insert {
            row: as_i64(field(payload, "row")),
            values: parse_row(field(payload, "values")),
        },
        "SqlDelete" => SqlStmt::Delete(as_i64(payload)),
        other => panic!("unknown SqlStmt tag: {other}"),
    }
}

fn parse_sql_batch(v: &Value) -> SqlBatch {
    let mut batch: BTreeMap<RowId, SqlStmt> = BTreeMap::new();
    for pair in map_entries(v) {
        let arr = pair.as_array().expect("sqlBatch map pair");
        batch.insert(as_i64(&arr[0]), parse_sql_stmt(&arr[1]));
    }
    batch
}

fn parse_opt_sql_batch(v: &Value) -> Option<SqlBatch> {
    let (tag, payload) = tagged(v);
    match tag {
        "Some" => Some(parse_sql_batch(payload)),
        "None" => None,
        other => panic!("unknown Option[SqlBatch] tag: {other}"),
    }
}

fn parse_commit_failure(v: &Value) -> CommitFailure {
    match tagged(v).0 {
        "PermissionDenied" => CommitFailure::PermissionDenied,
        "OtherError" => CommitFailure::OtherError,
        other => panic!("unknown CommitFailure tag: {other}"),
    }
}

fn parse_opt_commit_failure(v: &Value) -> Option<CommitFailure> {
    let (tag, payload) = tagged(v);
    match tag {
        "Some" => Some(parse_commit_failure(payload)),
        "None" => None,
        other => panic!("unknown Option[CommitFailure] tag: {other}"),
    }
}

fn parse_reject_reason(v: &Value) -> RejectReason {
    match tagged(v).0 {
        "DraftFrozen" => RejectReason::DraftFrozen,
        "NotPermitted" => RejectReason::NotPermitted,
        "RowNotFound" => RejectReason::RowNotFound,
        "RowExists" => RejectReason::RowExists,
        "NoSuchEdit" => RejectReason::NoSuchEdit,
        "InvalidTransition" => RejectReason::InvalidTransition,
        other => panic!("unknown RejectReason tag: {other}"),
    }
}

fn parse_edit_queue_state(st: &Value) -> EditQueueState {
    // Ignore ghost vars: prePhase, prePendingEdits, preServerRows.
    let grants = field(st, "grants");
    EditQueueState {
        edit_state: parse_grid_edit_state(field(st, "editState")),
        server_rows: parse_rows(field(st, "serverRows")),
        pending_edits: parse_pending_edits(field(st, "pendingEdits")),
        reviewed_sql_snapshot: parse_opt_sql_batch(field(st, "reviewedSqlSnapshot")),
        executed_sql: parse_opt_sql_batch(field(st, "executedSql")),
        grants: TableGrants {
            can_insert: as_bool(field(grants, "canInsert")),
            can_update: as_bool(field(grants, "canUpdate")),
            can_delete: as_bool(field(grants, "canDelete")),
        },
        last_failure: parse_opt_commit_failure(field(st, "lastFailure")),
    }
}

fn parse_edit_queue_input(v: &Value) -> Option<EditQueueInput> {
    let (tag, payload) = tagged(v);
    match tag {
        "NoInput" => None,
        "StageUpdate" => Some(EditQueueInput::StageUpdate {
            row: as_i64(field(payload, "row")),
            col: as_str(field(payload, "col")).to_owned(),
            value: as_i64(field(payload, "value")),
        }),
        "StageInsert" => Some(EditQueueInput::StageInsert {
            row: as_i64(field(payload, "row")),
            values: parse_row(field(payload, "values")),
        }),
        "StageDelete" => Some(EditQueueInput::StageDelete(as_i64(payload))),
        "DiscardSingleEdit" => Some(EditQueueInput::DiscardSingleEdit(as_i64(payload))),
        "OpenReview" => Some(EditQueueInput::OpenReview),
        "CloseReview" => Some(EditQueueInput::CloseReview),
        "ConfirmCommit" => Some(EditQueueInput::ConfirmCommit),
        "CommitSucceeded" => Some(EditQueueInput::CommitSucceeded),
        "CommitPermissionDenied" => Some(EditQueueInput::CommitPermissionDenied),
        "CommitOtherError" => Some(EditQueueInput::CommitOtherError),
        "RollbackLocal" => Some(EditQueueInput::RollbackLocal),
        other => panic!("unknown Q2 EditQueueInput tag: {other}"),
    }
}

fn parse_edit_queue_effect(v: &Value) -> EditQueueEffect {
    let (tag, payload) = tagged(v);
    match tag {
        "Rejected" => EditQueueEffect::Rejected(parse_reject_reason(payload)),
        "RefreshGrid" => EditQueueEffect::RefreshGrid,
        "OpenReviewModal" => EditQueueEffect::OpenReviewModal(parse_sql_batch(payload)),
        "CloseReviewModal" => EditQueueEffect::CloseReviewModal,
        "ExecuteBatch" => EditQueueEffect::ExecuteBatch(parse_sql_batch(payload)),
        "ShowCommitError" => EditQueueEffect::ShowCommitError(parse_commit_failure(payload)),
        other => panic!("unknown Q2 EditQueueEffect tag: {other}"),
    }
}

/// Replay a Q2 (`edit_queue_*.itf.json`) trace from `states[0]` through `states[n]`.
pub fn replay_edit_queue_trace(path: &Path) -> usize {
    let states = load_states(path);
    assert!(
        !states.is_empty(),
        "{}: trace has no states",
        path.display()
    );

    assert!(
        parse_edit_queue_input(field(&states[0], "lastInput")).is_none(),
        "Q2 {}: expected state[0].lastInput == NoInput",
        path.display()
    );
    assert!(
        field(&states[0], "lastEffects")
            .as_array()
            .expect("lastEffects array")
            .is_empty(),
        "Q2 {}: expected state[0].lastEffects to be empty",
        path.display()
    );

    let mut current = parse_edit_queue_state(&states[0]);
    for (idx, st) in states.iter().enumerate().skip(1) {
        let input = parse_edit_queue_input(field(st, "lastInput"))
            .unwrap_or_else(|| panic!("Q2 {} step {idx}: unexpected NoInput", path.display()));
        let expected_state = parse_edit_queue_state(st);
        let expected_effects: Vec<EditQueueEffect> = field(st, "lastEffects")
            .as_array()
            .expect("lastEffects array")
            .iter()
            .map(parse_edit_queue_effect)
            .collect();

        let (actual_state, actual_effects) = edit_queue::step(&current, input.clone());
        assert_eq!(
            actual_state,
            expected_state,
            "Q2 state mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        assert_eq!(
            actual_effects,
            expected_effects,
            "Q2 effects mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        current = actual_state;
    }
    states.len()
}

// =============================================================================
// Q3 — connection_tunnel.qnt -> db_core::connection
// =============================================================================

fn parse_profile_state(v: &Value) -> ProfileState {
    match tagged(v).0 {
        "Disconnected" => ProfileState::Disconnected,
        "ConnectingTunnel" => ProfileState::ConnectingTunnel,
        "AwaitingHostFingerprint" => ProfileState::AwaitingHostFingerprint,
        "Connected" => ProfileState::Connected,
        "Closing" => ProfileState::Closing,
        "Dropped" => ProfileState::Dropped,
        other => panic!("unknown ProfileState tag: {other}"),
    }
}

fn parse_transport_kind(v: &Value) -> TransportKind {
    match tagged(v).0 {
        "Direct" => TransportKind::Direct,
        "SshTunnel" => TransportKind::SshTunnel,
        other => panic!("unknown TransportKind tag: {other}"),
    }
}

fn parse_conn_owner(v: &Value) -> ConnOwner {
    let (tag, payload) = tagged(v);
    match tag {
        "MetadataConn" => ConnOwner::MetadataConn,
        "SessionConn" => ConnOwner::SessionConn(SessionId(as_u64(payload))),
        other => panic!("unknown ConnOwner tag: {other}"),
    }
}

fn parse_session_id_set(v: &Value) -> BTreeSet<SessionId> {
    set_entries(v)
        .iter()
        .map(|x| SessionId(as_u64(x)))
        .collect()
}

fn parse_profile_core(st: &Value) -> ProfileCore {
    // Ignore ghost var: prevActiveSessionCount.
    ProfileCore {
        profile_state: parse_profile_state(field(st, "profileState")),
        transport_kind: parse_transport_kind(field(st, "transportKind")),
        host_fingerprint_verified: as_bool(field(st, "hostFingerprintVerified")),
        tunnel_count: as_usize(field(st, "tunnelCount")),
        metadata_conn_open: as_bool(field(st, "metadataConnOpen")),
        active_session_ids: parse_session_id_set(field(st, "activeSessionIds")),
        reported_active_count: as_usize(field(st, "reportedActiveCount")),
        app_started: as_bool(field(st, "appStarted")),
        pinned_fingerprint: Fingerprint(as_u64(field(st, "pinnedFingerprint"))),
        pending_fingerprint: Fingerprint(as_u64(field(st, "pendingFingerprint"))),
    }
}

fn parse_profile_input(v: &Value) -> Option<ProfileInput> {
    let (tag, payload) = tagged(v);
    match tag {
        "NoInput" => None,
        "AppStart" => Some(ProfileInput::AppStart),
        "ConnectProfile" => Some(ProfileInput::ConnectProfile(parse_transport_kind(payload))),
        "ReceiveHostKey" => Some(ProfileInput::ReceiveHostKey(Fingerprint(as_u64(payload)))),
        "AcceptHostKey" => Some(ProfileInput::AcceptHostKey),
        "RejectHostKey" => Some(ProfileInput::RejectHostKey),
        "TunnelEstablished" => Some(ProfileInput::TunnelEstablished),
        "OpenMetadataConn" => Some(ProfileInput::OpenMetadataConn),
        "OpenTabSession" => Some(ProfileInput::OpenTabSession(SessionId(as_u64(payload)))),
        "CloseTabSession" => Some(ProfileInput::CloseTabSession(SessionId(as_u64(payload)))),
        "RequestDisconnectProfile" => Some(ProfileInput::RequestDisconnectProfile),
        "TunnelNetworkDrop" => Some(ProfileInput::TunnelNetworkDrop),
        "TeardownComplete" => Some(ProfileInput::TeardownComplete),
        other => panic!("unknown Q3 ProfileInput tag: {other}"),
    }
}

fn parse_profile_effect(v: &Value) -> ProfileEffect {
    let (tag, payload) = tagged(v);
    match tag {
        "StartSshHandshake" => ProfileEffect::StartSshHandshake,
        "PromptHostFingerprint" => {
            ProfileEffect::PromptHostFingerprint(Fingerprint(as_u64(payload)))
        }
        "PinHostKey" => ProfileEffect::PinHostKey(Fingerprint(as_u64(payload))),
        "ConfirmHostKey" => ProfileEffect::ConfirmHostKey,
        "AbortSshHandshake" => ProfileEffect::AbortSshHandshake,
        "NotifyHostKeyMismatch" => {
            ProfileEffect::NotifyHostKeyMismatch(Fingerprint(as_u64(payload)))
        }
        "OpenDbConnection" => ProfileEffect::OpenDbConnection(parse_conn_owner(payload)),
        "CloseDbConnection" => ProfileEffect::CloseDbConnection(parse_conn_owner(payload)),
        "RejectDisconnect" => ProfileEffect::RejectDisconnect(as_usize(payload)),
        "CloseSshTunnel" => ProfileEffect::CloseSshTunnel,
        "NotifyProfileDropped" => {
            ProfileEffect::NotifyProfileDropped(parse_session_id_set(payload))
        }
        "ReportActiveCount" => ProfileEffect::ReportActiveCount(as_usize(payload)),
        other => panic!("unknown Q3 ProfileEffect tag: {other}"),
    }
}

/// Replay a Q3 (`connection_tunnel_*.itf.json`) trace from `states[0]` through `states[n]`.
pub fn replay_connection_trace(path: &Path) -> usize {
    let states = load_states(path);
    assert!(
        !states.is_empty(),
        "{}: trace has no states",
        path.display()
    );

    assert!(
        parse_profile_input(field(&states[0], "lastInput")).is_none(),
        "Q3 {}: expected state[0].lastInput == NoInput",
        path.display()
    );
    assert!(
        field(&states[0], "lastEffects")
            .as_array()
            .expect("lastEffects array")
            .is_empty(),
        "Q3 {}: expected state[0].lastEffects to be empty",
        path.display()
    );

    let mut current = parse_profile_core(&states[0]);
    assert_eq!(
        current,
        ProfileCore::initial(),
        "Q3 {}: state[0] did not match ProfileCore::initial()",
        path.display()
    );

    for (idx, st) in states.iter().enumerate().skip(1) {
        let input = parse_profile_input(field(st, "lastInput"))
            .unwrap_or_else(|| panic!("Q3 {} step {idx}: unexpected NoInput", path.display()));
        let expected_state = parse_profile_core(st);
        let expected_effects: Vec<ProfileEffect> = field(st, "lastEffects")
            .as_array()
            .expect("lastEffects array")
            .iter()
            .map(parse_profile_effect)
            .collect();

        let (actual_state, actual_effects) = connection::step(&current, input);
        assert_eq!(
            actual_state,
            expected_state,
            "Q3 state mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        assert_eq!(
            actual_effects,
            expected_effects,
            "Q3 effects mismatch in {} at step {idx} on input {input:?}\n  pre-state: {current:?}",
            path.display()
        );
        current = actual_state;
    }
    states.len()
}

/// Dispatch replay by trace filename prefix (`session_`, `edit_queue_`, `connection_tunnel_`).
pub fn replay_trace_auto(path: &Path) -> usize {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| panic!("invalid trace filename: {}", path.display()));
    if name.starts_with("session_") {
        replay_session_trace(path)
    } else if name.starts_with("edit_queue_") {
        replay_edit_queue_trace(path)
    } else if name.starts_with("connection_tunnel_") {
        replay_connection_trace(path)
    } else {
        panic!("unrecognized trace prefix for {name}");
    }
}
