# Invoke DB — v1 Release Gate (Windows)

Dec 7, 2026 · Referensi: [PRD.md](./PRD.md) · [PHASES.md](./PHASES.md)

## Ringkasan

| Area | Status |
| --- | --- |
| Build, clippy, test | Lulus di Windows |
| Integration test hidup (PG, MySQL, SQLite, SSH) | Lulus dua kali berturut-turut, 0 skip |
| 8 target performa PRD | 7 lulus, 1 diterima (keystroke) |
| Pengecekan UI di jendela asli | Sebagian besar selesai, sisanya di bawah |
| Paket rilis | Belum diputuskan |

Rencana: rilis **beta** (`1.0.0-beta.1`) lebih dulu. Versi belum dinaikkan, belum ada tag.

## Lingkungan

- Laptop target: i5-12500H, Intel Iris Xe, 16 GB, Windows 11 build 26300, panel 2880x1800 (60 / 90 Hz), skala 200%.
- Rust 1.100.0 (`x86_64-pc-windows-msvc`), Visual Studio 17.14.
- Container: Kiri 0.3.0. PostgreSQL 17, MySQL 8.4, OpenSSH (`scripts/it-docker.ps1`).
- Client asli Windows: `pg_dump` / `psql` / `pg_restore` 17.12, `mysqldump` 8.4.9.

## Hasil test (commit `1941c56`)

| | Run 1 | Run 2 |
| --- | --- | --- |
| Suite | 25 | 25 |
| Lulus | 673 | 673 |
| Gagal / ignored / skip | 0 / 0 / 0 | 0 / 0 / 0 |

`cargo clippy --workspace --all-targets` tanpa peringatan. `cargo build --release` berhasil.

Catatan:

- Image sshd dipakai ulang dari build sebelumnya karena Docker Hub tidak terjangkau dari container runtime (isi `scripts/it-sshd` tidak berubah).
- **Build Linux belum diverifikasi** sejak perubahan-perubahan gate ini.

## Performa

Diukur dengan `IDB_PERF` pada build release di commit `e2c0bcf`, **sebelum** perbaikan UI dan dekoder tipe PostgreSQL di bawah. Median / p99.

| # | Target PRD | Hasil | Status |
| --- | --- | --- | --- |
| 1 | Cold start < 300 ms | 214,290 / 224,008 dan 211,595 / 218,868 ms (n=10 per batch) | Lulus |
| 2 | Daftar 10.000 tabel < 500 ms | PG 228,733 / 252,939 ms; MySQL 228,423 / 244,475 ms | Lulus |
| 3 | Keystroke p99 < 8 ms | 90 Hz: 6,835 / 11,886 ms (tanpa koneksi), 6,736 / 12,543 ms (10.000 tabel). 60 Hz: 9,149 / 17,287 dan 9,647 / 17,953 ms | **Diterima** |
| 4 | Autocomplete < 16 ms | 90 Hz: 0,007 / 9,884 ms, maks 11,144 (n=465) | Lulus |
| 5 | Baris pertama < 100 ms | PG 2,869 / 4,575 ms; MySQL eksekusi pertama 1,167 / 1,807 ms | Lulus (lihat catatan) |
| 6 | Scroll grid stabil 90 fps | PG interval 11,121 / 14,213 ms, rata-rata 89,18 fps; MySQL 11,124 / 13,735 ms, 89,09 fps. 7 frame > 16 ms dari 709 / 708 | Lulus |
| 7 | Cancel < 200 ms | 90 Hz: PG 12,462 / 27,817 ms; MySQL 8,305 / 20,640 ms. SQLite 0,155 / 0,258 ms | Lulus |
| 8 | RAM idle < 150 MB | Working set 98,9 / 99,1 MB (1 profil, 10.000 tabel); private working set 63,6 MB; commit 194,0 MB | Lulus (working set) |

Catatan:

- Target 2 dan 4 awalnya jauh lebih lambat (daftar tabel 584,466 ms; autocomplete median sekitar 9,6 ms) dan sudah diperbaiki.
- Target 2 mengukur load dan pembangunan UI, tanpa waktu render GPU.
- Target 3: biaya menggambar editor sendiri p99 0,449–0,882 ms. Sisanya diperkirakan menunggu vsync (penjadwalan frame GPUI); belum diselidiki.
- Target 5: menjalankan ulang query MySQL saat hasil 1 juta baris sebelumnya masih terbuka memakan 174,018 / 257,625 ms (n=10). Ditunda ke v1.1.

