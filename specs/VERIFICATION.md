# Invoke DB — Formal Verification Report (Tahap V)

Dec 4, 2026 · Referensi: [PRD.md](../docs/PRD.md) · [PLAN.md](../docs/PLAN.md) · [PHASES.md](../docs/PHASES.md) · [spike-data-path.md](../docs/spike-data-path.md)

Seluruh spesifikasi formal **Quint (`Q1`–`Q3`)** dan bukti matematis **Bend 2 (`B1`–`B4`)** untuk cakupan **MVP + v1** telah selesai diverifikasi secara independen dengan **0 error, 0 violation, 0 hole/axiom**, dan **19 ITF JSON traces** siap diputar ulang oleh Rust conformance runner (`tests/conformance/`) mulai Phase 0.

---

## 1. Versi Exact Toolchain

| Tool | Versi Exact | Path di VPS | Catatan |
| --- | --- | --- | --- |
| **Quint** | `0.25.1` | `/home/brendatama/.local/node22/bin/quint` | `typecheck`, `test`, `run` (10.000 samples), `verify` |
| **Apalache** | `0.47.2` (`build: def5e8e`) | `/home/brendatama/.quint/apalache-dist-0.47.2/apalache/bin/apalache-mc` | SMT bounded model checker via `quint verify` (`search.invariant.mode: "after"`) |
| **Bend** | `bend 2.0.40` | `/home/brendatama/.bend/bin/bend` | Dependently-typed theorem prover (`--check-only` & `--verdict` proven kernel) |

---

## 2. Status Verifikasi (`Q1`–`Q3` Quint & `B1`–`B4` Bend)

### A. Model Quint (`specs/quint/`)

| Spec | File | Invariant | `typecheck` | `test` (Witness) | `run` (`10.000` samples, depth 20) | `verify` (Apalache SMT) | Status |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Q1** | [session.qnt](quint/session.qnt) | `InvExactOnceTerminal` | PASS | 5/5 passing (`214 ms`) | PASS (`0` violation, `47.8 s`, seed `0xa7c9c0faeba75`) | PASS (`max-steps=2`, 14 VCs, `71.1 s`, `NoError`) | **PASS** |
| **Q1** | [session.qnt](quint/session.qnt) | `InvStaleIgnored` | PASS | 5/5 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q1** | [session.qnt](quint/session.qnt) | `InvSingleFetchInFlight` | PASS | 5/5 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q1** | [session.qnt](quint/session.qnt) | `InvNoCloseWithOpenTx` | PASS | 5/5 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q1** | [session.qnt](quint/session.qnt) | `InvCancelAlwaysSettles` | PASS | 5/5 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q1** | [session.qnt](quint/session.qnt) | `InvLazySessionOpen` | PASS | 5/5 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q2** | [edit_queue.qnt](quint/edit_queue.qnt) | `InvReviewedEqualsExecuted` | PASS | 8/8 passing (`219 ms`) | PASS (`0` violation, `44.5 s`, seed `0x1b61d882c5f647`) | PASS (`max-steps=3`, 14 VCs, `134.0 s`, `NoError`) | **PASS** |
| **Q2** | [edit_queue.qnt](quint/edit_queue.qnt) | `InvFrozenDuringReviewAndCommit` | PASS | 8/8 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q2** | [edit_queue.qnt](quint/edit_queue.qnt) | `InvRollbackRestoresServerState` | PASS | 8/8 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q2** | [edit_queue.qnt](quint/edit_queue.qnt) | `InvGrantEnforcement` | PASS | 8/8 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q2** | [edit_queue.qnt](quint/edit_queue.qnt) | `InvRlsFailurePreservesDraft` | PASS | 8/8 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q3** | [connection_tunnel.qnt](quint/connection_tunnel.qnt) | `InvNoAutoConnectOnStartup` | PASS | 7/7 passing (`151 ms`) | PASS (`0` violation, `40.7 s`, seed `0x6907c0edf81db`) | PASS (`max-steps=3`, 15 VCs, `75.8 s`, `NoError`) | **PASS** |
| **Q3** | [connection_tunnel.qnt](quint/connection_tunnel.qnt) | `InvNoCloseTunnelWithActiveSessions` | PASS | 7/7 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q3** | [connection_tunnel.qnt](quint/connection_tunnel.qnt) | `InvSingleSharedTunnelPerProfile` | PASS | 7/7 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q3** | [connection_tunnel.qnt](quint/connection_tunnel.qnt) | `InvMandatoryHostVerification` | PASS | 7/7 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |
| **Q3** | [connection_tunnel.qnt](quint/connection_tunnel.qnt) | `InvActiveCountAccurate` | PASS | 7/7 passing | PASS (`0` violation) | PASS (`NoError`) | **PASS** |

