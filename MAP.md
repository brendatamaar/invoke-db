# Codebase Map (`MAP.md`)

Fast orientation guide for humans and agents working on **Invoke DB** (native Rust + GPUI desktop database client for PostgreSQL, MySQL, and SQLite). For product requirements, phase breakdown, and release gate status, see [docs/PRD.md](docs/PRD.md), [docs/PHASES.md](docs/PHASES.md), and [docs/V1_GATE.md](docs/V1_GATE.md).

---

## 1. Mental Model & Crate Boundaries

Invoke DB follows a **Sans-I/O pure core (`step -> Vec<Effect>`) + async Tokio runtime/drivers + thin GPUI frontend** architecture, backed by formal specifications (`specs/quint/` and `specs/bend/`):

```text
  GPUI Views (crates/app + crates/ui-kit, styled by ui_kit::ThemeTokens)
       │                                          ▲
       │ RuntimeCommand (async_channel)           │ RuntimeEvent (async_channel)
       ▼                                          │
  AppRuntimeHandle / Tokio worker (crates/app/src/runtime.rs)
       │                                          ▲
       │ step(state, input) -> Vec<Effect>        │ Streamed ResultPage / Metadata / Status
       ▼                                          │
  Pure Core & SQL (crates/db-core, crates/db-sql) │
       │                                          │
       ▼                                          │
  Engine Drivers (crates/db-pg, crates/db-mysql, crates/db-sqlite)
       │
       ▼
  Transport Layer (crates/db-transport: DirectTransport / SshTransport via russh)
```

### Non-negotiable boundaries
- **Cold-start discipline (`< 300 ms`):** Zero blocking I/O in `InvokeDbView::new` or the first `render()` pass. Profile loading and `Q3` `AppStart` dispatch happen in `window.on_next_frame(...)`.
- **Zero network/disk I/O while typing:** Syntax highlighting (`db-sql` incremental lexer) and contextual autocomplete read strictly from the in-memory `SchemaCache` (`crates/db-core/src/schema.rs`).
- **Sans-I/O state machines match Quint specs 1-to-1:**
  - `db-core/src/session.rs` ↔ `specs/quint/session.qnt` (`Q1`): per-tab streaming portal, explicit transactions, cancel-vs-EOF race, close-tab guard.
  - `db-core/src/edit_queue.rs` ↔ `specs/quint/edit_queue.qnt` (`Q2`): inline cell edit queue, frozen SQL review snapshot, grant gate, RLS error preservation.
  - `db-core/src/connection.rs` ↔ `specs/quint/connection_tunnel.qnt` (`Q3`): no auto-connect on startup, 1 shared SSH tunnel per profile, mandatory host-key verification, active session ref-counting.
- **SQL parsing & safety match Bend laws (`B1`–`B4`):**
  - `B1` incremental line lexing, `B2` statement splitter & unsafe `UPDATE`/`DELETE` without top-level `WHERE` guard, `B3` dialect identifier quoting (`${name}`), `B4` `:name -> ?` parameter mapping.
- **All UI styling uses `ui_kit::ThemeTokens`:** Colours, typography, spacing, radii, and monochrome outline icons (`ui_kit::Icon`) live in `crates/ui-kit`.
- **Non-shipping directory:** `spike/` is an excluded Phase 0 prototype (`Cargo.toml` `exclude = ["spike"]`).

### Dependency layers (bottom → top)
1. **Pure core & SQL:** `db-core` (state machines, columnar `ColumnData`/`ResultPage`, schema cache, diff, explain, monitor, export/import/backup logic), `db-sql` (lexer, splitter, formatter, autocomplete, params)
2. **Transport:** `db-transport` (`Transport` trait, `DirectTransport`, `SshTransport` via `russh` + Windows Pageant/OpenSSH agent)
3. **Engine drivers:** `db-pg` (`tokio-postgres`), `db-mysql` (`mysql_async`), `db-sqlite` (`rusqlite` on dedicated blocking thread)
4. **UI kit:** `ui-kit` (`ThemeTokens`, `Icon`, stateless primitives, `SqlEditorElement`, `VirtualGridElement`, `VirtualTreeElement`, `ErCanvasElement`, `perf`)
5. **App binary:** `crates/app` (`invoke-db` binary / `invoke_db_app` lib) — wires GPUI shell, Tokio runtime, credentials, profiles, and all tool views
6. **Verification:** `tests/conformance` (replays Quint `.itf.json` traces against `db-core`), `tests/integration` (live PG/MySQL/SQLite/SSH tests)

