# Invoke DB — PRD

Dec 4, 2026 · @brendatama

## Ringkasan

Invoke DB adalah DB client native untuk Windows, dibangun dengan Rust + GPUI, sebagai alternatif DBeaver yang cepat. Produk ketiga di Invoke Family setelah Invoke Git dan Invoke API.

Tiga masalah DBeaver yang diselesaikan, berurutan menurut prioritas:

1. **Startup lambat.** Aplikasi butuh waktu lama sebelum bisa dipakai.
2. **Loading tabel lambat di schema besar.** Schema browser tersendat saat schema berisi ribuan tabel.
3. **SQL editor tersendat.** Mengetik query dan highlight nama tabel dari schema terasa lag.

## Tujuan dan non-goals

**Tujuan**

- Lebih cepat dari DBeaver di tiga titik di atas, dibuktikan dengan target performa terukur (lihat bagian Target performa).
- Mencakup alur kerja harian: buka koneksi, jelajahi schema, tulis query, lihat dan edit data, export.
- Aman untuk database kantor: UI mengikuti grant di DB, kredensial tidak pernah tersimpan di file.
- Dikembangkan dengan state machine dan verifikasi formal seperti Invoke Git.

**Non-goals**

- Fitur AI (NL→SQL, explain query, MCP server). Ditunda sampai produk inti jadi.
- Integrasi dengan produk Invoke lain.
- Saved snippets. Penggunaan ulang query ditangani oleh query history dan file `.sql`.
- Export XLSX di MVP.
- macOS dan Linux.
- Command palette keyboard. UI mouse-first seperti Invoke Git.

## Pengguna, platform, lisensi

| Aspek | Keputusan |
| --- | --- |
| Pengguna | Solo developer dan tim; pengguna pertama adalah pembuatnya sendiri (dogfooding untuk pekerjaan kantor) |
| Platform | Windows-only, sama seperti Invoke Git |
| Lisensi | Open source; tier berbayar dibahas setelah v1 |
| Stack | Rust + GPUI, desktop-only |
| Design system | Diturunkan dari design tokens Invoke Git; gaya UI terinspirasi Linear |
| Repo | Repo sendiri (multi-repo, bukan monorepo) |
| Lingkungan test | Laptop Windows 11: i5-12500H, 16 GB RAM, Intel Iris Xe, layar 60/90 Hz |

## Scope rilis

MVP mendukung Postgres, MySQL dan SQLite. Oracle dan SQL Server menyusul setelah v1.

| Fitur | MVP | v1 | Setelah v1 |
| --- | --- | --- | --- |
| Connection manager (koneksi langsung, termasuk via VPN) | ✓ | | |
| Schema browser | ✓ | | |
| SQL editor dengan autocomplete | ✓ | | |
| Result grid, edit inline dengan review sebelum commit | ✓ | | |
| Cancel query | ✓ | | |
| Query history | ✓ | | |
| Navigasi foreign key | ✓ | | |
| Value viewer (JSON, teks panjang, BLOB) | ✓ | | |
| Lihat DDL, format SQL | ✓ | | |
| Multiple statement dan result tabs | ✓ | | |
| Open/save file `.sql` | ✓ | | |
| Export CSV, JSON, SQL `INSERT`, Markdown | ✓ | | |
| SSH tunnel | | ✓ | |
| Parameter `:nama` dan substitusi `${nama}` | | ✓ | |
| ER diagram | | ✓ | |
| Schema diff/compare | | ✓ | |
| Import data | | ✓ | |
| Monitoring session dan lock | | ✓ | |
| EXPLAIN / query plan viewer | | ✓ | |
| Backup/restore (`pg_dump`, `mysqldump`) | | ✓ | |
| Export XLSX | | ✓ | |
| Oracle, SQL Server | | | ✓ |
| Fitur AI | | | ✓ |

## Kebutuhan fungsional

### Koneksi

- Profil koneksi untuk Postgres, MySQL dan SQLite. Tidak ada koneksi otomatis saat aplikasi dibuka.
- MVP: koneksi langsung. Akses lewat VPN ditangani oleh OS, jadi tidak butuh fitur khusus.
- Lapisan transport dirancang bisa diganti (langsung atau tunnel), supaya SSH bisa ditambahkan di v1 tanpa bongkar ulang.
- SSH tunnel (v1):
  - Autentikasi password, key file (dengan passphrase), dan agent (Pageant serta OpenSSH agent bawaan Windows).
  - Jump host, bisa lebih dari satu hop.
  - Satu SSH connection per profil, dipakai bersama oleh semua sesi lewat channel terpisah.
  - Verifikasi host wajib: prompt fingerprint saat pertama connect, tanpa opsi bypass.
  - Port lokal untuk tunnel dipilih otomatis.
  - Format key yang didukung (OpenSSH, PuTTY `.ppk`) diputuskan saat v1.

### Sesi