> **Catatan Apalache pada VPS 2-core (3.6 GiB RAM):** `quint verify` dijalankan secara serial (satu spec per waktu) dengan `--apalache-config` berisi `{"checker":{"tuning":{"search.invariant.mode":"after"}}}`. Bounded depth yang lulus dengan exit code 0 adalah `--max-steps=3` (Q2, Q3) dan `--max-steps=2` (Q1); untuk eksplorasi trace panjang (depth 20), ketiga spec diverifikasi dengan 10.000 random samples (0 violation) + 20 deterministic witness tests.

### B. Law / Proof Bend 2 (`specs/bend/`)

| Spec | File | Teorema Utama yang Dibuktikan | `--check-only` | `--verdict` (Proven Kernel) | Hole / Axiom | Status |
| --- | --- | --- | --- | --- | --- | --- |
| **B1** | [lexer_incremental.bend](bend/lexer_incremental.bend) | `st_eq_sound`, `scan_ok`, `relex_lines_correct`, **`relex_correct`** (`flatten(relex_from(k, ...)) == lex_full(...)`), **`relex_edit_correct`** (multi-line insert/delete/replace) | `ALL PROOFS CHECK` | `ALL PROOFS CHECK` | `0` | **PASS** |
| **B2** | [statement_safety.bend](bend/statement_safety.bend) | `split_count`, `split_string_no_split`, `split_comment_no_split`, `split_dollar_no_split`, `split_lossless`, `split_semicolon_free`, `where_complete`, `where_sound`, `where_ignores_string`, `where_ignores_comment`, `where_ignores_dollar`, `where_ignores_nested`, `subquery_where_ignored`, `guard_flags_missing_where`, `guard_sound`, `guard_no_false_alarm` | `ALL PROOFS CHECK` | `ALL PROOFS CHECK` | `0` | **PASS** |
| **B3** | [quote_identifier.bend](bend/quote_identifier.bend) | `lex_body_escape`, `roundtrip_style`, **`quote_ident_roundtrip`** (`∀ d, name. is_valid_ident(name) → lex_quoted_ident(d, quote_ident(d, name)) == Ok{name, []}`) | `ALL PROOFS CHECK` | `ALL PROOFS CHECK` | `0` | **PASS** |
| **B4** | [param_mapping.bend](bend/param_mapping.bend) | **`count_preserved`**, **`order_preserved`**, **`positions_preserved`**, **`binding_roundtrip`**, `rewrite_pointwise`, `pgcast_preserved`, `stringlit_preserved`, `comment_preserved`, `non_param_verbatim`, `non_param_not_bound` | `ALL PROOFS CHECK` | `ALL PROOFS CHECK` | `0` | **PASS** |

### C. Command Reproduksi Lengkap