---

## 2. UI/UX Application Flow (Start to Screen)

How the desktop application starts, routes between views, and handles overlays:

```text
  Launch: invoke-db (crates/app/src/main.rs)
    │  record app_start -> open centered 1280x800 GPUI window -> InvokeDbView::new()
    │  first render schedules window.on_next_frame():
    │    records cold_start_ms -> Q3 ProfileInput::AppStart -> RuntimeCommand::LoadProfiles
    │    (NO auto-connect on startup; profiles stay Disconnected until user clicks Connect)
    ▼
  InvokeDbView (crates/app/src/app_view.rs: state, runtime events, key routing)
    ├── Top Bar (38px): wordmark · sidebar toggle · breadcrumb · Ctrl+K search · History · ⋯   (chrome.rs)
    ├── Body Row
    │     ├── Sidebar (252px, Ctrl+B): filter + ONE tree: connection → database → schema → objects  (sidebar.rs)
    │     │     click connects / folds · double-click opens an object tab · right-click or ⋯ = actions
    │     ├── Workspace: every view is a tab  (workspace.rs)
    │     │     ├── Query tab:  toolbar (Run ▾ · Format · ⋯ · connection picker), SqlEditorElement,
    │     │     │               results: Results | Messages | Plan (collapsed until the first run)
    │     │     ├── Table tab:  Data (WHERE filter, inline edit) | Columns | DDL   (table_tab.rs)
    │     │     └── ER / Monitor / Schema diff tabs                                 (tools.rs)
    │     └── Right Drawer (toggleable, 320px): Query History
    ├── Status Bar (24px): ● connection · engine · Auto-commit / Commit / Rollback · Ln, Col   (chrome.rs)
    └── Overlays: popup menus (menu.rs) · command palette (palette.rs) · toasts · modals
          (profile, password, delete confirm, params & unsafe DML, review SQL, close-tab TX guard,
           export, import, backup, SSH secret and host key)
```

### Tabs and commands

- `editor_tabs: Vec<EditorTab>` holds every tab; `tab_kinds` marks table, ER, monitor and diff tabs.
  A tab without an entry is a SQL editor. A table tab reuses the query pipeline with generated SQL.
- Menus, toolbar dropdowns, the palette and shortcuts all produce a `UiCommand` (`app_view/commands.rs`).
- Shortcuts: `Ctrl+K` palette · `Ctrl+B` sidebar · `Alt+N` new query · `Ctrl+Enter` run ·
  `Alt+X` run script · `Ctrl+E` explain · `Shift+Alt+F` format · `Ctrl+O` / `Ctrl+S` open / save.
- Disconnect closes idle tab sessions first, and refuses while a tab has an open transaction,
  a running query or staged edits.

- **Query execution flow:** User clicks `Run` (`Ctrl+Enter`), `Selection`, or `Run All` → `db-sql` splits statements (`B2`) and detects `:name` / `${name}` (`B3`/`B4`) → if params exist, opens `ParamForm`; if `UPDATE`/`DELETE` lacks a top-level `WHERE`, opens `UnsafeDmlDialog` → dispatches `RuntimeCommand::ExecuteQuery` → driver streams `ResultPage`s (`100 -> 500` rows) into `VirtualGridState` → `EditQueue` (`Q2`) attaches automatically when single-table privileges allow inline edits.
- **Inline edit flow (`Q2`):** Double-click/type cell or `+ Insert Row` / `Delete Row` → staged in `EditQueue` → `Review SQL (N)` freezes edits and opens SQL preview modal → `Commit` executes inside a transaction and reloads plain `SELECT` results (or preserves draft + shows RLS error banner on permission denied).
- **Connection & SSH flow (`Q3`):** Clicking `Connect` on a profile checks password policy (*Save* in Windows Credential Manager vs *Always Ask*) → if SSH is enabled, establishes **1 shared `SshTransport` tunnel** per profile, enforcing mandatory host-key verification (`HostKeyModal`) on first connect → opens metadata connection to populate `SchemaCache` asynchronously; query tabs open lazy per-tab sessions on demand.

---

## 3. Feature → File Routing Table

