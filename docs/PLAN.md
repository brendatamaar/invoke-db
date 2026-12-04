# Invoke DB — Master Plan (MVP → v1)

Dec 4, 2026 · Referensi: [PRD.md](./PRD.md) · [spike-data-path.md](./spike-data-path.md) · [PHASES.md](./PHASES.md)

---

## 1. Status & Alur Development

| Tahap | Lingkungan | Status | Output Utama |
| --- | --- | --- | --- |
| **1. Plan** | Windows | **DONE** | [PRD.md](./PRD.md), [spike-data-path.md](./spike-data-path.md) (**GO**), [PLAN.md](./PLAN.md), [PHASES.md](./PHASES.md) |
| **2. Verification** | **Linux VPS** *(Bend Linux-only)* | **DONE** | 3 Model Quint (`Q1`–`Q3`) terverifikasi + 19 ITF traces, 4 Law/Proof Bend (`B1`–`B4`) terverifikasi, [VERIFICATION.md](../specs/VERIFICATION.md) |
| **3. Dev MVP (Phase 0–4)** | Windows | **NEXT** | Workspace Rust+GPUI, Postgres/MySQL/SQLite, Editor, Grid, Edit Inline, Export, Conformance + Integration Tests hijau |
| **4. Test & Rilis MVP** | Windows | Pending | Dogfooding audit + 8 target performa PRD lolos → **Rilis MVP** |
| **5. Dev v1 (Phase 5–8)** | Windows | Pending | SSH Tunnel (`russh`), Parameter `:nama`/`${nama}`, EXPLAIN, Monitor, Diff, ER, Import, Backup/Restore, XLSX |
| **6. Test & Rilis v1** | Windows | Pending | Full regression (Conformance + Bend parity + Integration + SSH + Perf) → **Rilis v1** |

Seluruh spesifikasi formal (**Quint `Q1`–`Q3`** dan **Bend `B1`–`B4`**) untuk **MVP maupun v1 dikunci sejak tahap Verification** sebelum coding workspace dimulai.

---

## 2. Arsitektur Workspace & Batas Crate

```text
invoke-db/
├─ docs/
│  ├─ PRD.md                   # Spesifikasi produk final
│  ├─ spike-data-path.md       # Desain & hasil benchmark spike jalur data (GO)
│  ├─ PLAN.md                  # Dokumen ini (arsitektur + kontrak formal terkunci)
│  └─ PHASES.md                # Breakdown kerja per fase (Verification + Phase 0–8)
├─ specs/                      # Artefak Formal Verification (dikunci di VPS)
│  ├─ quint/
│  │  ├─ session.qnt           # Q1
│  │  ├─ edit_queue.qnt        # Q2
│  │  └─ connection_tunnel.qnt # Q3
│  ├─ bend/
│  │  ├─ lexer_incremental.bend # B1
│  │  ├─ statement_safety.bend  # B2
│  │  ├─ quote_identifier.bend  # B3
│  │  └─ param_mapping.bend     # B4
│  ├─ traces/                  # ITF JSON traces untuk Conformance Test Rust
│  └─ VERIFICATION.md          # Laporan bukti, versi tool, & mapping kontrak ke Rust
├─ crates/
│  ├─ db-core/                 # Sans-I/O state machines (Q1–Q3), Effect, ColumnData/ResultPage, SchemaCache, trait DbDriver
│  ├─ db-transport/            # Trait Transport: DirectTransport (MVP), SshTransport via russh (v1)
│  ├─ db-pg/                   # Driver tokio-postgres (portal streaming, pg_catalog, CancelToken)
│  ├─ db-mysql/                # Driver mysql_async (Phase 4)
│  ├─ db-sqlite/               # Driver rusqlite di blocking thread (Phase 4)
│  ├─ db-sql/                  # Lexer incremental, splitter & WHERE-guard, formatter, quoting, param binder (B1–B4)
│  ├─ ui-kit/                  # Design tokens Invoke Git (gaya Linear, mouse-first), VirtualGrid, VirtualTree, Editor
│  └─ app/                     # Entry point GPUI Windows-only, Credential Manager (crate windows)
└─ tests/
   ├─ conformance/             # Replay ITF traces (Q1–Q3) terhadap db-core Sans-I/O & actor wrapper
   └─ integration/             # Test terhadap Postgres, MySQL, SQLite (+ SSH tunnel di v1)
```