```bash
# --- Quint Q1 ---
quint typecheck specs/quint/session.qnt
quint test specs/quint/session.qnt
quint run specs/quint/session.qnt --max-samples=10000 \
  --invariants InvExactOnceTerminal InvStaleIgnored InvSingleFetchInFlight \
               InvNoCloseWithOpenTx InvCancelAlwaysSettles InvLazySessionOpen

# --- Quint Q2 ---
quint typecheck specs/quint/edit_queue.qnt
quint test specs/quint/edit_queue.qnt
quint run specs/quint/edit_queue.qnt --max-samples=10000 \
  --invariants InvReviewedEqualsExecuted InvFrozenDuringReviewAndCommit \
               InvRollbackRestoresServerState InvGrantEnforcement InvRlsFailurePreservesDraft

# --- Quint Q3 ---
quint typecheck specs/quint/connection_tunnel.qnt
quint test specs/quint/connection_tunnel.qnt
quint run specs/quint/connection_tunnel.qnt --max-samples=10000 \
  --invariants InvNoAutoConnectOnStartup InvNoCloseTunnelWithActiveSessions \
               InvSingleSharedTunnelPerProfile InvMandatoryHostVerification InvActiveCountAccurate

# --- Apalache SMT Bounded Model Checking (jalankan serial) ---
printf '{"checker":{"tuning":{"search.invariant.mode":"after"}}}\n' > /tmp/apalache_after.json
quint verify specs/quint/connection_tunnel.qnt --max-steps=3 --apalache-config=/tmp/apalache_after.json \
  --invariants InvNoAutoConnectOnStartup InvNoCloseTunnelWithActiveSessions \
               InvSingleSharedTunnelPerProfile InvMandatoryHostVerification InvActiveCountAccurate
quint verify specs/quint/edit_queue.qnt --max-steps=3 --apalache-config=/tmp/apalache_after.json \
  --invariants InvReviewedEqualsExecuted InvFrozenDuringReviewAndCommit \
               InvRollbackRestoresServerState InvGrantEnforcement InvRlsFailurePreservesDraft
quint verify specs/quint/session.qnt --max-steps=2 --apalache-config=/tmp/apalache_after.json \
  --invariants InvExactOnceTerminal InvStaleIgnored InvSingleFetchInFlight \
               InvNoCloseWithOpenTx InvCancelAlwaysSettles InvLazySessionOpen

# --- Bend 2 (B1–B4, proven kernel) ---
bend specs/bend/lexer_incremental.bend --check-only && bend specs/bend/lexer_incremental.bend --verdict
bend specs/bend/statement_safety.bend  --check-only && bend specs/bend/statement_safety.bend  --verdict
bend specs/bend/quote_identifier.bend  --check-only && bend specs/bend/quote_identifier.bend  --verdict
bend specs/bend/param_mapping.bend     --check-only && bend specs/bend/param_mapping.bend     --verdict
```

---

## 3. Daftar Trace ITF (`specs/traces/`)

Seluruh **19 file ITF JSON** telah divalidasi (valid JSON, non-empty, memuat `lastInput` dan `lastEffects` untuk setiap transisi).

**Aturan Replay Conformance Runner (`tests/conformance/`):**
Untuk setiap trace dengan states `s[0..=n]`:
```rust
let mut state = initial_state_from(&trace.states[0]);
for k in 1..=n {
    let (next, effects) = step(state, trace.states[k].last_input);
    assert_eq!(next, core_state_from(&trace.states[k]));
    assert_eq!(effects, trace.states[k].last_effects);
    state = next;
}
```
Variabel ghost (khusus pengecekan invariant) diabaikan oleh Rust runner:
- **Q1:** `prev`, `terminalEventsEmitted`, `executedSinceOpen`, `inFlight`
- **Q2:** `prePhase`, `prePendingEdits`, `preServerRows`
- **Q3:** `prevActiveSessionCount`