- Satu sesi per tab SQL editor, dengan transaksi terisolasi.
- Satu koneksi khusus metadata per profil untuk schema browser dan schema cache.
- Sesi dibuka saat tab pertama kali menjalankan query.
- Menutup tab dengan transaksi terbuka memunculkan prompt commit atau rollback.
- Indikator jumlah koneksi aktif per profil.
- Tidak ada mode shared session di MVP; dievaluasi saat dogfooding bila batas koneksi server tertabrak.

### Schema browser

- Tree database → schema → tabel/view/fungsi, virtualized.
- Metadata dimuat async dan bertahap; UI tidak pernah menunggu metadata selesai.
- Lihat DDL dari objek mana pun.

### SQL editor

- Highlight keyword, string, komentar, dan nama tabel/kolom dari schema cache.
- Autocomplete kontekstual: tabel setelah `FROM`/`JOIN`, kolom sesuai alias di statement aktif.
- Autocomplete dan highlight tidak pernah mengakses jaringan saat mengetik.
- Format SQL.
- Jalankan statement di kursor, seleksi, atau semua statement; hasil tiap statement di tab terpisah.
- Cancel query yang sedang berjalan.
- Konfirmasi sebelum menjalankan `UPDATE`/`DELETE` tanpa `WHERE`.
- Open/save file `.sql`. Pasangan path file → koneksi disimpan di state aplikasi, tidak ditulis ke file. Saat file pertama kali dibuka, user memilih koneksinya sekali.

### Result grid

- Virtualized, data di-stream per halaman saat user scroll.
- Edit inline: perubahan masuk antrean pending, lalu user meninjau SQL yang akan dijalankan sebelum commit.
- Navigasi foreign key: klik nilai FK untuk lompat ke baris yang dirujuk.
- Value viewer untuk JSON/JSONB, teks panjang dan BLOB.

### Parameter (v1)

- Bind parameter `:nama` untuk nilai, dikirim lewat prepared statement. Di MySQL dipetakan ke `?` posisional.
- Substitusi `${nama}` untuk nama tabel/kolom, di-quote otomatis sebagai identifier sesuai dialek. Diberi warna highlight berbeda dari `:nama`.
- Form muncul saat eksekusi: daftar parameter, toggle NULL, preview SQL final. Nilai terakhir diingat per tab.
- Lexer mengabaikan parameter di dalam string dan komentar, dan membedakan `:nama` dari cast Postgres `::type`.

### Query history

- Dicatat per koneksi, bisa dicari.
- Penyimpanan nilai parameter bisa di-toggle per koneksi, default mati.

### Export

- Format: CSV (dengan opsi BOM supaya Excel membaca UTF-8 dengan benar), JSON, SQL `INSERT`, Markdown table.
- Sumber: hasil query atau tabel dari schema browser.

## Keamanan dan kredensial

UI mengikuti grant di DB. Grant hanya penanda di UI; server DB tetap yang memutuskan.

| DB | Sumber grant | Perilaku UI |
| --- | --- | --- |
| Postgres | `has_table_privilege`, `has_column_privilege` (sudah memperhitungkan role inheritance) | Edit, insert, delete di grid dimatikan tanpa privilege yang sesuai |
| MySQL | `information_schema.TABLE_PRIVILEGES`, `COLUMN_PRIVILEGES`, `USER_PRIVILEGES` | Sama |
| SQLite | Tidak ada sistem permission | File yang tidak bisa ditulis dibuka read-only |

- Error "permission denied" dari server ditangani dengan rapi, karena RLS Postgres dan trigger tidak terbaca dari grant.
- Password DB dan passphrase SSH disimpan di Windows Credential Manager (lewat crate `windows` langsung), tidak pernah di file config.
- Per koneksi, user memilih "simpan" atau "selalu tanya".
- Edit di grid selalu melewati review SQL sebelum commit.
- `UPDATE` dan `DELETE` tanpa `WHERE` yang diketik langsung di editor memunculkan dialog konfirmasi sebelum dijalankan, termasuk bila user punya grant penuh.

## Target performa

Semua target diukur di laptop test (i5-12500H, Iris Xe, 90 Hz) dan dipasang sebagai benchmark sejak awal.

| Area | Target |
| --- | --- |
| Cold start sampai window interaktif | < 300 ms |
| Daftar tabel schema 10.000 tabel | < 500 ms setelah connect |
| Latency keystroke di editor | < 8 ms p99 (satu frame 90 Hz = 11 ms) |
| Popup autocomplete | < 16 ms |
| Baris pertama hasil query tampil | < 100 ms setelah server mulai mengirim |
| Scroll grid | Stabil 90 fps |
| Cancel query | < 200 ms |
| RAM saat idle | < 150 MB |

## Arsitektur teknis

Semua I/O database berjalan di runtime tokio terpisah; UI hanya membaca schema cache dan menerima event lewat channel.

