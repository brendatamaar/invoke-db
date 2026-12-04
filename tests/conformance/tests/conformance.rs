use std::fs;
use std::path::{Path, PathBuf};

use conformance::{
    replay_connection_trace, replay_edit_queue_trace, replay_session_trace, replay_trace_auto,
};

fn traces_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../specs/traces")
}

fn trace_path(name: &str) -> PathBuf {
    traces_dir().join(name)
}

// =============================================================================
// Q1 — Session & Tab Lifecycle (4 traces)
// =============================================================================

#[test]
fn q1_session_happy_stream() {
    assert_eq!(
        replay_session_trace(&trace_path("session_happy_stream.itf.json")),
        7
    );
}

#[test]
fn q1_session_cancel_eof_race() {
    assert_eq!(
        replay_session_trace(&trace_path("session_cancel_eof_race.itf.json")),
        17
    );
}

#[test]
fn q1_session_close_tab_open_tx() {
    assert_eq!(
        replay_session_trace(&trace_path("session_close_tab_open_tx.itf.json")),
        19
    );
}

#[test]
fn q1_session_stale_and_disconnect() {
    assert_eq!(
        replay_session_trace(&trace_path("session_stale_and_disconnect.itf.json")),
        20
    );
}

// =============================================================================
// Q2 — Grid Edit Queue & Review SQL (8 traces)
// =============================================================================

#[test]
fn q2_edit_queue_commit_happy() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_commit_happy.itf.json")),
        9
    );
}

#[test]
fn q2_edit_queue_rollback_local() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_rollback_local.itf.json")),
        9
    );
}

#[test]
fn q2_edit_queue_rls_permission_denied() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_rls_permission_denied.itf.json")),
        10
    );
}

#[test]
fn q2_edit_queue_other_error_discard_retry() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_other_error_discard_retry.itf.json")),
        10
    );
}

#[test]
fn q2_edit_queue_grant_denied() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_grant_denied.itf.json")),
        5
    );
}

#[test]
fn q2_edit_queue_partial_grant_row_checks() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_partial_grant_row_checks.itf.json")),
        10
    );
}

#[test]
fn q2_edit_queue_edit_draft_insert() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_edit_draft_insert.itf.json")),
        6
    );
}

#[test]
fn q2_edit_queue_stale_server_response() {
    assert_eq!(
        replay_edit_queue_trace(&trace_path("edit_queue_stale_server_response.itf.json")),
        8
    );
}

// =============================================================================
// Q3 — Connection Profile, Metadata & Shared SSH Tunnel (7 traces)
// =============================================================================

#[test]
fn q3_connection_tunnel_direct_profile() {
    assert_eq!(
        replay_connection_trace(&trace_path("connection_tunnel_direct_profile.itf.json")),
        8
    );
}

#[test]
fn q3_connection_tunnel_ssh_shared_tunnel_guard() {
    assert_eq!(
        replay_connection_trace(&trace_path(
            "connection_tunnel_ssh_shared_tunnel_guard.itf.json"
        )),
        15
    );
}

#[test]
fn q3_connection_tunnel_host_fingerprint_reject() {
    assert_eq!(
        replay_connection_trace(&trace_path(
            "connection_tunnel_host_fingerprint_reject.itf.json"
        )),
        6
    );
}

#[test]
fn q3_connection_tunnel_no_bypass() {
    assert_eq!(
        replay_connection_trace(&trace_path("connection_tunnel_no_bypass.itf.json")),
        6
    );
}

#[test]
fn q3_connection_tunnel_drop_and_pinned_host() {
    assert_eq!(
        replay_connection_trace(&trace_path(
            "connection_tunnel_drop_and_pinned_host.itf.json"
        )),
        16
    );
}

#[test]
fn q3_connection_tunnel_single_tunnel() {
    assert_eq!(
        replay_connection_trace(&trace_path("connection_tunnel_single_tunnel.itf.json")),
        5
    );
}

#[test]
fn q3_connection_tunnel_no_connect_before_boot() {
    assert_eq!(
        replay_connection_trace(&trace_path(
            "connection_tunnel_no_connect_before_boot.itf.json"
        )),
        2
    );
}

// =============================================================================
// Meta-test: verify every single *.itf.json in specs/traces/ (all 19) replays
// =============================================================================

#[test]
fn all_19_specs_traces_are_discovered_and_replay_cleanly() {
    let dir = traces_dir();
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed to list {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".itf.json"))
        })
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        19,
        "expected exactly 19 ITF trace files in {}",
        dir.display()
    );
    let total_states: usize = files.iter().map(|p| replay_trace_auto(p)).sum();
    assert!(
        total_states >= 180,
        "unexpectedly small total states: {total_states}"
    );
}