| Model | File Trace | States | Skenario yang Dicakup |
| --- | --- | --- | --- |
| **Q1** | [session_happy_stream.itf.json](traces/session_happy_stream.itf.json) | 7 | `openTab` (lazy connect = false) → `executeQuery` → `receivePage` → `requestFetchNext` → `receivePage(eof=true)` → `requestCloseTab` |
| **Q1** | [session_cancel_eof_race.itf.json](traces/session_cancel_eof_race.itf.json) | 17 | `requestCancel` berbalapan dengan `receivePage(eof=true)` & duplicate `QueryCancelled` (menutup bug spike, `terminalEventsEmitted <= 1`) |
| **Q1** | [session_close_tab_open_tx.itf.json](traces/session_close_tab_open_tx.itf.json) | 19 | `beginTx` → `requestCloseTab` → `ClosePromptPending` → `cancelClosePrompt` → `requestCloseTab` → `confirmCloseRollback` / `confirmCloseCommit` → `Closed` |
| **Q1** | [session_stale_and_disconnect.itf.json](traces/session_stale_and_disconnect.itf.json) | 20 | Burst event stale (`qid != activeQueryId`) diabaikan + `connectionLost` saat `Cancelling`/`InTransaction` + `reconnect` |
| **Q2** | [edit_queue_commit_happy.itf.json](traces/edit_queue_commit_happy.itf.json) | 9 | `stageUpdate`/`stageInsert`/`stageDelete` → `openReview` → `confirmCommit` → `commitSucceeded` (`serverRows` terbarui, kembali `Clean`) |
| **Q2** | [edit_queue_rollback_local.itf.json](traces/edit_queue_rollback_local.itf.json) | 9 | Stage edit → `openReview` → `closeReview` → `rollbackLocal` (draft kosong, grid identik `serverRows`) |
| **Q2** | [edit_queue_rls_permission_denied.itf.json](traces/edit_queue_rls_permission_denied.itf.json) | 10 | Commit ditolak server (`commitPermissionDenied` / RLS/trigger) → `Failed`, `serverRows` utuh, `pendingEdits` terjaga → recovery/rollback |
| **Q2** | [edit_queue_other_error_discard_retry.itf.json](traces/edit_queue_other_error_discard_retry.itf.json) | 10 | `commitOtherError` → `Failed` → `discardSingleEdit` → `openReview` → retry commit berhasil |
| **Q2** | [edit_queue_grant_denied.itf.json](traces/edit_queue_grant_denied.itf.json) | 5 | Penolakan mutasi (`Rejected(NotPermitted)`) saat `canInsert`/`canUpdate`/`canDelete == false` |
| **Q2** | [edit_queue_partial_grant_row_checks.itf.json](traces/edit_queue_partial_grant_row_checks.itf.json) | 10 | Grant parsial + validasi `RowNotFound`, `RowExists`, `NoSuchEdit` + prioritas rejection `DraftFrozen > NotPermitted > row checks` |
| **Q2** | [edit_queue_edit_draft_insert.itf.json](traces/edit_queue_edit_draft_insert.itf.json) | 6 | Coalescing edit atas baris hasil `stageInsert` yang belum di-commit & normalisasi no-op edit |
| **Q2** | [edit_queue_stale_server_response.itf.json](traces/edit_queue_stale_server_response.itf.json) | 8 | Event `CommitSucceeded`/`CommitPermissionDenied`/`CommitOtherError` di luar state `Committing` ditolak (`InvalidTransition`) |
| **Q3** | [connection_tunnel_direct_profile.itf.json](traces/connection_tunnel_direct_profile.itf.json) | 8 | `AppStart` → `ConnectProfile(Direct)` → `OpenMetadataConn` → `OpenTabSession` → `CloseTabSession` → `RequestDisconnectProfile` → `TeardownComplete` |
| **Q3** | [connection_tunnel_ssh_shared_tunnel_guard.itf.json](traces/connection_tunnel_ssh_shared_tunnel_guard.itf.json) | 15 | SSH handshake → host fingerprint accept → 1 shared tunnel → metadata + 2 sesi tab → `RequestDisconnectProfile` ditolak (`RejectDisconnect(2)`) → tutup semua sesi → disconnect berhasil |
| **Q3** | [connection_tunnel_host_fingerprint_reject.itf.json](traces/connection_tunnel_host_fingerprint_reject.itf.json) | 6 | `ConnectProfile(SshTunnel)` → `ReceiveHostKey` → `RejectHostKey` → `AbortSshHandshake`, kembali `Disconnected` (`tunnelCount == 0`) |
| **Q3** | [connection_tunnel_no_bypass.itf.json](traces/connection_tunnel_no_bypass.itf.json) | 6 | `TunnelEstablished` sebelum `AcceptHostKey` diabaikan — tidak ada jalur bypass verifikasi host |
| **Q3** | [connection_tunnel_drop_and_pinned_host.itf.json](traces/connection_tunnel_drop_and_pinned_host.itf.json) | 16 | `TunnelNetworkDrop` saat sesi aktif (`NotifyProfileDropped`) + reconnect dengan pinned fingerprint match vs mismatch (`NotifyHostKeyMismatch`) |
| **Q3** | [connection_tunnel_single_tunnel.itf.json](traces/connection_tunnel_single_tunnel.itf.json) | 5 | Percobaan `ConnectProfile` ganda saat tunnel aktif tidak pernah membuat `tunnelCount > 1` |
| **Q3** | [connection_tunnel_no_connect_before_boot.itf.json](traces/connection_tunnel_no_connect_before_boot.itf.json) | 2 | State awal sebelum `AppStart`: `Disconnected`, `tunnelCount == 0`, `metadataConnOpen == false`, `activeSessionIds == {}` |

---

## 4. Pemetaan Kontrak 1-to-1 ke Rust

### A. Quint (`Q1`–`Q3`) → Sans-I/O `crates/db-core`

Semua tiga state machine di `crates/db-core` berbentuk fungsi murni total:
`pub fn step(state: &State, input: Input) -> (State, Vec<Effect>)`

#### Q1 — `crates/db-core/src/session.rs` (`specs/quint/session.qnt`)

