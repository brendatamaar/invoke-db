# Invoke DB — Rancangan Spike Jalur Data

Dec 4, 2026 · Referensi: [PRD.md](./PRD.md)

## Tujuan

Membuktikan secara terukur di laptop target (Windows 11, i5-12500H, 16 GB RAM, Intel Iris Xe, 90 Hz) bahwa jalur data utama Invoke DB (`tokio-postgres` → runtime tokio → channel → columnar store → GPUI custom virtualized grid) memenuhi target performa PRD sebelum arsitektur MVP dikunci.

### Kriteria Go / No-Go

| Metrik | Target PRD | Target Spike (Pass Gate) |
| --- | --- | --- |
| Cold start sampai window interaktif | `< 300 ms` | `p95 < 300 ms` (release build) |
| Baris pertama hasil query tampil (TTFR) | `< 100 ms` setelah server mulai mengirim | `p95 < 100 ms` (termasuk breakdown wire/decode/channel/paint) |
| Scroll grid virtualized | Stabil `90 fps` | `p99 ≤ 11.1 ms` per frame saat scroll cepat + streaming aktif; nol spike `> 16 ms` |
| Cancel query | `< 200 ms` | `< 200 ms` pada query `pg_sleep` maupun scan/sort berat |
| RAM saat idle | `< 150 MB` | `< 80 MB` saat idle (sisakan headroom untuk SQL editor & schema cache), turun kembali setelah Clear |
| *(Bonus)* Daftar 10.000 tabel via `pg_catalog` | `< 500 ms` setelah connect | `< 500 ms` end-to-end hingga masuk memori GPUI |

### Di luar scope spike

- Connection manager UI, penyimpanan kredensial (Windows Credential Manager), SSH tunnel.
- SQL editor, lexer, autocomplete, format SQL, multi-statement tab.
- Driver MySQL dan SQLite (cukup buktikan jalur Postgres; abstraksi driver disiapkan tipis).
- Edit inline, review SQL commit, foreign key navigation, value viewer penuh, export.
- Koneksi Postgres dibaca dari env var (`DATABASE_URL`) atau argumen CLI.

---

## Arsitektur Jalur Data

Semua I/O Postgres berjalan di runtime tokio pada dedicated OS thread. Main thread GPUI tidak pernah memblokir I/O atau menunggu lock runtime DB.

```text
┌─ GPUI Main Thread ──────────────────────────────────────────────────────────┐
│  SpikeView                                                                  │
│  ├─ SessionState  (pure state machine, siap dimodelkan di Quint)            │
│  ├─ ResultTable   (chunked columnar pages + ShapedLine viewport LRU cache)  │
│  ├─ VirtualGrid   (custom GPUI Element, bypass Taffy untuk body grid)       │
│  └─ MetricsHud    (cold start, TTFR, frame p50/p95/p99, RAM, cancel ms)     │
│                                                                             │
│  cx.spawn foreground loop: recv().await + drain try_recv() → 1x cx.notify() │
└───────────────────┬────────────────────────────────────▲────────────────────┘
     try_send()     │ DbCommand (bounded, cap 32)        │ DbEvent (bounded, cap 64)
     (non-blocking) ▼                                    │ async_channel / flume
┌─ Tokio Runtime (dedicated OS thread) ───────────────────────────────────────┐
│  CommandRouter                                                              │
│  ├─ CancelRegistry: HashMap<SessionId, (CancelToken, Arc<AtomicBool>)>      │
│  │    └─ jalur cepat: cancel tidak pernah antre di belakang Client yg sibuk │
│  └─ PgSessionActor (milik 1 Client + Connection driver task)                │
│       └─ Execute / FetchNext → decode biner → ResultPage (columnar)         │
└─────────────────────────────────────────────────────────────────────────────┘
```

### Prinsip jembatan `tokio ↔ GPUI`

1. **Event-driven, tanpa polling tiap frame.** Foreground task GPUI (`cx.spawn`) menunggu `async_channel::Receiver<DbEvent>::recv().await` yang membangunkan executor GPUI via `std::task::Waker` (0% CPU saat idle).
2. **Coalescing event di UI.** Setelah `recv().await` bangun, kuras semua event tambahan lewat `while let Ok(ev) = rx.try_recv()` di dalam satu panggilan `view.update(cx, ...)` sehingga maksimal terjadi satu `cx.notify()` per wake-up burst.
3. **Non-blocking command send.** UI selalu memakai `try_send` ke bounded command channel.
4. **Monotonic `QueryId(u64)`.** Setiap eksekusi baru menaikkan `QueryId`. Semua `DbEvent` membawa `query_id`. Event lama yang masih melayang di channel setelah cancel atau query baru langsung dibuang di O(1).