### Prinsip Arsitektur Wajib

1. **Sans-I/O + `Vec<Effect>` (menutup celah model ↔ kode dari pelajaran Invoke Git):**
   - Seluruh logika state machine di `db-core` ditulis sebagai fungsi murni:
     `step(state, Input) -> (NextState, Vec<Effect>)`.
   - Driver async (`db-pg`, `db-mysql`, `db-sqlite`, `db-transport`) hanya menjadi interpreter tipis yang menjalankan `Effect` — tidak mengambil keputusan transisi state sendiri.
   - Conformance test memverifikasi **post-state sekaligus urutan `Effect`** terhadap trace ITF Quint.
2. **Single-Channel Runtime Bridge (`tokio ↔ async_channel ↔ GPUI`):**
   - Runtime tokio berjalan di dedicated OS thread.
   - UI selalu `try_send` ke bounded command channel; foreground task GPUI (`cx.spawn`) menunggu event via `Waker` (0% CPU idle) dan melakukan coalescing (`recv().await` + drain `try_recv()`) menjadi maksimal 1 `cx.notify()` per burst.
3. **Disiplin Cold Start `< 300 ms`:**
   - Hasil spike membuktikan inisialisasi GPUI + DirectX di Windows memakan ~257–285 ms.
   - **Aturan keras:** nol blocking I/O (baca config besar, Credential Manager, koneksi DB, scan file) sebelum frame pertama selesai di-paint.
4. **UI Mouse-First, Komponen Buatan Sendiri:**
   - Tanpa library komponen eksternal (seperti `gpui-component`), tanpa keyboard command palette, tanpa Tree-sitter/LSP.
   - Pin versi GPUI sama persis dengan Invoke Git.
   - Body grid, schema tree, dan SQL editor memakai custom GPUI `Element` + `ShapedLine` viewport cache.

---

## 3. Kontrak Formal Verification yang Dikunci (MVP + v1)

### A. Model Quint (`specs/quint/`)

#### Q1 — `specs/quint/session.qnt` (Lifecycle Sesi, Streaming, Cancel, & Penutupan Tab)
- **Domain & State:**
  - `SessionMode`: `AutoCommit | ManualCommit`
  - `SessionState`: `Idle | Executing(qid) | StreamingReadOnly(qid, loaded, fetchInFlight, eof) | InTransaction(hasActiveQuery, qid, streaming) | Cancelling(qid, returnToTx) | Disconnected`
  - `TabState`: `Open | ClosePromptPending | Closed`
  - `QueryId`: integer monotonik; `terminalEventsEmitted: QueryId -> int`
- **Aksi:** `openTab`, `executeQuery`, `receivePage(qid, count, eof)`, `requestFetchNext`, `requestCancel`, `receiveCancelled(qid)`, `receiveError(qid)`, `beginTx`, `commitTx`, `rollbackTx`, `requestCloseTab`, `confirmCloseCommit`, `confirmCloseRollback`, `cancelClosePrompt`, `connectionLost`, `reconnect`.
- **Invariant Wajib:**
  1. `InvExactOnceTerminal`: `∀ qid: terminalEventsEmitted(qid) <= 1` (menutup bug duplicate `QueryCancelled` yang ditemukan di spike).
  2. `InvStaleIgnored`: event (`Page`, `Cancelled`, `Error`) dengan `qid != activeQueryId` tidak mengubah state aktif maupun baris hasil.
  3. `InvSingleFetchInFlight`: `fetchInFlight == true` hanya valid saat streaming dengan `eof == false`; tidak boleh ada >1 fetch aktif.
  4. `InvNoCloseWithOpenTx`: `tabState == Closed` tidak pernah tercapai saat sesi berada di `InTransaction` (transaksi eksplisit user); `StreamingReadOnly` (portal internal) otomatis di-`Rollback` sehingga tab boleh langsung ditutup.
  5. `InvCancelAlwaysSettles`: dari `Cancelling`, baik `Cancelled`, `Error`, `EOF` (race), maupun `connectionLost` selalu membawa sesi keluar dari `Cancelling` tanpa deadlock.
  6. `InvLazySessionOpen`: saat `openTab`, belum ada koneksi sesi DB aktif (`sessionConnected == false`) sampai `executeQuery` pertama kali dipanggil.