| Quint (`session.qnt`) | Rust (`db_core::session`) |
| --- | --- |
| `SessionMode` (`AutoCommit \| ManualCommit`) | `enum SessionMode { AutoCommit, ManualCommit }` |
| `TabState` (`Open \| ClosePromptPending \| Closed`) | `enum TabState { Open, ClosePromptPending, Closed }` |
| `SessionState` (`Idle \| Executing(qid) \| StreamingReadOnly{qid, loaded, fetchInFlight, eof} \| InTransaction{hasActiveQuery, qid, streaming, loaded, fetchInFlight, eof} \| Cancelling{qid, returnToTx} \| Disconnected`) | `enum SessionState { Idle, Executing { qid }, StreamingReadOnly { qid, loaded, fetch_in_flight, eof }, InTransaction { active: Option<TxQuery> }, Cancelling { qid, return_to_tx }, Disconnected }` |
| `CoreState` (`{ tab, mode, session, sessionConnected, nextQid, grid: { qid, rows } }`) | `struct SessionCore { tab, mode, session, session_connected, next_qid, grid }` |
| `Input` (`OpenTab(mode) \| SetMode(mode) \| ExecuteQuery \| ReceivePage{qid, count, eof} \| RequestFetchNext \| RequestCancel \| ReceiveCancelled(qid) \| ReceiveError(qid) \| BeginTx \| CommitTx \| RollbackTx \| RequestCloseTab \| ConfirmCloseCommit \| ConfirmCloseRollback \| CancelClosePrompt \| ConnectionLost \| Reconnect`) | `enum SessionInput { OpenTab(SessionMode), SetMode(SessionMode), ExecuteQuery, ReceivePage { qid, count, eof }, RequestFetchNext, RequestCancel, ReceiveCancelled(QueryId), ReceiveError(QueryId), BeginTx, CommitTx, RollbackTx, RequestCloseTab, ConfirmCloseCommit, ConfirmCloseRollback, CancelClosePrompt, ConnectionLost, Reconnect }` |
| `Effect` (`OpenSession \| CloseSession \| StartQuery{qid, inTx} \| FetchNext(qid) \| SendCancel(qid) \| ReleasePortal(qid) \| AppendRows{qid, count} \| TxBegin \| TxCommit \| TxRollback \| QueryFinished(qid) \| QueryCancelled(qid) \| QueryFailed(qid) \| ShowClosePrompt \| HideClosePrompt \| TabClosed \| NotifyConnectionLost(txLost)`) | `enum SessionEffect { OpenSession, CloseSession, StartQuery { qid, in_tx }, FetchNext(QueryId), SendCancel(QueryId), ReleasePortal(QueryId), AppendRows { qid, count }, TxBegin, TxCommit, TxRollback, QueryFinished(QueryId), QueryCancelled(QueryId), QueryFailed(QueryId), ShowClosePrompt, HideClosePrompt, TabClosed, NotifyConnectionLost { tx_lost: bool } }` |
| `coreStep(s, inp)` | `pub fn step(state: &SessionCore, input: SessionInput) -> (SessionCore, Vec<SessionEffect>)` |

**Catatan kontrak kritis Q1 untuk Rust:**
- Terminal event (`QueryFinished`, `QueryCancelled`, `QueryFailed`) maksimal dan tepat sekali per `QueryId`. Jika EOF datang lebih dulu saat `Cancelling`, emit `QueryFinished` (bukan `QueryCancelled`) dan abaikan `ReceiveCancelled` yang menyusul.
- `eof == true` langsung mengakhiri query & merilis portal (`ReleasePortal`).
- Query aktif di dalam `InTransaction` memblokir `CommitTx` / `ConfirmCloseCommit`, tetapi `RollbackTx` / `ConfirmCloseRollback` tetap diizinkan.

#### Q2 — `crates/db-core/src/edit_queue.rs` (`specs/quint/edit_queue.qnt`)