---

## Streaming Postgres (`tokio-postgres`)

### Portal vs `query_raw`

PRD menetapkan streaming memakai **server-side cursor (portal)** dengan halaman sekitar 500 baris. Ada detail protokol penting pada `tokio-postgres`:

- `Transaction::bind(&stmt, params)` dan `Transaction::query_portal(&portal, max_rows)` **wajib berada di dalam transaksi**, karena Postgres menutup portal pada batas `Sync` di luar blok transaksi.
- Agar portal tidak membocorkan state transaksi user pada `SELECT` biasa (mode auto-commit), worker membedakan:
  - **`StreamingReadOnly`:** transaksi internal `BEGIN READ ONLY` khusus untuk memegang portal; otomatis di-`ROLLBACK` begitu EOF, cancel, query baru, atau tutup tab, dan **tidak** memicu prompt "transaksi belum di-commit".
  - **`InTransaction`:** transaksi eksplisit user (akan dimodelkan penuh saat MVP).
- **Perbandingan empiris di spike:** Jalur utama memakai **Portal** (`Transaction::bind` + `query_portal`). Sediakan satu toggle kecil untuk membandingkan TTFR, perilaku memory/snapshot, dan latensi cancel terhadap `Client::query_raw()` (`RowStream` + TCP backpressure) pada dataset 1 juta baris.
- **Deteksi EOF pada `query_portal`:** Jika `rows.len() < max_rows`, stream pasti sudah EOF. Jika `rows.len() == max_rows`, masih mungkin tepat di batas akhir; fetch berikutnya yang mengembalikan 0 baris menandai EOF dan langsung me-`ROLLBACK` transaksi portal.

### Adaptive initial page untuk TTFR `< 100 ms`

- **Halaman pertama:** `INITIAL_PAGE_SIZE = 100` baris (cukup ~3× viewport, merender tabel secepat mungkin tanpa menunggu 500 baris selesai dihitung/dikirim server).
- **Halaman berikutnya:** `NEXT_PAGE_SIZE = 500` baris saat user scroll mendekati ujung data yang sudah dimuat.

### Jalur Cancel `< 200 ms`

- `CancelToken` diambil sekali saat connect (`client.cancel_token()`) dan disimpan di `CommandRouter` terpisah dari `PgSessionActor`.
- Ketika `DbCommand::Cancel { query_id }` diterima:
  1. Set flag `AtomicBool` ke `true`. Jika portal sedang idle menunggu scroll berikutnya, actor langsung menutup portal & `ROLLBACK` (`< 1 ms`).
  2. Jika `query_portal` sedang aktif menunggu server, `CommandRouter` langsung men-spawn `cancel_token.cancel_query(NoTls)` pada tokio runtime agar paket `CancelRequest` terkirim out-of-band seketika.
  3. Catatan forward-compatibility v1 (SSH tunnel): nanti `cancel_query` cukup diganti ke `cancel_query_raw(ssh_channel, tls)` di lapisan transport tanpa mengubah state machine.

---

## Storage Columnar & Lazy Formatting

PRD: *"Data disimpan per kolom; format teks hanya untuk sel yang terlihat."*

Hindari `Vec<Vec<String>>` agar tidak memicu jutaan alokasi kecil dan fragmentasi memori. Gunakan **Chunked Columnar Pages**:

```rust
pub struct ColumnMeta {
    pub name: SharedString,
    pub type_name: SharedString,
    pub oid: u32,
}

pub struct ResultPage {
    pub row_count: usize,
    pub columns: Vec<ColumnData>, // panjang == jumlah kolom
}

pub struct NullBitmap(Vec<u64>); // 1 bit per baris (500 baris = 64 byte)

pub enum ColumnData {
    Bool      { values: Vec<u8>, nulls: NullBitmap },
    Int16     { values: Vec<i16>, nulls: NullBitmap },
    Int32     { values: Vec<i32>, nulls: NullBitmap },
    Int64     { values: Vec<i64>, nulls: NullBitmap },
    Float32   { values: Vec<f32>, nulls: NullBitmap },
    Float64   { values: Vec<f64>, nulls: NullBitmap },
    Timestamp { micros: Vec<i64>, nulls: NullBitmap },
    Uuid      { values: Vec<[u8; 16]>, nulls: NullBitmap },
    // Flat buffer ala Arrow: 500 string = 1 alokasi heap
    Text      { bytes: Vec<u8>, offsets: Vec<u32>, nulls: NullBitmap },
    Bytes     { bytes: Vec<u8>, offsets: Vec<u32>, nulls: NullBitmap },
}
```