## Pengecekan UI

Diuji dengan mouse dan keyboard di jendela asli; hasil tulis diverifikasi di server.

Berjalan:

- Profil PG / MySQL / SQLite: buat, simpan, tetap ada setelah dibuka lagi, tanpa auto-connect, prompt password *Always Ask*.
- Editor: ketik, highlight, Run, Run All, Enter, panah, Ctrl+Z / Ctrl+Y; popup autocomplete dengan keyboard dan klik.
- Grid: scroll dan paging, cancel, edit sel lalu Review SQL dan Commit; Delete Row sampai tahap review, lalu Rollback Local.
- Export CSV, XLSX, JSON, SQL `INSERT` (dimuat ulang identik), Markdown.
- Import CSV dan JSON.
- Backup plain dan custom; restore custom (isi identik dengan sebelum tabel dihapus).
- SSH tunnel: simpan profil, prompt host key (fingerprint sama dengan server), password SSH, query terbukti datang dari server SSH.
- EXPLAIN (estimate dan analyze), ER diagram, Monitor (blocker dan Terminate), Schema Diff, History, lihat DDL.

**Belum diuji di jendela:**

- Insert Row, commit penghapusan baris, edit sel pada MySQL dan SQLite.
- Restore plain SQL (`psql`) dan restore MySQL.
- Navigasi foreign key, value viewer, open / save `.sql`, Format SQL, form parameter `:nama` / `${nama}`.
- SSH dengan key file, jump host, Pageant, dan agent OpenSSH Windows (key file dan 2 hop punya test otomatis; agent Windows belum pernah diuji hidup).
- Rasa ketik dan kehalusan scroll menurut pemakaian sehari-hari.

## Bug yang diperbaiki selama gate

| Bug | Test otomatis |
| --- | --- |
| Profil tanpa SSH tidak bisa disimpan | Ada |
| Editor dan grid tidak menerima keyboard | Tidak ada |
| Cancel pada hasil berhalaman yang sedang diam menggantung | Ada |
| Profil SQLite meminta password | Tidak ada |
| Cancel dan tool query antre di belakang query yang berjalan; sesi job tidak dihitung; password *Always Ask* tidak dipakai ulang | Ada |
| Popup autocomplete mengabaikan keyboard dan muncul jauh dari kursor | Ada (logika tombol) |
| Edit sel tidak menerima ketikan; grid menampilkan data lama setelah commit | Sebagian (syarat muat ulang) |
| Klik dan ketikan tembus dari dialog ke editor | Tidak ada |
| Konfirmasi restore berada di luar layar | Tidak ada |
| Form koneksi dengan SSH tidak bisa digulir sampai Save | Tidak ada |
| `time`, `interval`, `inet`, array, range, dan tipe PostgreSQL lain tampil sebagai byte mentah, termasuk di export | Ada (dibandingkan dengan server) |

Ditambah perbaikan harness Windows (`it-docker.ps1`, fixture perf).

## Keterbatasan yang diketahui

Diputuskan untuk v1.1:

- Eksekusi ulang MySQL setelah hasil besar belum habis (lihat target 5).
- Schema diff MySQL belum lengkap.

Diusulkan untuk v1.1:

- Tab "SQLite" di form koneksi terpotong; checkbox SSH hampir tak terlihat saat mati.
- Ctrl+A tidak berfungsi di kolom form; path panjang meluber dari kolom export.
- Grid belum bisa dinavigasi dengan panah; klik nomor baris tidak memilih baris.
- Undo di editor per karakter.
- Daftar koneksi memotong kartu terakhir (bisa digulir).
- Status bar kadang tertinggal di "Executing…".
- Tree SQLite tidak menyegar setelah DDL dan menampilkan database ganda.
- Teks dan badge di Explain Analyze bertumpuk.
- `profiles.json` dengan BOM ditolak.
- Dump dari `pg_dump` 17 tidak bisa di-restore ke server PostgreSQL 16.
- PostgreSQL: `money` tampil tanpa simbol mata uang; tipe `reg*` tampil sebagai OID.
- MySQL: `BIT` tampil sebagai `[BLOB n B]`.

## Sebelum rilis beta

1. Putuskan paket. Usulan: zip portabel + SHA-256, tanpa code signing.
2. Tautkan runtime C++ secara statis: exe saat ini membutuhkan `VCRUNTIME140.dll`.
3. Naikkan versi ke `1.0.0-beta.1`, build release, tag `v1.0.0-beta.1`, tandai pre-release.
4. Push commit dan tag.