| Quint (`edit_queue.qnt`) | Rust (`db_core::edit_queue`) |
| --- | --- |
| `GridEditState` (`Clean \| Dirty \| Reviewing \| Committing \| Failed`) | `enum GridEditState { Clean, Dirty, Reviewing, Committing, Failed }` |
| `RowEdit` (`Update(Row) \| Insert(Row) \| Delete`) | `enum RowEdit { Update(BTreeMap<Col, Value>), Insert(BTreeMap<Col, Value>), Delete }` |
| `SqlStmt` / `SqlBatch` (`RowId -> SqlStmt`) | `enum SqlStmt { Update { row, set }, Insert { row, values }, Delete(RowId) }` & `type SqlBatch = BTreeMap<RowId, SqlStmt>` (urutan deterministik by `RowId`) |
| `Grants` (`{ canInsert, canUpdate, canDelete }`) | `struct TableGrants { can_insert: bool, can_update: bool, can_delete: bool }` |
| `CommitFailure` (`PermissionDenied \| OtherError`) | `enum CommitFailure { PermissionDenied, OtherError }` |
| `RejectReason` (`DraftFrozen \| NotPermitted \| RowNotFound \| RowExists \| NoSuchEdit \| InvalidTransition`) | `enum RejectReason { DraftFrozen, NotPermitted, RowNotFound, RowExists, NoSuchEdit, InvalidTransition }` |
| `Input` (`StageUpdate \| StageInsert \| StageDelete \| DiscardSingleEdit \| OpenReview \| CloseReview \| ConfirmCommit \| CommitSucceeded \| CommitPermissionDenied \| CommitOtherError \| RollbackLocal`) | `enum EditQueueInput { StageUpdate { row, col, value }, StageInsert { row, values }, StageDelete(RowId), DiscardSingleEdit(RowId), OpenReview, CloseReview, ConfirmCommit, CommitSucceeded, CommitPermissionDenied, CommitOtherError, RollbackLocal }` |
| `Effect` (`Rejected(reason) \| RefreshGrid \| OpenReviewModal(batch) \| CloseReviewModal \| ExecuteBatch(batch) \| ShowCommitError(failure)`) | `enum EditQueueEffect { Rejected(RejectReason), RefreshGrid, OpenReviewModal(SqlBatch), CloseReviewModal, ExecuteBatch(SqlBatch), ShowCommitError(CommitFailure) }` |
| `stepPure(s, i)` | `pub fn step(state: &EditQueueState, input: EditQueueInput) -> (EditQueueState, Vec<EditQueueEffect>)` |

**Catatan kontrak kritis Q2 untuk Rust:**
- Urutan pengecekan rejection harus identik: `DraftFrozen` → `NotPermitted` → validasi baris (`RowNotFound`/`RowExists`/`NoSuchEdit`), dan `InvalidTransition` untuk transisi fase ilegal.
- `SqlBatch` di-render menggunakan `BTreeMap<RowId, SqlStmt>` sehingga kesamaan struktur = kesamaan teks SQL antara modal review dan query yang dieksekusi driver.

#### Q3 — `crates/db-core/src/connection.rs` (`specs/quint/connection_tunnel.qnt`)

| Quint (`connection_tunnel.qnt`) | Rust (`db_core::connection`) |
| --- | --- |
| `ProfileState` (`Disconnected \| ConnectingTunnel \| AwaitingHostFingerprint \| Connected \| Closing \| Dropped`) | `enum ProfileState { Disconnected, ConnectingTunnel, AwaitingHostFingerprint, Connected, Closing, Dropped }` |
| `TransportKind` (`Direct \| SshTunnel`) | `enum TransportKind { Direct, SshTunnel }` |
| `ConnOwner` (`MetadataConn \| SessionConn(sid)`) | `enum ConnOwner { MetadataConn, SessionConn(SessionId) }` |
| `CoreState` (`{ profileState, transportKind, hostFingerprintVerified, tunnelCount, metadataConnOpen, activeSessionIds, reportedActiveCount, appStarted, pinnedFingerprint, pendingFingerprint }`) | `struct ProfileCore { profile_state, transport_kind, host_fingerprint_verified, tunnel_count, metadata_conn_open, active_session_ids: BTreeSet<SessionId>, reported_active_count, app_started, pinned_fingerprint, pending_fingerprint }` |
| `Input` (`AppStart \| ConnectProfile(kind) \| ReceiveHostKey(fp) \| AcceptHostKey \| RejectHostKey \| TunnelEstablished \| OpenMetadataConn \| OpenTabSession(sid) \| CloseTabSession(sid) \| RequestDisconnectProfile \| TunnelNetworkDrop \| TeardownComplete`) | `enum ProfileInput { AppStart, ConnectProfile(TransportKind), ReceiveHostKey(Fingerprint), AcceptHostKey, RejectHostKey, TunnelEstablished, OpenMetadataConn, OpenTabSession(SessionId), CloseTabSession(SessionId), RequestDisconnectProfile, TunnelNetworkDrop, TeardownComplete }` |
| `Effect` (`StartSshHandshake \| PromptHostFingerprint(fp) \| PinHostKey(fp) \| ConfirmHostKey \| AbortSshHandshake \| NotifyHostKeyMismatch(fp) \| OpenDbConnection(owner) \| CloseDbConnection(owner) \| RejectDisconnect(n) \| CloseSshTunnel \| NotifyProfileDropped(sids) \| ReportActiveCount(n)`) | `enum ProfileEffect { StartSshHandshake, PromptHostFingerprint(Fingerprint), PinHostKey(Fingerprint), ConfirmHostKey, AbortSshHandshake, NotifyHostKeyMismatch(Fingerprint), OpenDbConnection(ConnOwner), CloseDbConnection(ConnOwner), RejectDisconnect(usize), CloseSshTunnel, NotifyProfileDropped(BTreeSet<SessionId>), ReportActiveCount(usize) }` |
| `stepCore(s, inp)` | `pub fn step(state: &ProfileCore, input: ProfileInput) -> (ProfileCore, Vec<ProfileEffect>)` |