### Keunggulan desain ini

- **Zero-copy handoff:** Worker tokio mengisi `ResultPage` di thread background lalu mengirim ownership-nya lewat channel ke GPUI.
- **Append O(1) tanpa realokasi data lama:** GPUI hanya melakukan `pages.push(page)`. Lookup `(row_idx, col_idx)` tetap O(1) (page 0 = 100 baris, page `1..N` = 500 baris).
- **Fallback decoder aman:** Tipe Postgres selain daftar inti (mis. `numeric`, `jsonb`, enum, array) dibaca melalui custom `FromSql` raw-bytes/text fallback ke `ColumnData::Text` agar query apa pun tidak gagal decode.
- **Lazy & bounded cell formatting:**
  - Format teks hanya dijalankan untuk sel di dalam viewport aktif (`visible_rows × visible_cols`).
  - Teks panjang (mis. JSON 50 KB) dipotong sebelum text shaping (maks ~128–256 karakter untuk preview grid, `\n` diganti `↵`).
  - `Bytes` (BLOB) hanya memformat ringkasan seperti `[BLOB 14.2 KB]`.

---

## Custom Virtualized Grid di GPUI (90 fps, Mouse-First)

Dibangun sendiri tanpa library komponen eksternal:

1. **Custom GPUI `Element` untuk body grid.**
   - Menghindari membangun ~400–500 nested `div()` per frame yang membebani Taffy layout.
   - Implementasi langsung `request_layout`, `prepaint`, dan `paint`:
     - **Virtualisasi 2D:**
       - Vertikal: tinggi baris seragam (`ROW_HEIGHT = 26.0` px) → `start_row..end_row` dalam O(1).
       - Horizontal: prefix-sum lebar kolom (`col_offsets: Vec<f32>`) → binary search `start_col..end_col`.
     - **Direct quad painting:** `window.paint_quad` untuk zebra stripe, hover row, selection highlight, dan gridline.
2. **Cache `ShapedLine` berukuran viewport.**
   - Text shaping (`window.text_system().shape_line`) adalah titik terpanas saat scroll.
   - Simpan LRU cache kecil (~1.000 entri) dengan key `(row_idx, col_idx, col_width_px)` → `ShapedLine`.
   - Saat scroll 1–3 baris, >90% sel yang tetap di layar di-paint ulang langsung dari cache.
   - Resize kolom hanya meng-invalidate entri kolom tersebut.
3. **Prefetch berbasis jarak scroll.**
   - Saat scroll atau paint, jika `!eof && !fetch_in_flight && (loaded_rows.saturating_sub(visible_end_row)) < 200`, kirim `DbCommand::FetchNext { query_id, limit: 500 }`.
4. **Interaksi mouse-first minimal di spike:**
   - Scroll wheel vertikal dan `Shift + wheel` horizontal.
   - Scrollbar vertikal & horizontal yang bisa di-drag (drag ke bawah memicu prefetch lanjutan).
   - Drag batas header kolom untuk resize.
   - Hover baris & klik sel (verifikasi hit-testing koordinat langsung).
   - Toolbar aksi spike: `Run 1M`, `Run Slow (pg_sleep)`, `Run Heavy Sort`, `Cancel`, `Bench 10k Tables`, `Clear`.

---

## State Machine Protokol (Fondasi Quint & Conformance Test)

State machine dipisahkan ke modul murni (`protocol.rs`) tanpa dependensi `tokio` maupun `gpui`, agar setelah spike lulus bisa langsung dimodelkan di Quint dan diuji lewat conformance test.

```rust
pub enum SessionState {
    Idle,
    Executing { query_id: QueryId },
    Streaming {
        query_id: QueryId,
        loaded_rows: usize,
        fetch_in_flight: bool,
        eof: bool,
    },
    Cancelling { query_id: QueryId },
}
```

### Invariant inti