| Feature / Area | Pure Core / SQL | Drivers & Transport | UI Kit (`crates/ui-kit`) | App (`crates/app`) | Specs & Key Tests |
| --- | --- | --- | --- | --- | --- |
| **App shell, top bar, sidebar, status bar** | — | — | `tokens.rs`, `components.rs`, `icon.rs`, `perf.rs` | `main.rs`, `app_view.rs`, `app_view/{chrome,commands,menu,palette,sidebar,workspace,table_tab}.rs`, `runtime.rs` | `ui-kit` unit tests, `docs/V1_GATE.md` |
| **Connections, profiles & credentials** | `db-core/src/connection.rs` (`Q3`) | — | `components.rs` | `profiles.rs`, `credentials.rs`, `app_view.rs`, `export_ui/engine_switcher.rs` | `specs/quint/connection_tunnel.qnt`, `tests/conformance` |
| **SSH tunnel, multi-hop, keys & host-key check** | `db-core/src/connection.rs` (`Q3`) | `db-transport/src/ssh/{mod,tunnel,keys,agent}.rs` | — | `ssh_tunnels.rs`, `ssh_ui/{mod,form,host_key_modal,known_hosts,secrets,verifier}.rs` | `tests/integration/src/ssh_it.rs`, `ssh_it/jobs.rs` |
| **Schema browser & DDL viewer** | `db-core/src/schema.rs` | `db-{pg,mysql,sqlite}/src/{metadata,ddl}.rs` | `virtual_tree.rs` | `schema_tree.rs`, `app_view.rs` | `tests/integration/src/{pg_privileges_it,mysql_it,sqlite_it}.rs` |
| **SQL editor, syntax highlight & autocomplete** | `db-sql/src/{lexer,splitter,formatter,autocomplete,dialect}.rs` | — | `editor/{mod,buffer,element,highlight}.rs` | `editor_tab/{mod,autocomplete,catalog,file_bindings}.rs` | `specs/bend/{lexer_incremental,statement_safety}.bend` |
| **Query execution, streaming & cancel** | `db-core/src/{session,storage,driver}.rs` (`Q1`) | `db-pg/src/{session,interpreter,decoder,binary_text}.rs`, `db-{mysql,sqlite}/src/{session,decoder}.rs` | `grid/{mod,state,element}.rs` | `editor_tab/execution.rs`, `runtime.rs`, `app_view.rs` | `specs/quint/session.qnt`, `tests/conformance`, `pg_types_it.rs` |
| **Parameters (`:name`) & substitution (`${name}`)** | `db-sql/src/params.rs` (`B3`/`B4`) | `db-{pg,mysql,sqlite}/src/params.rs` | `editor/highlight.rs` | `param_ui/mod.rs`, `editor_tab/mod.rs` | `specs/bend/{quote_identifier,param_mapping}.bend`, `params_it.rs` |
| **Result grid, inline edit, FK nav & value viewer** | `db-core/src/edit_queue.rs` (`Q2`) | `db-{pg,mysql,sqlite}/src/session.rs` | `grid/{mod,state,element}.rs` | `grid_panel/{mod,edit_bridge,fk_nav,result_source,value_viewer}.rs` | `specs/quint/edit_queue.qnt`, `pg_edit_tx.rs` |
| **Query history & close-tab TX guard** | `db-core/src/session.rs` (`Q1`) | — | — | `history/{mod,store,close_guard}.rs` | `tests/conformance` (`session_close_tab_open_tx`) |
| **Export (CSV / XLSX / JSON / SQL / MD)** | `db-core/src/export/{mod,formatters,xlsx}.rs` | — | — | `export_ui/{mod,xlsx}.rs`, `app_view/data_tools.rs` | `db-core` export unit tests, `ssh_it/jobs.rs` |
| **Import (CSV / JSON)** | `db-core/src/import/{mod,source,csv_source,json_source,mapping,sql,executor,types}.rs` | `db-{pg,mysql,sqlite}` | — | `import_ui/{mod,view}.rs`, `app_view/data_tools.rs` | `tests/integration/src/import_it.rs` |
| **Backup & restore (`pg_dump`/`psql`/`mysqldump`)** | `db-core/src/backup/{mod,discovery,command,progress,runner}.rs` | `db-transport` (SSH tunnel forwarding) | — | `backup_ui/{mod,state,view}.rs`, `app_view/data_tools.rs` | `tests/integration/src/backup_it.rs` |
| **EXPLAIN viewer** | `db-core/src/explain.rs` | `db-{pg,mysql,sqlite}` | `components.rs` | `explain_ui/{mod,state,view}.rs`, `app_view/tools.rs` | `tests/integration/src/explain_it.rs` |
| **ER diagram** | `db-core/src/schema.rs` | — | `er_canvas/{mod,graph,layout,geometry,state,element}.rs` | `er_ui/{mod,graph_build}.rs`, `app_view/tools.rs` | `er_canvas/tests.rs`, `er_ui/tests.rs` |
| **Schema diff** | `db-core/src/diff.rs` | `db-{pg,mysql,sqlite}/src/metadata.rs` | — | `diff_ui/mod.rs`, `app_view/tools.rs` | `tests/integration/src/diff_it.rs` |
| **Session / lock monitor** | `db-core/src/monitor.rs` | `db-{pg,mysql,sqlite}` | — | `monitor_ui/{mod,view}.rs`, `app_view/tools.rs` | `tests/integration/src/monitor_it.rs` |

