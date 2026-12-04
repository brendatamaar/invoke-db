use std::error::Error;
use std::fmt::Write;

use postgres_types::{FromSql, Type};
use tokio_postgres::{Column, Row};

/// Metadata satu kolom hasil query.
#[derive(Debug, Clone)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub oid: u32,
}

/// Klasifikasi semantik sel untuk styling & perataan di grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    Null,
    Bool,
    Number,
    Text,
    Blob,
}

/// Bitmap NULL padat: 1 bit per baris (500 baris hanya 64 byte).
#[derive(Debug, Clone, Default)]
pub struct NullBitmap {
    words: Vec<u64>,
    len: usize,
}

impl NullBitmap {
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            words: Vec::with_capacity(rows.div_ceil(64)),
            len: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, is_null: bool) {
        let word_idx = self.len / 64;
        let bit_idx = self.len % 64;
        if word_idx == self.words.len() {
            self.words.push(0);
        }
        if is_null {
            self.words[word_idx] |= 1u64 << bit_idx;
        }
        self.len += 1;
    }

    #[inline]
    pub fn is_null(&self, idx: usize) -> bool {
        debug_assert!(idx < self.len);
        (self.words[idx / 64] & (1u64 << (idx % 64))) != 0
    }
}

/// Penyimpanan columnar per halaman (chunk).
#[derive(Debug)]
pub enum ColumnData {
    Bool {
        values: Vec<u8>,
        nulls: NullBitmap,
    },
    Int16 {
        values: Vec<i16>,
        nulls: NullBitmap,
    },
    Int32 {
        values: Vec<i32>,
        nulls: NullBitmap,
    },
    Int64 {
        values: Vec<i64>,
        nulls: NullBitmap,
    },
    Float32 {
        values: Vec<f32>,
        nulls: NullBitmap,
    },
    Float64 {
        values: Vec<f64>,
        nulls: NullBitmap,
    },
    /// Mikrosekon sejak epoch Postgres (2000-01-01 00:00:00 UTC).
    Timestamp {
        micros: Vec<i64>,
        is_tz: bool,
        nulls: NullBitmap,
    },
    Uuid {
        values: Vec<[u8; 16]>,
        nulls: NullBitmap,
    },
    /// Flat string buffer ala Arrow: 500 string = 1 alokasi heap.
    Text {
        bytes: Vec<u8>,
        offsets: Vec<u32>,
        nulls: NullBitmap,
    },
    /// Flat bytea buffer: di grid hanya merender ringkasan ukuran.
    Bytes {
        bytes: Vec<u8>,
        offsets: Vec<u32>,
        nulls: NullBitmap,
    },
}

/// Satu halaman hasil streaming yang dikirim zero-copy dari tokio → GPUI.
#[derive(Debug)]
pub struct ResultPage {
    pub row_count: usize,
    pub columns: Vec<ColumnData>,
}

/// Kontainer tabel hasil di sisi GPUI: append O(1) per halaman tanpa realokasi data lama.
#[derive(Debug, Default)]
pub struct ResultTable {
    pub columns: Vec<ColumnMeta>,
    pages: Vec<ResultPage>,
    page_row_starts: Vec<usize>,
    total_rows: usize,
}

impl ResultTable {
    pub fn clear(&mut self) {
        self.columns.clear();
        self.pages.clear();
        self.page_row_starts.clear();
        self.total_rows = 0;
    }

    pub fn set_schema(&mut self, columns: Vec<ColumnMeta>) {
        self.clear();
        self.columns = columns;
    }

    pub fn push_page(&mut self, page: ResultPage) {
        if page.row_count == 0 {
            return;
        }
        self.page_row_starts.push(self.total_rows);
        self.total_rows += page.row_count;
        self.pages.push(page);
    }

    #[inline]
    pub fn row_count(&self) -> usize {
        self.total_rows
    }

    #[inline]
    pub fn col_count(&self) -> usize {
        self.columns.len()
    }