1. `fetch_in_flight == true` hanya boleh terjadi pada state `Streaming { eof: false, .. }`.
2. Maksimal 1 permintaan `FetchNext` aktif per sesi pada satu waktu.
3. `DbEvent` dengan `query_id != active_query_id` tidak pernah mengubah `SessionState` atau `ResultTable`.
4. Perintah `Cancel` dari `Executing` atau `Streaming` selalu bertransisi ke `Cancelling` dan dijamin berakhir di `Idle` (termasuk bila server keburu mengirim EOF/Error saat cancel berlangsung — tidak boleh deadlock).
5. `Clear` atau eksekusi query baru selalu melepaskan seluruh `ResultPage` dan mengosongkan `ShapedLine` cache.

---

## Dataset Uji & Instrumentasi Benchmark

### Dataset (`scripts/seed_bench.sql`)

1. **`bench_1m` (1.000.000 baris, 12 kolom):**
   - Campuran `bigint`, `int`, `double precision`, `boolean`, `timestamptz`, `uuid`, `text`, `numeric`, `jsonb` (sebagian besar kecil + sebagian 20–50 KB), `bytea`, dengan ~15% `NULL`.
2. **Skenario Cancel:**
   - Skenario A (idle/blocking): `SELECT pg_sleep(30);`
   - Skenario B (CPU/sort berat): `SELECT a, md5(a::text) FROM generate_series(1, 20_000_000) a ORDER BY 2;`
3. **`bench_10k_tables` (opsional):**
   - 10.000 tabel kosong dalam satu schema untuk mengukur query `pg_catalog` (`pg_class` + `pg_namespace`).

### Instrumentasi bawaan (`metrics.rs`)

- **Cold start:** `Instant::now()` pada baris pertama `main()` sampai frame pertama selesai `paint()`.
- **TTFR breakdown:** catat timestamp `t_cmd_sent`, `t_first_page_wire`, `t_decode_done`, `t_gpui_painted`.
- **Frame time:** ring buffer 300 frame terakhir → hitung `p50`, `p95`, `p99`, `max` (ms) + jumlah dropped frames (`> 11.1 ms`).
- **Cancel latency:** `t_cancel_click` → `t_cancelled_painted`.
- **Memory Windows:** `GetProcessMemoryInfo` (via crate `windows`) untuk Working Set dan Private Usage — dicatat saat idle, setelah stream 100k baris, dan setelah Clear.
- Output ditampilkan di HUD tipis di pojok layar sekaligus bisa diekspor ke log/stdout untuk rekap hasil uji.

---

## Struktur Modul & Tahap Pengerjaan

Satu crate binary dengan batas modul ketat agar kompilasi di Windows cepat namun tetap bersih untuk dipecah menjadi workspace pada fase MVP:

```text
spike/
├─ Cargo.toml                 # gpui (pin sama dgn Invoke Git), tokio, tokio-postgres, async-channel, windows
├─ scripts/seed_bench.sql     # generator bench_1m + bench_10k_tables
└─ src/
   ├─ main.rs                 # ukur cold start, init GPUI + spawn thread tokio
   ├─ protocol.rs             # DbCommand, DbEvent, QueryId, SessionState (pure + unit test)
   ├─ storage.rs              # ResultPage, ColumnData, NullBitmap, lazy cell formatter
   ├─ pg_worker.rs            # tokio runtime, CommandRouter, CancelRegistry, portal streaming
   ├─ grid.rs                 # custom GPUI Element (2D virtualized + ShapedLine LRU + mouse)
   └─ metrics.rs              # frame-time histogram, TTFR timer, Windows memory sampler
```

### Urutan implementasi

1. **Tahap 1 — Skeleton & Baseline:** Window GPUI kosong + thread tokio + HUD metrik. Verifikasi cold start `< 300 ms` dan RAM idle baseline.
2. **Tahap 2 — Jalur Data Headless (`protocol.rs`, `storage.rs`, `pg_worker.rs`):** Portal streaming (`100` → `500` baris), jalur cancel terpisah, unit test state machine, dan benchmark CLI headless (ukur wire + decode + channel tanpa UI).
3. **Tahap 3 — Custom Virtualized Grid (`grid.rs`):** 2D virtualization, `ShapedLine` LRU cache, mouse wheel/scrollbar/column resize, prefetch trigger.
4. **Tahap 4 — Stress Test & Evaluasi:** Jalankan semua skenario di laptop target (1M rows scroll, JSON/BLOB besar, cancel A & B, drop/clear RAM, 10k `pg_catalog`), catat angka aktual, dan putuskan penyesuaian sebelum masuk MVP.