---

## 4. Crate-by-Crate Index

### `crates/db-core` — Sans-I/O core, storage, and domain engines
- `src/session.rs` (`Q1`), `src/edit_queue.rs` (`Q2`), `src/connection.rs` (`Q3`) — pure state machines (`step(state, input) -> (state, Vec<Effect>)`).
- `src/storage.rs` — columnar `ColumnData`, `ResultPage`, `CellKind`, memory accounting.
- `src/driver.rs` — `DbEngine`, `SslMode`, `NamedParam`, `DbDriver` / session contracts.
- `src/schema.rs` — indexed in-memory `SchemaCache` (databases, schemas, tables, views, functions, columns, FKs, privileges).
- `src/explain.rs`, `src/diff.rs`, `src/monitor.rs` — pure parsers/models for EXPLAIN plans, schema diffs, and session monitors.
- `src/export/`, `src/import/`, `src/backup/` — streaming formatters (CSV/JSON/SQL/MD/XLSX), CSV/JSON import pipeline, and native `pg_dump`/`psql`/`pg_restore`/`mysqldump` discovery & runner.

### `crates/db-sql` — Pure SQL analysis & formatting
- `src/lexer.rs` — incremental per-line lexer (`B1`, handles `/* */`, `'...'`, `$$...$$`, `:param`, `${ident}`).
- `src/splitter.rs` — multi-statement splitter & `B2` unsafe `UPDATE`/`DELETE` without top-level `WHERE` detector.
- `src/params.rs` — `B3` dialect identifier quoting & `B4` `:name -> ?` / `$N` parameter mapping.
- `src/autocomplete.rs` — contextual table/alias/column completion over partial SQL.
- `src/formatter.rs`, `src/dialect.rs` — SQL formatter and PostgreSQL/MySQL/SQLite dialect helpers.

### `crates/db-transport` — Network & SSH transport
- `src/lib.rs` — `Transport` trait and `DirectTransport`.
- `src/ssh/{mod,tunnel,keys,agent}.rs` — pure-Rust `russh` (`ring` crypto) multi-hop SSH tunnel, OpenSSH & PuTTY `.ppk` key parsing, Windows Pageant & OpenSSH agent providers, mandatory host-key callback.

### `crates/db-pg`, `crates/db-mysql`, `crates/db-sqlite` — Engine drivers
- Each crate implements `session.rs` (streaming execution, cancel, TX), `decoder.rs` (wire value → `ColumnData`; PG also has `binary_text.rs` & `interpreter.rs`), `metadata.rs` (catalog & privilege loading), `ddl.rs` (object DDL generation), and `params.rs` (bound parameter encoding).

### `crates/ui-kit` — Design system & custom GPUI elements
- `src/tokens.rs` — `ThemeTokens` (Linear-inspired dark palette, typography, spacing, radii, semantic badge colors).
- `src/icon.rs` — 38 monochrome outline vector icons rendered via GPUI `PathBuilder::stroke` (zero external assets).
- `src/components.rs` — `button_base`, `button_with_icon`, `icon_button`, `segmented_well`, `segmented_item`, `kbd_hint`, `status_pill`, `kind_pill`, `section_header`, `panel_header`, `empty_state`, `empty_state_with_icon`.
- `src/editor/` — rope-backed (`ropey`) `SqlEditorState` + `SqlEditorElement` + incremental syntax highlighting.
- `src/grid/` — 90 fps 2D-virtualized `VirtualGridState` + `VirtualGridElement` (inline edit overlay, FK links, memory warning/cap).
- `src/virtual_tree.rs` — O(1) virtualized schema tree for 10,000+ tables.
- `src/er_canvas/` — pan/zoom/drag ER diagram canvas with LOD and deterministic layout.
- `src/perf.rs` — `IDB_PERF` lightweight timing recorder.