    #[inline]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Format teks sel secara lazy hanya untuk sel yang terlihat di viewport.
    /// Memotong teks panjang dan mengganti newline agar aman untuk `ShapedLine` GPUI.
    pub fn format_cell_preview(
        &self,
        row: usize,
        col: usize,
        out: &mut String,
        max_chars: usize,
    ) -> CellKind {
        out.clear();
        if row >= self.total_rows || col >= self.columns.len() {
            return CellKind::Null;
        }
        let page_idx = match self.page_row_starts.binary_search(&row) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let local_row = row - self.page_row_starts[page_idx];
        let Some(column) = self.pages[page_idx].columns.get(col) else {
            return CellKind::Null;
        };

        match column {
            ColumnData::Bool { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                out.push_str(if values[local_row] != 0 { "true" } else { "false" });
                CellKind::Bool
            }
            ColumnData::Int16 { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let _ = write!(out, "{}", values[local_row]);
                CellKind::Number
            }
            ColumnData::Int32 { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let _ = write!(out, "{}", values[local_row]);
                CellKind::Number
            }
            ColumnData::Int64 { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let _ = write!(out, "{}", values[local_row]);
                CellKind::Number
            }
            ColumnData::Float32 { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let _ = write!(out, "{}", values[local_row]);
                CellKind::Number
            }
            ColumnData::Float64 { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let _ = write!(out, "{:.4}", values[local_row]);
                CellKind::Number
            }
            ColumnData::Timestamp {
                micros,
                is_tz,
                nulls,
            } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                format_pg_timestamp(micros[local_row], *is_tz, out);
                CellKind::Text
            }
            ColumnData::Uuid { values, nulls } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                format_uuid(&values[local_row], out);
                CellKind::Text
            }
            ColumnData::Text {
                bytes,
                offsets,
                nulls,
            } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let start = offsets[local_row] as usize;
                let end = offsets[local_row + 1] as usize;
                let s = std::str::from_utf8(&bytes[start..end]).unwrap_or("<invalid utf8>");
                sanitize_and_truncate(s, max_chars, out);
                CellKind::Text
            }
            ColumnData::Bytes {
                bytes: _,
                offsets,
                nulls,
            } => {
                if nulls.is_null(local_row) {
                    out.push_str("NULL");
                    return CellKind::Null;
                }
                let size = (offsets[local_row + 1] - offsets[local_row]) as usize;
                if size >= 1024 {
                    let _ = write!(out, "[BLOB {:.1} KB]", size as f64 / 1024.0);
                } else {
                    let _ = write!(out, "[BLOB {} B]", size);
                }
                CellKind::Blob
            }
        }
    }
}

/// Ganti `\n`/`\r`/`\t` agar satu baris dan potong sesuai batas karakter (wajib untuk `shape_line` GPUI).
pub fn sanitize_and_truncate(s: &str, max_chars: usize, out: &mut String) {
    let mut count = 0usize;
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if count >= max_chars {
            out.push('…');
            return;
        }
        match ch {
            '\n' => out.push('↵'),
            '\r' => {}
            '\t' => out.push(' '),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
        count += 1;
    }
}

/// Zero-copy raw wire slice decoder untuk `tokio-postgres` (menerima semua OID).
struct RawPgBytes<'a>(&'a [u8]);

impl<'a> FromSql<'a> for RawPgBytes<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(RawPgBytes(raw))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Ekstrak metadata kolom dari slice `tokio_postgres::Column`.
pub fn columns_meta_from_pg(cols: &[Column]) -> Vec<ColumnMeta> {
    cols.iter()
        .map(|c| ColumnMeta {
            name: c.name().to_string(),
            type_name: c.type_().name().to_string(),
            oid: c.type_().oid(),
        })
        .collect()
}

#[derive(Clone, Copy)]
enum DecoderKind {
    Bool,
    Int16,
    Int32,
    Int64,
    Float32,
    Float64,
    Timestamp { is_tz: bool },
    Uuid,
    Numeric,
    Jsonb,
    Bytea,
    TextFallback,
}

fn classify_pg_type(ty: &Type) -> DecoderKind {
    match *ty {
        Type::BOOL => DecoderKind::Bool,
        Type::INT2 => DecoderKind::Int16,
        Type::INT4 => DecoderKind::Int32,
        Type::INT8 => DecoderKind::Int64,
        Type::FLOAT4 => DecoderKind::Float32,
        Type::FLOAT8 => DecoderKind::Float64,
        Type::TIMESTAMP => DecoderKind::Timestamp { is_tz: false },
        Type::TIMESTAMPTZ => DecoderKind::Timestamp { is_tz: true },
        Type::UUID => DecoderKind::Uuid,
        Type::NUMERIC => DecoderKind::Numeric,
        Type::JSONB => DecoderKind::Jsonb,
        Type::BYTEA => DecoderKind::Bytea,
        _ => DecoderKind::TextFallback,
    }
}

