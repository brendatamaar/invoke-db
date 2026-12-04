# Invoke DB — Rencana Kerja per Fase (Verification → MVP → v1)

Dec 4, 2026 · Referensi: [PRD.md](./PRD.md) · [PLAN.md](./PLAN.md) · [spike-data-path.md](./spike-data-path.md)

---

## Ringkasan Fase

| Fase | Fokus Utama | Lingkungan | Artefak Formal yang Hijau | Milestone |
| --- | --- | --- | --- | --- |
| **Tahap V** | Formal Verification (`Q1`–`Q3`, `B1`–`B4`, ITF traces) | **Linux VPS** | `Q1`, `Q2`, `Q3` (Quint) · `B1`–`B4` (Bend) | Kontrak Formal Terkunci |
| **Phase 0** | Workspace crates, Sans-I/O `db-core`, shell GPUI | Windows | Conformance `Q1` (core) | Fondasi Produksi |
| **Phase 1** | Connection Manager, Credential Manager, Schema Browser 10k, DDL (PG) | Windows | Conformance `Q3` (direct) + Int. PG | Koneksi & Navigasi |
| **Phase 2** | SQL Editor (Rope + Lexer), Highlight, Autocomplete, `.sql`, Format | Windows | Parity `B1`, `B2` | Editor Cepat (`< 8 ms`) |
| **Phase 3** | Result Grid penuh, Edit Inline + Review, FK Nav, Value Viewer, History | Windows | Conformance `Q1` (penuh) & `Q2` + Int. PG | **★ Dogfooding Harian (PG)** |
| **Phase 4** | Export (CSV/JSON/INSERT/MD) + MySQL + SQLite + MVP Gate | Windows | Int. PG/MySQL/SQLite + 8 Perf Gate | **★ RILIS MVP** |
| **Phase 5** | SSH Tunnel (`russh`, multi-hop, agent, fingerprint wajib) | Windows | Conformance `Q3` (penuh) + Int. SSH | Akses Bastion Native |
| **Phase 6** | Parameter `:nama` & Substitusi `${nama}` | Windows | Parity `B3`, `B4` + Int. PG/MySQL/SQLite | Query Berparameter |
| **Phase 7** | EXPLAIN Viewer, Session/Lock Monitor, Schema Diff, ER Diagram | Windows | Integration Tests PG/MySQL/SQLite | DBA & Analisis Tools |
| **Phase 8** | Import Data, Backup/Restore (`pg_dump`/`mysqldump`), Export XLSX | Windows | Full Regression + 8 Perf Gate | **★ RILIS v1** |

---

## Tahap V — Formal Verification (Dikerjakan di Linux VPS)

*Tujuan: Mengunci seluruh model Quint (`Q1`–`Q3`) dan law/proof Bend (`B1`–`B4`) beserta ITF traces sebelum coding workspace MVP dimulai.*

### Deliverable

- **V.1 — `specs/quint/session.qnt` (`Q1`):**
  - Model lengkap lifecycle sesi per tab, streaming portal vs transaksi eksplisit, cancel race, disconnect, dan close-tab prompt.
  - Verifikasi 6 invariant (`InvExactOnceTerminal`, `InvStaleIgnored`, `InvSingleFetchInFlight`, `InvNoCloseWithOpenTx`, `InvCancelAlwaysSettles`, `InvLazySessionOpen`) + witness tests (membuktikan setiap happy-path & edge-path benar-benar reachable, bukan vacuously true).
  - Ekspor trace ITF ke `specs/traces/session_*.itf.json` (happy path, cancel-vs-EOF race, close-tab with open tx, stale event burst, disconnect recovery).