#### Q2 — `specs/quint/edit_queue.qnt` (Antrean Edit Inline, Review SQL, & Grant/RLS)
- **Domain & State:**
  - `GridEditState`: `Clean | Dirty | Reviewing | Committing | Failed`
  - `serverRows`: map `(rowId, col) -> Value`
  - `pendingEdits`: list/map mutasi (`Update | Insert | Delete`)
  - `reviewedSqlSnapshot`: `Option<SqlBatch>` (hash/representasi deterministik SQL yang ditampilkan di modal review)
  - `executedSql`: `Option<SqlBatch>`
  - `grants`: `{ canInsert: bool, canUpdate: bool, canDelete: bool }`
- **Aksi:** `stageUpdate`, `stageInsert`, `stageDelete`, `discardSingleEdit`, `openReview`, `closeReview`, `confirmCommit`, `commitSucceeded`, `commitPermissionDenied` (RLS/trigger), `commitOtherError`, `rollbackLocal`.
- **Invariant Wajib:**
  1. `InvReviewedEqualsExecuted`: saat `Committing` atau commit selesai, `executedSql == reviewedSqlSnapshot` (tidak boleh ada selisih antara SQL yang ditinjau user dan SQL yang dieksekusi).
  2. `InvFrozenDuringReviewAndCommit`: `pendingEdits` tidak dapat dimutasi selama state `Reviewing` atau `Committing`.
  3. `InvRollbackRestoresServerState`: setelah `rollbackLocal`, `pendingEdits` kosong, `reviewedSqlSnapshot == None`, dan tampilan grid identik dengan `serverRows`.
  4. `InvGrantEnforcement`: `stageInsert`/`stageUpdate`/`stageDelete` tidak dapat terjadi bila flag grant terkait `false`.
  5. `InvRlsFailurePreservesDraft`: bila server menolak commit (`commitPermissionDenied` karena RLS/trigger), `serverRows` tidak berubah dan `pendingEdits` tetap terjaga di state `Failed` agar user bisa meninjau/membatalkan.

#### Q3 — `specs/quint/connection_tunnel.qnt` (Profil Koneksi, Metadata, & Shared SSH Tunnel)
- **Domain & State:**
  - `ProfileState`: `Disconnected | ConnectingTunnel | AwaitingHostFingerprint | Connected | Closing | Dropped`
  - `transportKind`: `Direct | SshTunnel`
  - `hostFingerprintVerified`: `bool`
  - `tunnelCount`: `int` (0 atau 1)
  - `metadataConnOpen`: `bool`
  - `activeSessionIds`: `Set<SessionId>`
  - `reportedActiveCount`: `int`
- **Aksi:** `appStart`, `connectProfile`, `receiveHostKey`, `acceptHostKey`, `rejectHostKey`, `tunnelEstablished`, `openMetadataConn`, `openTabSession(sid)`, `closeTabSession(sid)`, `requestDisconnectProfile`, `tunnelNetworkDrop`.
- **Invariant Wajib:**
  1. `InvNoAutoConnectOnStartup`: pada state awal (`init`), `profileState == Disconnected`, `tunnelCount == 0`, `activeSessionIds == Set()`, `metadataConnOpen == false`.
  2. `InvNoCloseTunnelWithActiveSessions`: selama `activeSessionIds.size() > 0`, tunnel tidak pernah ditutup secara sukarela (`requestDisconnectProfile` ditolak atau menunggu semua sesi tutup).
  3. `InvSingleSharedTunnelPerProfile`: untuk `SshTunnel`, `tunnelCount <= 1` sepanjang waktu (semua sesi + metadata berbagi 1 SSH connection via channel terpisah).
  4. `InvMandatoryHostVerification`: untuk `SshTunnel`, `profileState == Connected` mensyaratkan `hostFingerprintVerified == true` (tidak ada jalur bypass).
  5. `InvActiveCountAccurate`: `reportedActiveCount == activeSessionIds.size() + (if metadataConnOpen then 1 else 0)`.

---

### B. Law / Proof Bend (`specs/bend/`)

#### B1 — `specs/bend/lexer_incremental.bend`
- **Model:** Representasi baris dokumen SQL + state akhir baris (`Normal | InBlockComment(depth) | InSingleQuote | InDollarQuote(tag)`).
- **Law / Proof:**
  - Mengubah baris `k` lalu menjalankan `relex_from(k)` hingga state batas baris stabil menghasilkan daftar token yang **identik** dengan `lex_full` pada seluruh dokumen hasil edit.