### `crates/app` (`invoke-db` / `invoke_db_app`) — Desktop binary & views
- `src/main.rs` — GPUI bootstrap and window creation.
- `src/app_view.rs` — root `InvokeDbView`: state, runtime events, profile forms, keyboard routing.
- `src/app_view/{chrome,sidebar,workspace,table_tab,menu,palette,commands}.rs` — the visible shell.
- `src/grid_panel/result_source.rs` — which table a typed result comes from; PostgreSQL asks the server (`search_path`), never assumes `public`.
- `src/app_view/{tools,data_tools}.rs` — wiring for EXPLAIN/ER/Diff/Monitor and Import/Export/Backup jobs.
- `src/runtime.rs` — Tokio background actor processing `RuntimeCommand` and emitting `RuntimeEvent`.
- `src/profiles.rs`, `src/credentials.rs`, `src/ssh_tunnels.rs`, `src/schema_tree.rs` — profile persistence, Windows Credential Manager integration, shared SSH tunnel registry, schema tree flattening.
- Feature UI modules: `editor_tab/`, `grid_panel/`, `history/`, `param_ui/`, `ssh_ui/`, `export_ui/`, `import_ui/`, `backup_ui/`, `explain_ui/`, `er_ui/`, `diff_ui/`, `monitor_ui/`.

### `tests/`, `specs/`, `scripts/`
- `tests/conformance/` — replays `specs/traces/*.itf.json` against `db-core` (`Q1`, `Q2`, `Q3`).
- `tests/integration/` — live integration suites for PostgreSQL, MySQL, SQLite, SSH, Import, Backup, EXPLAIN, Diff, Monitor, and Params.
- `specs/quint/` & `specs/bend/` — formal models (`Q1`–`Q3`, `B1`–`B4`), ITF traces (`specs/traces/`), and [specs/VERIFICATION.md](specs/VERIFICATION.md).
- `scripts/it-docker.ps1` & `scripts/perf-fixtures.ps1` — local container harness (PostgreSQL 17, MySQL 8.4, OpenSSH) and 10k-table / 1M-row perf fixtures.

---

## 5. Verification, Commands & Performance Budgets

- **Run the app:**
  - Development: `cargo run -p invoke-db`
  - Release: `cargo run --release -p invoke-db`
  - With perf telemetry in status bar: `$env:IDB_PERF="1"; cargo run --release -p invoke-db`
- **Fast crate iteration:** `cargo check -p <crate>` / `cargo test -p <crate>`
- **Build profile:** rely on the dev profile in the root `Cargo.toml`; do not override debug info or incremental per command (each change forces a rebuild).
- **Workspace quality gate (zero warnings):**
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace --exclude integration` (all unit + Quint conformance tests, no Docker needed)
- **Live integration tests (PostgreSQL + MySQL + SQLite + SSH):**
  - Start containers: `.\scripts\it-docker.ps1 up`
  - Run full suite: `cargo test -p integration`
- **8 PRD performance targets** (tracked in [docs/V1_GATE.md](docs/V1_GATE.md)):
  1. Cold start `< 300 ms`
  2. List 10,000 tables `< 500 ms`
  3. Keystroke p99 `< 8 ms` (editor paint `< 0.9 ms` p99; total frame accepted at ~12 ms on 90 Hz)
  4. Autocomplete `< 16 ms`
  5. Time to first row `< 100 ms`
  6. Result grid scroll `90 fps`
  7. Query cancel `< 200 ms`
  8. Idle RAM `< 150 MB` working set

---

## 6. Documentation Map

Read only what is relevant to your task:
- [docs/PRD.md](docs/PRD.md) — Product scope, non-goals, performance targets, UX principles.
- [docs/PLAN.md](docs/PLAN.md) — Technical architecture and design decisions.
- [docs/PHASES.md](docs/PHASES.md) — End-to-end phase plan (Tahap V → Phase 0–8).
- [docs/V1_GATE.md](docs/V1_GATE.md) — Latest Windows v1 release gate results, perf measurements, manual UI checklist, and v1.1 backlog.
- [docs/spike-data-path.md](docs/spike-data-path.md) — Phase 0 data-path benchmark notes.
- [specs/VERIFICATION.md](specs/VERIFICATION.md) — Formal verification summary and Quint/Bend → Rust contract mapping.