- **V.2 — `specs/quint/edit_queue.qnt` (`Q2`):**
  - Model antrean perubahan inline, review SQL snapshot, commit/rollback, grant gate, dan kegagalan RLS/trigger.
  - Verifikasi 5 invariant (`InvReviewedEqualsExecuted`, `InvFrozenDuringReviewAndCommit`, `InvRollbackRestoresServerState`, `InvGrantEnforcement`, `InvRlsFailurePreservesDraft`) + witness tests.
  - Ekspor trace ITF ke `specs/traces/edit_queue_*.itf.json`.
- **V.3 — `specs/quint/connection_tunnel.qnt` (`Q3`):**
  - Model profil koneksi, koneksi metadata, active sessions, dan shared SSH tunnel + host fingerprint wajib.
  - Verifikasi 5 invariant (`InvNoAutoConnectOnStartup`, `InvNoCloseTunnelWithActiveSessions`, `InvSingleSharedTunnelPerProfile`, `InvMandatoryHostVerification`, `InvActiveCountAccurate`) + witness tests.
  - Ekspor trace ITF ke `specs/traces/connection_tunnel_*.itf.json`.
- **V.4 — `specs/bend/lexer_incremental.bend` (`B1`) & `specs/bend/statement_safety.bend` (`B2`):**
  - Implementasi + bukti/verifikasi law incremental lexing (`relex_line == lex_full` untuk `/* */`, `'...'`, `$$...$$`).
  - Implementasi + bukti/verifikasi law statement splitter & guard `UPDATE`/`DELETE` tanpa `WHERE` top-level.
- **V.5 — `specs/bend/quote_identifier.bend` (`B3`) & `specs/bend/param_mapping.bend` (`B4`):**
  - Implementasi + bukti/verifikasi law quoting `${nama}` per dialek (Postgres, MySQL, SQLite) round-trip 1 token.
  - Implementasi + bukti/verifikasi law pemetaan `:nama → ?` MySQL (order & count preserved, abaikan `::type`, string, komentar).
- **V.6 — `specs/VERIFICATION.md`:**
  - Ringkasan hasil verifikasi semua file (`quint typecheck`, `quint test`, `quint run`, `quint verify`, `bend`), versi exact toolchain di VPS, daftar command reproduksi, dan tabel pemetaan tipe/aksi Quint → kontrak Rust `db-core` Sans-I/O & Bend → `db-sql`.

### Definition of Done (Tahap V)
- Seluruh `specs/quint/*.qnt` lolos `quint typecheck`, `quint test` (witnesses), dan `quint run` (min. 10.000 sample per invariant, 0 violation) + `quint verify` (jika Apalache tersedia di VPS).
- Seluruh `specs/bend/*.bend` lolos pengecekan/bukti Bend tanpa hole/unproven case.
- Seluruh trace ITF tersimpan rapi di `specs/traces/` dan siap diputar ulang oleh Rust conformance runner di Phase 0.

---

## MVP — Development per Phase (Windows)

### Phase 0 — Workspace, Design System, & Fondasi Protokol (`Q1`)
- **Deliverables:**
  - Buat Cargo workspace (`crates/db-core`, `crates/db-transport`, `crates/db-pg`, `crates/db-sql`, `crates/ui-kit`, `crates/app`) dengan pin GPUI sama dengan Invoke Git.
  - Promosikan `ColumnData`/`ResultPage` dan `pg_worker` dari `spike/` menjadi `db-core` + `db-pg` dengan pola **Sans-I/O (`step -> Vec<Effect>`)** yang cocok 1-to-1 dengan `specs/quint/session.qnt`.
  - Definisikan trait `Transport` (`DirectTransport`) dan trait `DbDriver`.
  - Buat harness Rust ITF Conformance Runner (`tests/conformance/`) + design tokens dari Invoke Git + shell window GPUI kosong (zero blocking I/O sebelum first paint).
- **DoD:** Conformance test `Q1` hijau, cold start `< 300 ms`, RAM idle `< 150 MB`.