**Catatan kontrak kritis Q3 untuk Rust:**
- `ReportActiveCount(cnt)` selalu di-append terakhir pada `Vec<Effect>` setiap kali `active_session_ids.len() + metadata_conn_open as usize` berubah.
- Pada `SshTunnel`, `TunnelEstablished` diabaikan bila `host_fingerprint_verified == false`; bila `pinned_fingerprint` berbeda dari fingerprint server, langsung abort (`NotifyHostKeyMismatch`) tanpa bypass.

---

### B. Bend 2 (`B1`–`B4`) → `crates/db-sql`

| Spec Bend | Fungsi / Tipe Bend | Kontrak Rust (`crates/db-sql`) | Property Test (`proptest`) di Rust |
| --- | --- | --- | --- |
| **B1** | `St` (`Normal \| InBlockComment(depth) \| InSingleQuote \| InDollarQuote(tag)`), `Entry`, `lex_line`, `lex_cache`, `relex_from`, `relex_edit` | `LineState` (`#[derive(Eq, PartialEq, Clone)]`), `LineEntry`, `lex_line(&LineState, &str)`, `LineCache::build`, `LineCache::relex_from(k, &Rope)`, `LineCache::apply_edit(range, &Rope)` | Untuk sembarang dokumen SQL & edit 1/multi baris: `cache.flatten() == lex_full(edited_doc)` |
| **B2** | `split_statements`, `depth_after`, `has_top_level_where`, `is_write_dml`, `is_unsafe_dml` | `splitter::split_statements(&[Token]) -> Vec<StatementSpan>`, `guard::has_top_level_where(&[Token]) -> bool`, `guard::is_unsafe_dml(&[Token]) -> bool` | `;` dalam string/komentar/dollar-quote tidak memecah statement; `WHERE` dalam string/komentar/subquery (`depth > 0`) tidak mem-bypass guard; `)` tidak pernah membuat depth `< 0`. *(Catatan: CTE `WITH ... DELETE` di luar cakupan `is_write_dml` awal — catat jika ingin diperluas di Phase 2.)* |
| **B3** | `Dialect`, `Ch`, `is_valid_ident`, `quote_ident`, `lex_quoted_ident` | `enum Dialect { Postgres, MySql, Sqlite }`, `fn quote_ident(Dialect, &str) -> Result<String, QuoteError>` (tolak string kosong & NUL), path quoted-ident di lexer B1 | Untuk semua `Dialect` & nama valid non-kosong tanpa `\0`: `lex_quoted_ident(d, quote_ident(d, name)) == Ok((name, ""))` |
| **B4** | `Token` (`Param \| PgCast \| StringLit \| Comment \| Other`), `OutTok`, `rewrite_mysql`, `extract_params`, `bind_back` | `fn rewrite_mysql(&[Token]) -> (String, Vec<String>)` / `Vec<OutTok>` | Jumlah `?` == `params.len()`; urutan & posisi `?` identik dengan kemunculan `:name` (termasuk duplikat); `::type`, string literal, dan komentar tidak pernah berubah/terekstrak. *(Prasyarat: lexer B1 harus sudah memisahkan `PgCast` `::type` dan menyerap `:` di dalam string/komentar.)* |