```
┌─ UI · GPUI, main thread ──────────────────────────────────────────┐
│  SQL editor            Schema browser          Result grid        │
│  lexer per baris,      tree virtualized,       virtualized,       │
│  autocomplete dari     metadata dimuat         buffer per kolom,  │
│  cache                 bertahap                antrean edit       │
└───────────────▲────────────────────────────────────────▲──────────┘
                │ perintah ↓ / event ↑                    │ dibaca UI
┌───────────────▼───────────────────────┐   ┌────────────┴──────────┐
│ Channel UI ↔ runtime                  │   │ Schema cache          │
│ query, cancel, commit / baris, status │   │ in-memory, ber-index  │
└───────────────▲───────────────────────┘   └────────────▲──────────┘
                │                                         │ diisi async
┌───────────────▼─ Runtime DB · tokio, thread terpisah ───┴──────────┐
│  Sesi per tab           Koneksi metadata        Driver             │
│  transaksi terisolasi,  satu per profil,        tokio-postgres,    │
│  dibuka saat query      mengisi schema cache    mysql_async,       │
│  pertama                                        rusqlite (blocking)│
└───────────────┬─────────────────────────────────────────┬──────────┘
                ▼                                         ▼ ambil kredensial
┌───────────────────────────────────────┐   ┌───────────────────────┐
│ SSH tunnel (russh) · v1               │   │ Credential Manager    │
│ MVP: koneksi langsung atau via VPN    │   │ password DB,          │
└───────────────┬───────────────────────┘   │ passphrase SSH        │
                ▼                           └───────────────────────┘
┌───────────────────────────────────────┐
│ Server DB: Postgres, MySQL;           │
│ SQLite berupa file lokal              │
└───────────────────────────────────────┘
```

- **Runtime.** Executor GPUI bukan tokio, sedangkan `tokio-postgres` dan `mysql_async` membutuhkannya. Runtime tokio berjalan di thread sendiri dan berkomunikasi dengan UI lewat channel. `rusqlite` bersifat sinkron, jadi dijalankan di blocking thread.
- **Metadata.** Postgres dibaca dari `pg_catalog`, bukan `information_schema` yang lambat di schema besar. Koneksi metadata mengisi schema cache secara async.
- **Streaming hasil.** Server-side cursor (portal di Postgres, streaming result di MySQL, `step` di SQLite). Halaman awal sekitar 500 baris, sisanya saat scroll. Data disimpan per kolom; format teks hanya untuk sel yang terlihat.
- **SQL editor.** Buffer berbasis rope. Lexer SQL ditulis sendiri dan dijalankan ulang per baris yang berubah. Autocomplete memakai analisis token pada statement aktif, bukan parser penuh, karena SQL yang sedang diketik hampir selalu belum lengkap. Tidak memakai Tree-sitter atau LSP.
- **SSH.** `russh` (pure Rust), masuk v1. Satu SSH connection per profil, satu channel per sesi.

## Strategi verifikasi

Pendekatannya sama dengan Invoke Git: Quint sebagai model, Bend sebagai "law", ditambah conformance test dan integration test. Referensinya model formal dan DB sungguhan (Postgres, MySQL, SQLite).

Kandidat yang dimodelkan:

- **Lifecycle sesi.** Idle → Executing → InTransaction, dengan mode auto/manual commit, cancel, dan koneksi putus.
- **Lifecycle koneksi dan tunnel.** Invariant: tunnel tidak boleh ditutup selama masih ada sesi aktif di profil itu. Bagian tunnel dimodelkan saat SSH masuk di v1.
- **Antrean perubahan pending di grid.** Invariant: SQL yang ditinjau user sama persis dengan yang dijalankan saat commit; rollback mengembalikan grid ke state server.
- **Penutupan tab.** Tab dengan transaksi terbuka tidak bisa tertutup tanpa commit atau rollback.

Kandidat law di Bend:

- Lexer: tokenisasi ulang per baris menghasilkan token yang sama dengan tokenisasi penuh.
- Quoting identifier untuk `${nama}`: hasil quote selalu terbaca sebagai satu identifier di dialeknya.
- Pemetaan `:nama` ke `?` posisional di MySQL mempertahankan urutan dan jumlah parameter.

Integration test menjalankan Postgres, MySQL dan SQLite sungguhan, dan lewat SSH tunnel mulai v1.

## Pertanyaan terbuka dan risiko

**Pertanyaan terbuka**

Tidak ada untuk saat ini.

**Risiko**

| Risiko | Dampak | Mitigasi |
| --- | --- | --- |
| SQL editor buatan sendiri (text layout, IME, undo) lebih besar dari perkiraan | Jadwal MVP mundur | Pelajari editor gpui-component sebagai referensi; batasi cakupan ke lexer + highlight + autocomplete |
| GPUI masih berkembang, API bisa berubah | Kerja ulang saat upgrade | Pin versi GPUI yang sama dengan Invoke Git |
| Bridge executor GPUI dan runtime tokio | Bug konkurensi, UI tersendat | Pola channel tunggal antara UI dan runtime DB, dimodelkan di Quint |
| Driver Oracle bergantung Oracle Instant Client | Distribusi dan instalasi rumit | Sudah ditunda ke setelah v1 |
| Celah antara model dan kode (sudah terasa di Invoke Git) | Bug lolos meski model benar | Conformance test yang menjalankan trace model terhadap kode |