### Phase 1 — Connection Manager, Kredensial Windows, & Schema Browser (Postgres)
- **Deliverables:**
  - Connection Manager UI (mouse-first): buat/edit/hapus profil Postgres, tanpa auto-connect saat startup, indikator jumlah koneksi aktif per profil.
  - Integrasi **Windows Credential Manager** lewat crate `windows` langsung (opsi per koneksi: *"simpan"* / *"selalu tanya"*).
  - Koneksi khusus metadata per profil + `SchemaCache` in-memory ber-index (database → schema → table/view/function, kolom, FK, grant `has_table_privilege`/`has_column_privilege`) dimuat async & bertahap dari `pg_catalog`.
  - Custom GPUI `Element` virtualized tree untuk Schema Browser + panel/tab **Lihat DDL** untuk objek mana pun.
- **DoD:** Conformance subset direct `Q3` hijau, integration test Postgres nyata hijau, daftar 10.000 tabel `< 500 ms` setelah connect.

### Phase 2 — SQL Editor, Lexer, Highlight, & Autocomplete (`B1`, `B2`)
- **Deliverables:**
  - Buffer berbasis rope + custom GPUI SQL Editor element (seleksi, cursor, undo/redo, IME Windows, mouse-first).
  - `crates/db-sql`: lexer SQL per baris sesuai `B1`, statement splitter & guard `UPDATE`/`DELETE` tanpa `WHERE` sesuai `B2`, dan **Format SQL**.
  - Syntax highlighting (keyword, string, komentar, serta nama tabel/kolom dari `SchemaCache`) — **nol akses jaringan saat mengetik**.
  - Autocomplete kontekstual: tabel setelah `FROM`/`JOIN`, kolom sesuai alias pada statement aktif (token analysis pada SQL parsial).
  - Eksekusi statement di kursor, seleksi, atau semua statement (**multiple statements → result tabs terpisah**) + dialog konfirmasi `UPDATE`/`DELETE` tanpa `WHERE`.
  - Open/save file `.sql` dengan mapping `file_path → connection_id` disimpan di state aplikasi (bukan di dalam file).
- **DoD:** Parity test `B1` & `B2` hijau, keystroke `< 8 ms p99`, popup autocomplete `< 16 ms`.

### Phase 3 — Result Grid Penuh, Edit Inline, FK Nav, Value Viewer, & History (`Q2`) — ★ *Dogfooding Postgres*
- **Deliverables:**
  - Integrasi `VirtualGridElement` (90 fps, streaming portal `100 → 500`, cancel `< 200 ms`, memory warning/cap untuk scroll sangat dalam) + multiple result tabs.
  - Implementasi Sans-I/O `EditQueue` sesuai `Q2`: edit inline, antrean pending, modal **Review SQL sebelum Commit**, rollback lokal, grant-aware UI disable, dan penanganan rapi error `permission denied` (RLS/trigger).
  - **Navigasi Foreign Key:** klik nilai FK untuk lompat ke baris yang dirujuk.
  - **Value Viewer:** tampilan terformat untuk JSON/JSONB, teks panjang, dan BLOB.
  - **Query History:** per koneksi, bisa dicari, dengan toggle simpan nilai parameter (default mati).
  - **Guard penutupan tab:** prompt commit/rollback jika tab memiliki transaksi terbuka (`Q1`).
- **DoD:** Conformance test `Q1` (penuh) & `Q2` hijau, integration test edit/commit/rollback/RLS Postgres hijau, scroll `90 fps`, TTFR `< 100 ms`, cancel `< 200 ms`.

### Phase 4 — Export & Multi-Engine (MySQL + SQLite) — ★ *Rilis MVP*
- **Deliverables:**
  - **Export streaming:** CSV (dengan opsi UTF-8 BOM untuk Excel), JSON, SQL `INSERT`, Markdown table — dari hasil query maupun tabel di schema browser.
  - **`crates/db-mysql` (`mysql_async`):** streaming result, metadata & grant (`information_schema.TABLE_PRIVILEGES`, `COLUMN_PRIVILEGES`, `USER_PRIVILEGES`), DDL, cancel (`KILL QUERY`), dialek backtick.
  - **`crates/db-sqlite` (`rusqlite` di blocking thread):** streaming `step`, metadata catalog, deteksi file read-only, DDL, cancel (`interrupt_handle`).