---

## Catatan Pinning GPUI

Sesuai mitigasi risiko di [PRD.md](./PRD.md), versi GPUI pada spike ini harus **dipin sama persis dengan Invoke Git** (baik git `rev` repo Zed maupun versi crates.io yang sedang dipakai di Invoke Git) agar API, perilaku rendering Windows (DirectX/Blade), dan pola komponen kustom tetap 100% konsisten antar kedua produk.

---

## Hasil Uji Aktual & Keputusan: **GO**

Diuji pada laptop target (Windows 11, PostgreSQL 17.12 lokal, `release` build `invoke-db-spike`, `gpui 0.2.2`, `tokio-postgres 0.7.19`):

| Metrik | Target PRD | Hasil Aktual | Status |
| --- | --- | --- | --- |
| Cold start sampai window interaktif | `< 300 ms` | **`257.16–285.45 ms`** | **PASS** *(margin tipis ~15–40 ms; jaga zero blocking I/O sebelum first paint)* |
| Daftar 10.000 tabel (`pg_catalog`) | `< 500 ms` | **`20.36 ms`** (10.001 tabel) | **PASS (24.5× lebih cepat)** |
| Baris pertama hasil query tampil (TTFR) | `< 100 ms` | **`13.10 ms`** (GUI penuh, 1M rows) · **`2.26 ms`** (headless Portal) | **PASS (7.6× lebih cepat)** |
| Scroll grid virtualized | Stabil `90 fps` (`≤ 11.1 ms`) | **`p50 2.97 ms` · `p95 4.03 ms` · `p99 4.59 ms` · `max 8.95 ms` · `drop90Hz: 0`** (204.600 baris / 410 halaman) | **PASS (>2× headroom)** |
| Cancel query | `< 200 ms` | `pg_sleep(30)`: **`133.57 ms`** · `heavy sort 20M`: **`46.99 ms`** | **PASS** |
| RAM saat idle | `< 150 MB` | **`WS 59.2 MB`** (headless: `WS 8.9 MB`) | **PASS** |

### Keputusan Arsitektur yang Terkunci dari Spike

1. **Streaming Postgres memakai Portal (`BEGIN READ ONLY` + `Transaction::bind` + `query_portal`):**
   - Portal (`2.26 ms` first page, `24.69 ms` untuk 10.100 baris) vs `query_raw` (`0.56 ms` / `14.35 ms`). Keduanya jauh di bawah `< 100 ms`, dan Portal jauh lebih bersih untuk pagination demand-driven serta cancel tanpa bergantung pada TCP backpressure.
   - Halaman awal adaptif `100` baris → halaman berikutnya `500` baris menjaga TTFR tetap di belasan ms.
2. **Custom GPUI `Element` + `ShapedLine` viewport cache (termasuk cache nomor baris):**
   - Bypass Taffy untuk body grid terbukti menjaga `p99 = 4.59 ms` dan `0` dropped frames di 90 Hz bahkan pada >200 ribu baris aktif.
3. **Chunked Columnar Storage (`ResultPage` + `NullBitmap` + Arrow-style flat buffer):**
   - Decode 100 baris × 12 kolom hanya `0.04–0.06 ms`; 204.600 baris (termasuk payload JSON 20 KB & BLOB 4 KB) hanya memakai ~`126 MB` RAM tambahan (~`615 byte/baris`).
   - Untuk MVP, perlu batas/peringatan memori bila user men-scroll hingga jutaan baris penuh.
4. **Temuan konkurensi langsung masuk spesifikasi Quint:**
   - Saat `CommandRouter` mengirim `CancelToken` out-of-band sekaligus meneruskan `DbCommand::Cancel` ke `session_actor`, sempat terjadi pengiriman `QueryCancelled` ganda.
   - **Invariant wajib di Quint & conformance test:** setiap `QueryId` maksimal menghasilkan **tepat satu** terminal event (`EOF | QueryCancelled | QueryError`), dan seluruh event dengan `query_id != active_query_id` diabaikan.
5. **Disiplin Cold Start `< 300 ms`:**
   - Karena inisialisasi GPUI + DirectX di Windows sendiri memakan ~250–280 ms, MVP tidak boleh menjalankan I/O disk, baca Credential Manager, atau koneksi jaringan secara sinkron sebelum frame pertama selesai di-paint.