#### B2 — `specs/bend/statement_safety.bend`
- **Model:** Token stream SQL (membedakan `Keyword`, `Ident`, `StringLit`, `Comment`, `DollarQuote`, `Semicolon`, `LParen`, `RParen`, `Other`).
- **Law / Proof:**
  1. **Splitter safety:** `Semicolon` yang dibungkus dalam `StringLit`, `Comment`, atau `DollarQuote` tidak pernah memecah statement.
  2. **Unsafe DML guard:** Statement `UPDATE` atau `DELETE` hanya ditandai "memiliki `WHERE`" jika terdapat token `Keyword("WHERE")` pada nesting depth tanda kurung `0` di luar string/komentar — tidak pernah terkecoh oleh kata `WHERE` di dalam literal string, komentar, atau subquery.

#### B3 — `specs/bend/quote_identifier.bend`
- **Model:** Dialek `Postgres | MySQL | SQLite`, fungsi `quote_ident(dialect, chars)` (escaping `"` → `""` untuk PG/SQLite dan `` ` `` → `` `` `` untuk MySQL), dan `lex_quoted_ident(dialect, chars)`.
- **Law / Proof:**
  - Untuk semua `dialect` dan semua string nama identifier valid (non-kosong, tanpa NUL):
    `lex_quoted_ident(dialect, quote_ident(dialect, name)) == Ok(name, [])` (sisa input kosong → terbukti terbaca sebagai **tepat satu identifier** dan round-trip 100%).

#### B4 — `specs/bend/param_mapping.bend`
- **Model:** Token stream dengan konstruksi `:name`, `::type` (cast Postgres), `StringLit`, `Comment`, `Other`.
- **Law / Proof:**
  1. Jumlah placeholder `?` yang dihasilkan `rewrite_mysql(tokens)` sama persis dengan panjang daftar parameter terekstrak `extract_params(tokens)`.
  2. Urutan nama parameter pada posisi ke-`i` di daftar binding sama persis dengan kemunculan `:name` ke-`i` pada stream asli (termasuk parameter bernama sama yang muncul berulang).
  3. Token `::type`, `StringLit`, dan `Comment` selalu dipertahankan utuh (invariant: tidak pernah direwrite jadi `?` dan tidak masuk daftar binding).

---

## 4. Target Performa & Baseline Spike

| Area | Target PRD | Hasil Spike (PG 17, Release) | Gate di MVP & v1 |
| --- | --- | --- | --- |
| Cold start → window interaktif | `< 300 ms` | `257–285 ms` (**PASS**) | Uji tiap release; nol blocking I/O pre-first-paint |
| Daftar 10.000 tabel (`pg_catalog`) | `< 500 ms` | `20.36 ms` (**PASS**) | Uji di Phase 1 & Phase 4 |
| Latency keystroke editor | `< 8 ms p99` | *(diukur di Phase 2)* | Uji di Phase 2 pada file 5k baris + 10k tabel cache |
| Popup autocomplete | `< 16 ms` | *(diukur di Phase 2)* | Uji di Phase 2 pada 10k tabel cache |
| Baris pertama hasil query (TTFR) | `< 100 ms` | `13.10 ms` GUI / `2.26 ms` Portal (**PASS**) | Uji di Phase 3 & Phase 4 (PG/MySQL/SQLite) |
| Scroll grid | Stabil `90 fps` (`≤ 11.1 ms`) | `p99 4.59 ms`, `max 8.95 ms`, `0 drop` (**PASS**) | Uji di Phase 3 pada >200k baris |
| Cancel query | `< 200 ms` | `46.99 ms` heavy sort / `133.57 ms` sleep (**PASS**) | Uji di Phase 3 & Phase 4 |
| RAM saat idle | `< 150 MB` | `WS 59.2 MB` (**PASS**) | Uji di tiap fase |

---

## 5. Non-Goals (Terkunci dari PRD)

- Fitur AI (NL→SQL, explain AI, MCP server) — ditunda setelah v1.
- Oracle dan SQL Server — ditunda setelah v1.
- macOS dan Linux untuk aplikasi desktop — Windows-only *(Linux VPS hanya dipakai untuk toolchain verifikasi Bend/Quint)*.
- Command palette keyboard — UI mouse-first.
- Saved snippets — digantikan Query History & file `.sql`.
- Integrasi dengan produk Invoke lain (Invoke Git / Invoke API).