- **MVP Release Gate:**
  - Seluruh Conformance Test MVP (`Q1`, `Q2`, direct `Q3`) & Parity Test (`B1`, `B2`) hijau.
  - Integration test sungguhan untuk Postgres, MySQL, dan SQLite hijau.
  - Seluruh 8 target performa PRD lolos di laptop target (`--release`).

---

## v1 — Development per Phase (Windows)

### Phase 5 — SSH Tunnel (`russh`) (`Q3`)
- **Deliverables:**
  - Implementasi `SshTransport` (`russh`, pure Rust) di `crates/db-transport` menempel langsung di bawah `db-pg` & `db-mysql`.
  - Autentikasi: password, key file + passphrase (Credential Manager; finalisasi dukungan OpenSSH & PuTTY `.ppk`), Pageant, dan Windows OpenSSH agent.
  - Jump host multi-hop, **1 shared SSH connection per profil** dengan channel terpisah per sesi, port lokal otomatis.
  - **Verifikasi host fingerprint wajib** saat pertama connect (tanpa opsi bypass).
- **DoD:** Conformance test `Q3` (penuh) hijau, integration test Postgres & MySQL via SSH tunnel nyata hijau.

### Phase 6 — Parameter `:nama` & Substitusi `${nama}` (`B3`, `B4`)
- **Deliverables:**
  - Ekstensi lexer & `db-sql` sesuai `B3` & `B4`: bedakan `:nama` dari cast `::type`, abaikan di dalam string/komentar, highlight `${nama}` berbeda dari `:nama`.
  - Bind `:nama` via prepared statement (dipetakan ke `?` posisional di MySQL); auto-quote `${nama}` sesuai dialek.
  - Form eksekusi parameter: daftar parameter, toggle `NULL`, preview SQL final, ingat nilai terakhir per tab, dan integrasi toggle simpan nilai di Query History.
- **DoD:** Parity test `B3` & `B4` hijau, integration test parameter & substitusi di Postgres, MySQL, dan SQLite hijau.

### Phase 7 — Analisis & DBA Tools
- **Deliverables:**
  - **EXPLAIN / Query Plan Viewer:** tree visual + metrik cost/actual rows untuk Postgres, MySQL, dan SQLite.
  - **Monitoring Session & Lock:** daftar sesi aktif, deteksi blocking lock, aksi cancel/terminate.
  - **Schema Diff / Compare:** bandingkan dua `SchemaCache` + preview SQL perbedaan.
  - **ER Diagram:** visualisasi relasi FK dari `SchemaCache` pada canvas GPUI mouse-first (pan/zoom).
- **DoD:** Integration tests PG/MySQL/SQLite untuk EXPLAIN, monitor, dan diff hijau; render ER diagram tetap halus.

### Phase 8 — Import Data, Backup/Restore, & Export XLSX — ★ *Rilis v1*
- **Deliverables:**
  - **Import Data:** impor CSV/JSON ke tabel target (mapping kolom, validasi tipe, batch insert transaksional).
  - **Backup / Restore:** wrapper `pg_dump` & `mysqldump` dengan progress streaming, cancel, dan log.
  - **Export XLSX:** ekstensi pipeline export Phase 4.
- **v1 Release Gate:**
  - Seluruh Conformance Test (`Q1`, `Q2`, `Q3`) & Parity Test (`B1`–`B4`) hijau.
  - Seluruh Integration Test (PG, MySQL, SQLite, langsung & via SSH tunnel) hijau.
  - Seluruh 8 target performa PRD lolos di laptop target (`--release`).