/// Decode sekumpulan `tokio_postgres::Row` langsung ke `ResultPage` columnar (zero per-cell String alloc).
pub fn decode_pg_rows(rows: &[Row], col_types: &[Type]) -> ResultPage {
    let row_count = rows.len();
    let kinds: Vec<DecoderKind> = col_types.iter().map(classify_pg_type).collect();

    let mut columns: Vec<ColumnData> = kinds
        .iter()
        .map(|kind| match kind {
            DecoderKind::Bool => ColumnData::Bool {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Int16 => ColumnData::Int16 {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Int32 => ColumnData::Int32 {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Int64 => ColumnData::Int64 {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Float32 => ColumnData::Float32 {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Float64 => ColumnData::Float64 {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Timestamp { is_tz } => ColumnData::Timestamp {
                micros: Vec::with_capacity(row_count),
                is_tz: *is_tz,
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Uuid => ColumnData::Uuid {
                values: Vec::with_capacity(row_count),
                nulls: NullBitmap::with_capacity(row_count),
            },
            DecoderKind::Bytea => {
                let mut offsets = Vec::with_capacity(row_count + 1);
                offsets.push(0);
                ColumnData::Bytes {
                    bytes: Vec::with_capacity(row_count * 32),
                    offsets,
                    nulls: NullBitmap::with_capacity(row_count),
                }
            }
            DecoderKind::Numeric | DecoderKind::Jsonb | DecoderKind::TextFallback => {
                let mut offsets = Vec::with_capacity(row_count + 1);
                offsets.push(0);
                ColumnData::Text {
                    bytes: Vec::with_capacity(row_count * 32),
                    offsets,
                    nulls: NullBitmap::with_capacity(row_count),
                }
            }
        })
        .collect();

    let mut scratch = String::with_capacity(64);

    for row in rows {
        for (col_idx, (kind, col_data)) in kinds.iter().zip(columns.iter_mut()).enumerate() {
            let raw_opt: Option<RawPgBytes<'_>> = row.try_get(col_idx).unwrap_or(None);
            let raw = raw_opt.map(|r| r.0);

            match (kind, col_data) {
                (DecoderKind::Bool, ColumnData::Bool { values, nulls }) => match raw {
                    Some(b) if !b.is_empty() => {
                        values.push(b[0]);
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Int16, ColumnData::Int16 { values, nulls }) => match raw {
                    Some(b) if b.len() == 2 => {
                        values.push(i16::from_be_bytes([b[0], b[1]]));
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Int32, ColumnData::Int32 { values, nulls }) => match raw {
                    Some(b) if b.len() == 4 => {
                        values.push(i32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Int64, ColumnData::Int64 { values, nulls }) => match raw {
                    Some(b) if b.len() == 8 => {
                        values.push(i64::from_be_bytes([
                            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                        ]));
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Float32, ColumnData::Float32 { values, nulls }) => match raw {
                    Some(b) if b.len() == 4 => {
                        values.push(f32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0.0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Float64, ColumnData::Float64 { values, nulls }) => match raw {
                    Some(b) if b.len() == 8 => {
                        values.push(f64::from_be_bytes([
                            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                        ]));
                        nulls.push(false);
                    }
                    _ => {
                        values.push(0.0);
                        nulls.push(true);
                    }
                },
                (DecoderKind::Timestamp { .. }, ColumnData::Timestamp { micros, nulls, .. }) => {
                    match raw {
                        Some(b) if b.len() == 8 => {
                            micros.push(i64::from_be_bytes([
                                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                            ]));
                            nulls.push(false);
                        }
                        _ => {
                            micros.push(0);
                            nulls.push(true);
                        }
                    }
                }
                (DecoderKind::Uuid, ColumnData::Uuid { values, nulls }) => match raw {
                    Some(b) if b.len() == 16 => {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(b);
                        values.push(arr);
                        nulls.push(false);
                    }
                    _ => {
                        values.push([0u8; 16]);
                        nulls.push(true);
                    }
                },
                (
                    DecoderKind::Bytea,
                    ColumnData::Bytes {
                        bytes,
                        offsets,
                        nulls,
                    },
                ) => match raw {
                    Some(b) => {
                        bytes.extend_from_slice(b);
                        offsets.push(bytes.len() as u32);
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(bytes.len() as u32);
                        nulls.push(true);
                    }
                },
                (
                    DecoderKind::Jsonb,
                    ColumnData::Text {
                        bytes,
                        offsets,
                        nulls,
                    },
                ) => match raw {
                    Some(b) => {
                        // Format biner JSONB Postgres diawali 1 byte versi (0x01) lalu teks UTF-8 JSON
                        let slice = if b.first() == Some(&1) { &b[1..] } else { b };
                        bytes.extend_from_slice(slice);
                        offsets.push(bytes.len() as u32);
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(bytes.len() as u32);
                        nulls.push(true);
                    }
                },
                (
                    DecoderKind::Numeric,
                    ColumnData::Text {
                        bytes,
                        offsets,
                        nulls,
                    },
                ) => match raw {
                    Some(b) => {
                        scratch.clear();
                        decode_pg_numeric_binary(b, &mut scratch);
                        bytes.extend_from_slice(scratch.as_bytes());
                        offsets.push(bytes.len() as u32);
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(bytes.len() as u32);
                        nulls.push(true);
                    }
                },
                (
                    DecoderKind::TextFallback,
                    ColumnData::Text {
                        bytes,
                        offsets,
                        nulls,
                    },
                ) => match raw {
                    Some(b) => {
                        if std::str::from_utf8(b).is_ok() {
                            bytes.extend_from_slice(b);
                        } else {
                            scratch.clear();
                            let _ = write!(scratch, "\\x");
                            for byte in b.iter().take(64) {
                                let _ = write!(scratch, "{:02x}", byte);
                            }
                            if b.len() > 64 {
                                scratch.push('…');
                            }
                            bytes.extend_from_slice(scratch.as_bytes());
                        }
                        offsets.push(bytes.len() as u32);
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(bytes.len() as u32);
                        nulls.push(true);
                    }
                },
                _ => unreachable!(),
            }
        }
    }

    ResultPage { row_count, columns }
}

/// Format UUID 16-byte ke bentuk standar `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub fn format_uuid(bytes: &[u8; 16], out: &mut String) {
    let _ = write!(
        out,
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    );
}

/// Format Postgres binary timestamp (micros sejak 2000-01-01) menjadi ISO-8601 tanpa dependensi chrono.
pub fn format_pg_timestamp(pg_micros: i64, is_tz: bool, out: &mut String) {
    // 2000-01-01 adalah 10957 hari setelah Unix epoch (1970-01-01)
    const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;
    let secs_from_pg = pg_micros.div_euclid(1_000_000);
    let micros = pg_micros.rem_euclid(1_000_000);
    let unix_secs = PG_EPOCH_UNIX_SECS + secs_from_pg;

    let days = unix_secs.div_euclid(86_400);
    let sod = unix_secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    let (year, month, day) = civil_from_days(days);
    if micros == 0 {
        let _ = write!(
            out,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            year, month, day, hour, minute, second
        );
    } else {
        let _ = write!(
            out,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}",
            year, month, day, hour, minute, second, micros
        );
    }
    if is_tz {
        out.push('Z');
    }
}

/// Algoritma Howard Hinnant: konversi jumlah hari sejak 1970-01-01 ke (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Decode Postgres binary `NUMERIC` (base-10000 digits) ke string desimal.
pub fn decode_pg_numeric_binary(raw: &[u8], out: &mut String) {
    if raw.len() < 8 {
        out.push_str("<numeric?>");
        return;
    }
    let ndigits = u16::from_be_bytes([raw[0], raw[1]]) as usize;
    let weight = i16::from_be_bytes([raw[2], raw[3]]) as i32;
    let sign = u16::from_be_bytes([raw[4], raw[5]]);
    let dscale = u16::from_be_bytes([raw[6], raw[7]]) as usize;

    match sign {
        0xC000 => {
            out.push_str("NaN");
            return;
        }
        0xD000 => {
            out.push_str("Infinity");
            return;
        }
        0xF000 => {
            out.push_str("-Infinity");
            return;
        }
        0x4000 => out.push('-'),
        _ => {}
    }

    if raw.len() < 8 + ndigits * 2 {
        out.push_str("<numeric?>");
        return;
    }

    let digit = |i: usize| -> u16 {
        let off = 8 + i * 2;
        u16::from_be_bytes([raw[off], raw[off + 1]])
    };

    // Bagian integer
    if weight < 0 || ndigits == 0 {
        out.push('0');
    } else {
        for i in 0..=(weight as usize) {
            let d = if i < ndigits { digit(i) } else { 0 };
            if i == 0 {
                let _ = write!(out, "{}", d);
            } else {
                let _ = write!(out, "{:04}", d);
            }
        }
    }

    // Bagian fraksi
    if dscale > 0 {
        out.push('.');
        let mut frac = String::with_capacity(dscale + 4);
        let first_frac_group = (weight + 1).max(0) as usize;
        // Nol di awal jika weight < -1
        if weight < -1 {
            let zero_groups = (-weight - 1) as usize;
            for _ in 0..zero_groups {
                frac.push_str("0000");
                if frac.len() >= dscale {
                    break;
                }
            }
        }
        let mut idx = first_frac_group;
        while frac.len() < dscale {
            let d = if idx < ndigits { digit(idx) } else { 0 };
            let _ = write!(frac, "{:04}", d);
            idx += 1;
        }
        out.push_str(&frac[..dscale]);
    }
}

/// Generator halaman sintetis (12 kolom, tipe identik dengan `bench_1m`) untuk uji pipeline tanpa server Postgres.
pub fn mock_schema() -> Vec<ColumnMeta> {
    vec![
        ColumnMeta { name: "id".into(), type_name: "int8".into(), oid: 20 },
        ColumnMeta { name: "code".into(), type_name: "int4".into(), oid: 23 },
        ColumnMeta { name: "ratio".into(), type_name: "float8".into(), oid: 701 },
        ColumnMeta { name: "is_active".into(), type_name: "bool".into(), oid: 16 },
        ColumnMeta { name: "created_at".into(), type_name: "timestamptz".into(), oid: 1184 },
        ColumnMeta { name: "trace_id".into(), type_name: "uuid".into(), oid: 2950 },
        ColumnMeta { name: "title".into(), type_name: "text".into(), oid: 25 },
        ColumnMeta { name: "category".into(), type_name: "text".into(), oid: 25 },
        ColumnMeta { name: "amount".into(), type_name: "numeric".into(), oid: 1700 },
        ColumnMeta { name: "payload".into(), type_name: "jsonb".into(), oid: 3802 },
        ColumnMeta { name: "raw_blob".into(), type_name: "bytea".into(), oid: 17 },
        ColumnMeta { name: "notes".into(), type_name: "text".into(), oid: 25 },
    ]
}

pub fn generate_mock_page(start_id: usize, count: usize) -> ResultPage {
    let mut ids = Vec::with_capacity(count);
    let mut ids_null = NullBitmap::with_capacity(count);
    let mut codes = Vec::with_capacity(count);
    let mut codes_null = NullBitmap::with_capacity(count);
    let mut ratios = Vec::with_capacity(count);
    let mut ratios_null = NullBitmap::with_capacity(count);
    let mut actives = Vec::with_capacity(count);
    let mut actives_null = NullBitmap::with_capacity(count);
    let mut ts = Vec::with_capacity(count);
    let mut ts_null = NullBitmap::with_capacity(count);
    let mut uuids = Vec::with_capacity(count);
    let mut uuids_null = NullBitmap::with_capacity(count);

    let mut title_b = Vec::with_capacity(count * 48);
    let mut title_o = Vec::with_capacity(count + 1);
    title_o.push(0);
    let mut title_n = NullBitmap::with_capacity(count);

    let mut cat_b = Vec::with_capacity(count * 10);
    let mut cat_o = Vec::with_capacity(count + 1);
    cat_o.push(0);
    let mut cat_n = NullBitmap::with_capacity(count);

    let mut amt_b = Vec::with_capacity(count * 12);
    let mut amt_o = Vec::with_capacity(count + 1);
    amt_o.push(0);
    let mut amt_n = NullBitmap::with_capacity(count);

    let mut json_b = Vec::with_capacity(count * 80);
    let mut json_o = Vec::with_capacity(count + 1);
    json_o.push(0);
    let mut json_n = NullBitmap::with_capacity(count);

    let mut blob_b = Vec::with_capacity(count * 24);
    let mut blob_o = Vec::with_capacity(count + 1);
    blob_o.push(0);
    let mut blob_n = NullBitmap::with_capacity(count);

    let mut notes_b = Vec::with_capacity(count * 32);
    let mut notes_o = Vec::with_capacity(count + 1);
    notes_o.push(0);
    let mut notes_n = NullBitmap::with_capacity(count);

    let cats = ["orders", "invoices", "ledger", "inventory", "audit", "sessions"];
    let mut scratch = String::with_capacity(128);

    // 2026-01-01 00:00:00 UTC dalam mikrosekon sejak 2000-01-01
    let base_pg_micros: i64 = (26 * 365 + 7) * 86_400 * 1_000_000;

    for i in 0..count {
        let g = (start_id + i + 1) as u64;
        ids.push(g as i64);
        ids_null.push(false);

        if g % 7 == 0 {
            codes.push(0);
            codes_null.push(true);
        } else {
            codes.push((g % 100_000) as i32);
            codes_null.push(false);
        }

        if g % 11 == 0 {
            ratios.push(0.0);
            ratios_null.push(true);
        } else {
            ratios.push(((g as f64) * 1.6180339887) % 1000.0);
            ratios_null.push(false);
        }

        if g % 13 == 0 {
            actives.push(0);
            actives_null.push(true);
        } else {
            actives.push((g % 2 == 0) as u8);
            actives_null.push(false);
        }

        if g % 17 == 0 {
            ts.push(0);
            ts_null.push(true);
        } else {
            ts.push(base_pg_micros + (g as i64) * 1_000_000);
            ts_null.push(false);
        }

        if g % 19 == 0 {
            uuids.push([0u8; 16]);
            uuids_null.push(true);
        } else {
            let mut u = [0u8; 16];
            u[0..8].copy_from_slice(&g.to_be_bytes());
            u[8..16].copy_from_slice(&(g.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes());
            uuids.push(u);
            uuids_null.push(false);
        }

        scratch.clear();
        let _ = write!(scratch, "Record #{} — Invoke DB Streaming Benchmark", g);
        title_b.extend_from_slice(scratch.as_bytes());
        title_o.push(title_b.len() as u32);
        title_n.push(false);

        if g % 7 == 6 {
            cat_o.push(cat_b.len() as u32);
            cat_n.push(true);
        } else {
            cat_b.extend_from_slice(cats[(g % 6) as usize].as_bytes());
            cat_o.push(cat_b.len() as u32);
            cat_n.push(false);
        }

        if g % 9 == 0 {
            amt_o.push(amt_b.len() as u32);
            amt_n.push(true);
        } else {
            scratch.clear();
            let cents = g % 9_999_999;
            let _ = write!(scratch, "{}.{:02}", cents / 100, cents % 100);
            amt_b.extend_from_slice(scratch.as_bytes());
            amt_o.push(amt_b.len() as u32);
            amt_n.push(false);
        }

        if g % 8 == 0 {
            json_o.push(json_b.len() as u32);
            json_n.push(true);
        } else if g % 500 == 0 {
            // Simulasi payload JSON besar (~20 KB)
            scratch.clear();
            let _ = write!(scratch, "{{\"row\":{},\"kind\":\"large\",\"data\":\"", g);
            json_b.extend_from_slice(scratch.as_bytes());
            for _ in 0..400 {
                json_b.extend_from_slice(b"invoke-db-large-json-payload-segment-0123456789/");
            }
            json_b.extend_from_slice(b"\"}");
            json_o.push(json_b.len() as u32);
            json_n.push(false);
        } else {
            scratch.clear();
            let status = if g % 3 == 0 { "paid" } else { "pending" };
            let _ = write!(
                scratch,
                "{{\"row\":{},\"status\":\"{}\",\"tags\":[\"pg\",\"gpui\"]}}",
                g, status
            );
            json_b.extend_from_slice(scratch.as_bytes());
            json_o.push(json_b.len() as u32);
            json_n.push(false);
        }

        if g % 10 == 0 {
            blob_o.push(blob_b.len() as u32);
            blob_n.push(true);
        } else if g % 250 == 0 {
            blob_b.extend(std::iter::repeat_n(0xABu8, 4096));
            blob_o.push(blob_b.len() as u32);
            blob_n.push(false);
        } else {
            blob_b.extend_from_slice(&g.to_be_bytes());
            blob_b.extend_from_slice(&g.to_le_bytes());
            blob_o.push(blob_b.len() as u32);
            blob_n.push(false);
        }

        if g % 6 == 0 {
            notes_o.push(notes_b.len() as u32);
            notes_n.push(true);
        } else if g % 25 == 0 {
            notes_b.extend_from_slice(b"Baris pertama catatan\nBaris kedua dengan newline\nBaris ketiga");
            notes_o.push(notes_b.len() as u32);
            notes_n.push(false);
        } else {
            scratch.clear();
            let _ = write!(scratch, "Catatan singkat baris {}", g);
            notes_b.extend_from_slice(scratch.as_bytes());
            notes_o.push(notes_b.len() as u32);
            notes_n.push(false);
        }
    }

    ResultPage {
        row_count: count,
        columns: vec![
            ColumnData::Int64 { values: ids, nulls: ids_null },
            ColumnData::Int32 { values: codes, nulls: codes_null },
            ColumnData::Float64 { values: ratios, nulls: ratios_null },
            ColumnData::Bool { values: actives, nulls: actives_null },
            ColumnData::Timestamp { micros: ts, is_tz: true, nulls: ts_null },
            ColumnData::Uuid { values: uuids, nulls: uuids_null },
            ColumnData::Text { bytes: title_b, offsets: title_o, nulls: title_n },
            ColumnData::Text { bytes: cat_b, offsets: cat_o, nulls: cat_n },
            ColumnData::Text { bytes: amt_b, offsets: amt_o, nulls: amt_n },
            ColumnData::Text { bytes: json_b, offsets: json_o, nulls: json_n },
            ColumnData::Bytes { bytes: blob_b, offsets: blob_o, nulls: blob_n },
            ColumnData::Text { bytes: notes_b, offsets: notes_o, nulls: notes_n },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_bitmap_across_word_boundaries() {
        let mut bm = NullBitmap::with_capacity(130);
        for i in 0..130 {
            bm.push(i % 7 == 0);
        }
        for i in 0..130 {
            assert_eq!(bm.is_null(i), i % 7 == 0);
        }
    }

    #[test]
    fn numeric_binary_decoding() {
        // 12345.67 => ndigits=3, weight=1, sign=0, dscale=2, digits=[1, 2345, 6700]
        let raw: Vec<u8> = [3u16, 1u16, 0u16, 2u16, 1u16, 2345u16, 6700u16]
            .into_iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        let mut out = String::new();
        decode_pg_numeric_binary(&raw, &mut out);
        assert_eq!(out, "12345.67");

        // -0.0050 => ndigits=1, weight=-1, sign=0x4000, dscale=4, digits=[50]
        let raw_neg: Vec<u8> = [1u16, (-1i16) as u16, 0x4000u16, 4u16, 50u16]
            .into_iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        out.clear();
        decode_pg_numeric_binary(&raw_neg, &mut out);
        assert_eq!(out, "-0.0050");
    }

    #[test]
    fn pg_timestamp_epoch_formatting() {
        let mut out = String::new();
        format_pg_timestamp(0, true, &mut out);
        assert_eq!(out, "2000-01-01 00:00:00Z");

        out.clear();
        format_pg_timestamp(86_400_000_000 + 500_000, false, &mut out);
        assert_eq!(out, "2000-01-02 00:00:00.500000");
    }

    #[test]
    fn result_table_multi_page_lookup_and_truncation() {
        let mut tbl = ResultTable::default();
        tbl.set_schema(mock_schema());
        tbl.push_page(generate_mock_page(0, 100));
        tbl.push_page(generate_mock_page(100, 500));
        assert_eq!(tbl.row_count(), 600);

        let mut buf = String::new();
        assert_eq!(tbl.format_cell_preview(0, 0, &mut buf, 128), CellKind::Number);
        assert_eq!(buf, "1");

        assert_eq!(tbl.format_cell_preview(100, 0, &mut buf, 128), CellKind::Number);
        assert_eq!(buf, "101");

        // Baris ke-25 (index 24) punya newline pada notes -> harus diganti ↵ tanpa \n
        tbl.format_cell_preview(24, 11, &mut buf, 128);
        assert!(!buf.contains('\n'));
        assert!(buf.contains('↵'));

        // Baris ke-500 (index 499) punya JSON 20KB -> harus terpotong dengan '…'
        tbl.format_cell_preview(499, 9, &mut buf, 64);
        assert!(buf.ends_with('…'));
        assert!(buf.chars().count() <= 65);
    }
}
