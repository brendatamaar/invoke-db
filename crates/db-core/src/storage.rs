//! Columnar result storage, dense `NullBitmap`, `ResultPage`, `ResultTable`,
//! and lazy bounded cell formatting (promoted from `spike/src/storage.rs` and
//! decoupled from engine-specific drivers and UI toolkits).

use std::fmt::Write;
use std::mem::size_of;

use serde::{Deserialize, Serialize};

/// Metadata for a single result-set column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub type_oid: u32,
}

/// Semantic cell classification for grid styling and alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CellKind {
    Null,
    Bool,
    Number,
    Text,
    Blob,
}

/// Dense NULL bitmap: 1 bit per row (500 rows = 64 bytes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
        idx < self.len && (self.words[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn null_count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn memory_bytes(&self) -> usize {
        self.words.capacity() * size_of::<u64>()
    }
}

/// Columnar storage for a single column inside one `ResultPage`.
#[derive(Debug, Clone, PartialEq)]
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
    /// Microseconds since Postgres epoch (2000-01-01 00:00:00 UTC).
    Timestamp {
        micros: Vec<i64>,
        is_tz: bool,
        nulls: NullBitmap,
    },
    Uuid {
        values: Vec<[u8; 16]>,
        nulls: NullBitmap,
    },
    /// Flat Arrow-style UTF-8 buffer: one heap allocation per page.
    Text {
        bytes: Vec<u8>,
        offsets: Vec<u32>,
        nulls: NullBitmap,
    },
    /// Flat binary buffer; grid renders compact `[BLOB ...]` summaries.
    Bytes {
        bytes: Vec<u8>,
        offsets: Vec<u32>,
        nulls: NullBitmap,
    },
}

impl ColumnData {
    pub fn new_bool(capacity: usize) -> Self {
        Self::Bool {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_int16(capacity: usize) -> Self {
        Self::Int16 {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_int32(capacity: usize) -> Self {
        Self::Int32 {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_int64(capacity: usize) -> Self {
        Self::Int64 {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_float32(capacity: usize) -> Self {
        Self::Float32 {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_float64(capacity: usize) -> Self {
        Self::Float64 {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_timestamp(capacity: usize, is_tz: bool) -> Self {
        Self::Timestamp {
            micros: Vec::with_capacity(capacity),
            is_tz,
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_uuid(capacity: usize) -> Self {
        Self::Uuid {
            values: Vec::with_capacity(capacity),
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_text(capacity: usize) -> Self {
        let mut offsets = Vec::with_capacity(capacity + 1);
        offsets.push(0);
        Self::Text {
            bytes: Vec::with_capacity(capacity * 16),
            offsets,
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn new_bytes(capacity: usize) -> Self {
        let mut offsets = Vec::with_capacity(capacity + 1);
        offsets.push(0);
        Self::Bytes {
            bytes: Vec::with_capacity(capacity * 16),
            offsets,
            nulls: NullBitmap::with_capacity(capacity),
        }
    }

    pub fn push_bool(&mut self, value: Option<bool>) {
        let Self::Bool { values, nulls } = self else {
            panic!("push_bool called on non-Bool ColumnData");
        };
        match value {
            Some(v) => {
                values.push(u8::from(v));
                nulls.push(false);
            }
            None => {
                values.push(0);
                nulls.push(true);
            }
        }
    }

    pub fn push_i16(&mut self, value: Option<i16>) {
        let Self::Int16 { values, nulls } = self else {
            panic!("push_i16 called on non-Int16 ColumnData");
        };
        values.push(value.unwrap_or(0));
        nulls.push(value.is_none());
    }

    pub fn push_i32(&mut self, value: Option<i32>) {
        let Self::Int32 { values, nulls } = self else {
            panic!("push_i32 called on non-Int32 ColumnData");
        };
        values.push(value.unwrap_or(0));
        nulls.push(value.is_none());
    }

    pub fn push_i64(&mut self, value: Option<i64>) {
        let Self::Int64 { values, nulls } = self else {
            panic!("push_i64 called on non-Int64 ColumnData");
        };
        values.push(value.unwrap_or(0));
        nulls.push(value.is_none());
    }

    pub fn push_f32(&mut self, value: Option<f32>) {
        let Self::Float32 { values, nulls } = self else {
            panic!("push_f32 called on non-Float32 ColumnData");
        };
        values.push(value.unwrap_or(0.0));
        nulls.push(value.is_none());
    }

    pub fn push_f64(&mut self, value: Option<f64>) {
        let Self::Float64 { values, nulls } = self else {
            panic!("push_f64 called on non-Float64 ColumnData");
        };
        values.push(value.unwrap_or(0.0));
        nulls.push(value.is_none());
    }

    pub fn push_timestamp(&mut self, pg_micros: Option<i64>) {
        let Self::Timestamp { micros, nulls, .. } = self else {
            panic!("push_timestamp called on non-Timestamp ColumnData");
        };
        micros.push(pg_micros.unwrap_or(0));
        nulls.push(pg_micros.is_none());
    }

    pub fn push_uuid(&mut self, value: Option<[u8; 16]>) {
        let Self::Uuid { values, nulls } = self else {
            panic!("push_uuid called on non-Uuid ColumnData");
        };
        values.push(value.unwrap_or([0u8; 16]));
        nulls.push(value.is_none());
    }

    pub fn push_text(&mut self, value: Option<&str>) {
        let Self::Text {
            bytes,
            offsets,
            nulls,
        } = self
        else {
            panic!("push_text called on non-Text ColumnData");
        };
        if let Some(s) = value {
            bytes.extend_from_slice(s.as_bytes());
        }
        offsets
            .push(u32::try_from(bytes.len()).expect("ColumnData::Text page buffer exceeded 4 GiB"));
        nulls.push(value.is_none());
    }

    pub fn push_bytes(&mut self, value: Option<&[u8]>) {
        let Self::Bytes {
            bytes,
            offsets,
            nulls,
        } = self
        else {
            panic!("push_bytes called on non-Bytes ColumnData");
        };
        if let Some(b) = value {
            bytes.extend_from_slice(b);
        }
        offsets.push(
            u32::try_from(bytes.len()).expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
        );
        nulls.push(value.is_none());
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Bool { nulls, .. }
            | Self::Int16 { nulls, .. }
            | Self::Int32 { nulls, .. }
            | Self::Int64 { nulls, .. }
            | Self::Float32 { nulls, .. }
            | Self::Float64 { nulls, .. }
            | Self::Timestamp { nulls, .. }
            | Self::Uuid { nulls, .. }
            | Self::Text { nulls, .. }
            | Self::Bytes { nulls, .. } => nulls.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_null(&self, row: usize) -> bool {
        match self {
            Self::Bool { nulls, .. }
            | Self::Int16 { nulls, .. }
            | Self::Int32 { nulls, .. }
            | Self::Int64 { nulls, .. }
            | Self::Float32 { nulls, .. }
            | Self::Float64 { nulls, .. }
            | Self::Timestamp { nulls, .. }
            | Self::Uuid { nulls, .. }
            | Self::Text { nulls, .. }
            | Self::Bytes { nulls, .. } => nulls.is_null(row),
        }
    }

    #[inline]
    pub fn kind(&self) -> CellKind {
        match self {
            Self::Bool { .. } => CellKind::Bool,
            Self::Int16 { .. }
            | Self::Int32 { .. }
            | Self::Int64 { .. }
            | Self::Float32 { .. }
            | Self::Float64 { .. } => CellKind::Number,
            Self::Timestamp { .. } | Self::Uuid { .. } | Self::Text { .. } => CellKind::Text,
            Self::Bytes { .. } => CellKind::Blob,
        }
    }

    /// Approximate heap memory consumed by this column buffer in bytes.
    pub fn memory_bytes(&self) -> usize {
        match self {
            Self::Bool { values, nulls } => values.capacity() + nulls.memory_bytes(),
            Self::Int16 { values, nulls } => {
                values.capacity() * size_of::<i16>() + nulls.memory_bytes()
            }
            Self::Int32 { values, nulls } => {
                values.capacity() * size_of::<i32>() + nulls.memory_bytes()
            }
            Self::Int64 { values, nulls } => {
                values.capacity() * size_of::<i64>() + nulls.memory_bytes()
            }
            Self::Float32 { values, nulls } => {
                values.capacity() * size_of::<f32>() + nulls.memory_bytes()
            }
            Self::Float64 { values, nulls } => {
                values.capacity() * size_of::<f64>() + nulls.memory_bytes()
            }
            Self::Timestamp { micros, nulls, .. } => {
                micros.capacity() * size_of::<i64>() + nulls.memory_bytes()
            }
            Self::Uuid { values, nulls } => {
                values.capacity() * size_of::<[u8; 16]>() + nulls.memory_bytes()
            }
            Self::Text {
                bytes,
                offsets,
                nulls,
            }
            | Self::Bytes {
                bytes,
                offsets,
                nulls,
            } => bytes.capacity() + offsets.capacity() * size_of::<u32>() + nulls.memory_bytes(),
        }
    }

    /// Format a single cell lazily into `out`, truncating text previews at `max_chars`.
    pub fn format_cell(&self, row: usize, max_chars: usize, out: &mut String) -> CellKind {
        out.clear();
        if row >= self.len() || self.is_null(row) {
            out.push_str("NULL");
            return CellKind::Null;
        }
        match self {
            Self::Bool { values, .. } => {
                out.push_str(if values[row] != 0 { "true" } else { "false" });
                CellKind::Bool
            }
            Self::Int16 { values, .. } => {
                let _ = write!(out, "{}", values[row]);
                CellKind::Number
            }
            Self::Int32 { values, .. } => {
                let _ = write!(out, "{}", values[row]);
                CellKind::Number
            }
            Self::Int64 { values, .. } => {
                let _ = write!(out, "{}", values[row]);
                CellKind::Number
            }
            Self::Float32 { values, .. } => {
                let _ = write!(out, "{}", values[row]);
                CellKind::Number
            }
            Self::Float64 { values, .. } => {
                let _ = write!(out, "{}", values[row]);
                CellKind::Number
            }
            Self::Timestamp { micros, is_tz, .. } => {
                format_pg_timestamp(micros[row], *is_tz, out);
                CellKind::Text
            }
            Self::Uuid { values, .. } => {
                format_uuid(&values[row], out);
                CellKind::Text
            }
            Self::Text { bytes, offsets, .. } => {
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                let text = std::str::from_utf8(&bytes[start..end]).unwrap_or("<invalid utf8>");
                sanitize_and_truncate(text, max_chars, out);
                CellKind::Text
            }
            Self::Bytes { offsets, .. } => {
                let size = (offsets[row + 1] - offsets[row]) as usize;
                format_blob_summary(size, out);
                CellKind::Blob
            }
        }
    }

    /// Return the full un-truncated textual representation of a non-NULL cell
    /// (for value viewer / copy / export). Returns `None` for out-of-bounds or `NULL`.
    pub fn full_value_text(&self, row: usize) -> Option<String> {
        if row >= self.len() || self.is_null(row) {
            return None;
        }
        let mut out = String::new();
        match self {
            Self::Text { bytes, offsets, .. } => {
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                Some(String::from_utf8_lossy(&bytes[start..end]).into_owned())
            }
            Self::Bytes { bytes, offsets, .. } => {
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                let slice = &bytes[start..end];
                out.reserve(2 + slice.len() * 2);
                out.push_str("\\x");
                for byte in slice {
                    let _ = write!(out, "{byte:02x}");
                }
                Some(out)
            }
            _ => {
                self.format_cell(row, usize::MAX, &mut out);
                Some(out)
            }
        }
    }

    /// Return raw bytes if this column is `Bytes` and the cell is non-NULL.
    pub fn raw_bytes(&self, row: usize) -> Option<&[u8]> {
        if row >= self.len() || self.is_null(row) {
            return None;
        }
        match self {
            Self::Bytes { bytes, offsets, .. } => {
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                Some(&bytes[start..end])
            }
            _ => None,
        }
    }
}

/// One streamed chunk of columnar rows transferred zero-copy from driver runtime to UI.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResultPage {
    pub row_count: usize,
    pub columns: Vec<ColumnData>,
}

impl ResultPage {
    pub fn memory_bytes(&self) -> usize {
        self.columns.iter().map(ColumnData::memory_bytes).sum()
    }

    pub fn format_cell(
        &self,
        row: usize,
        col: usize,
        max_chars: usize,
        out: &mut String,
    ) -> CellKind {
        out.clear();
        if row >= self.row_count {
            return CellKind::Null;
        }
        let Some(column) = self.columns.get(col) else {
            return CellKind::Null;
        };
        column.format_cell(row, max_chars, out)
    }

    pub fn full_value_text(&self, row: usize, col: usize) -> Option<String> {
        if row >= self.row_count {
            return None;
        }
        self.columns.get(col)?.full_value_text(row)
    }

    pub fn raw_bytes(&self, row: usize, col: usize) -> Option<&[u8]> {
        if row >= self.row_count {
            return None;
        }
        self.columns.get(col)?.raw_bytes(row)
    }
}

/// Chunked columnar result table: O(1) append per page without reallocating older pages.
#[derive(Debug, Default)]
pub struct ResultTable {
    pub columns: Vec<ColumnMeta>,
    pages: Vec<ResultPage>,
    page_row_starts: Vec<usize>,
    total_rows: usize,
}

impl ResultTable {
    pub fn new() -> Self {
        Self::default()
    }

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

    #[inline]
    pub fn columns(&self) -> &[ColumnMeta] {
        &self.columns
    }

    #[inline]
    pub fn pages(&self) -> &[ResultPage] {
        &self.pages
    }

    pub fn memory_bytes(&self) -> usize {
        self.pages.iter().map(ResultPage::memory_bytes).sum()
    }

    /// Map a global row index to `(page_index, local_row_index)`.
    /// Fast O(1) for the first page, O(log P) binary search across arbitrary page sizes.
    #[inline]
    pub fn locate_row(&self, row: usize) -> Option<(usize, usize)> {
        if row >= self.total_rows {
            return None;
        }
        if let Some(first) = self.pages.first()
            && row < first.row_count
        {
            return Some((0, row));
        }
        let page_idx = self.page_row_starts.partition_point(|&start| start <= row) - 1;
        Some((page_idx, row - self.page_row_starts[page_idx]))
    }

    pub fn format_cell_into(
        &self,
        row: usize,
        col: usize,
        max_chars: usize,
        out: &mut String,
    ) -> CellKind {
        out.clear();
        let Some((page_idx, local_row)) = self.locate_row(row) else {
            return CellKind::Null;
        };
        self.pages[page_idx].format_cell(local_row, col, max_chars, out)
    }

    pub fn cell_preview(&self, row: usize, col: usize, max_chars: usize) -> String {
        let mut out = String::new();
        self.format_cell_into(row, col, max_chars, &mut out);
        out
    }

    pub fn full_value_text(&self, row: usize, col: usize) -> Option<String> {
        let (page_idx, local_row) = self.locate_row(row)?;
        self.pages[page_idx].full_value_text(local_row, col)
    }

    pub fn raw_bytes(&self, row: usize, col: usize) -> Option<&[u8]> {
        let (page_idx, local_row) = self.locate_row(row)?;
        self.pages[page_idx].raw_bytes(local_row, col)
    }
}

/// Replace newlines/control characters for single-line grid preview and truncate to `max_chars`.
pub fn sanitize_and_truncate(s: &str, max_chars: usize, out: &mut String) {
    for (count, ch) in s.chars().enumerate() {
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
    }
}

/// Format a binary blob size summary like `[BLOB 512 B]` or `[BLOB 14.2 KB]`.
pub fn format_blob_summary(size_bytes: usize, out: &mut String) {
    if size_bytes >= 1024 * 1024 {
        let _ = write!(
            out,
            "[BLOB {:.1} MB]",
            size_bytes as f64 / (1024.0 * 1024.0)
        );
    } else if size_bytes >= 1024 {
        let _ = write!(out, "[BLOB {:.1} KB]", size_bytes as f64 / 1024.0);
    } else {
        let _ = write!(out, "[BLOB {size_bytes} B]");
    }
}

/// Format a 16-byte UUID into canonical lowercase hyphenated form.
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

/// Format microseconds since Postgres epoch (`2000-01-01 00:00:00 UTC`) into ISO-8601
/// without pulling in heavy datetime crates.
pub fn format_pg_timestamp(pg_micros: i64, is_tz: bool, out: &mut String) {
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
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
        );
    } else {
        let _ = write!(
            out,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}"
        );
    }
    if is_tz {
        out.push('Z');
    }
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_bitmap_across_multiple_words() {
        let mut bm = NullBitmap::with_capacity(200);
        for i in 0..200 {
            bm.push(i % 7 == 0);
        }
        assert_eq!(bm.len(), 200);
        assert!(!bm.is_empty());
        assert_eq!(bm.null_count(), (0..200).filter(|i| i % 7 == 0).count());
        for i in 0..200 {
            assert_eq!(bm.is_null(i), i % 7 == 0, "row {i}");
        }
        assert!(!bm.is_null(200));
    }

    #[test]
    fn all_column_variants_format_and_nulls() {
        let mut c_bool = ColumnData::new_bool(2);
        c_bool.push_bool(Some(true));
        c_bool.push_bool(None);

        let mut c_i16 = ColumnData::new_int16(2);
        c_i16.push_i16(Some(-42));
        c_i16.push_i16(None);

        let mut c_i32 = ColumnData::new_int32(2);
        c_i32.push_i32(Some(123_456));
        c_i32.push_i32(None);

        let mut c_i64 = ColumnData::new_int64(2);
        c_i64.push_i64(Some(9_000_000_000));
        c_i64.push_i64(None);

        let mut c_f32 = ColumnData::new_float32(2);
        c_f32.push_f32(Some(1.5));
        c_f32.push_f32(None);

        let mut c_f64 = ColumnData::new_float64(2);
        c_f64.push_f64(Some(3.25));
        c_f64.push_f64(None);

        let mut c_ts = ColumnData::new_timestamp(2, true);
        c_ts.push_timestamp(Some(0)); // 2000-01-01 00:00:00Z
        c_ts.push_timestamp(Some(1_500_000)); // +1.5s

        let mut c_uuid = ColumnData::new_uuid(2);
        c_uuid.push_uuid(Some([
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ]));
        c_uuid.push_uuid(None);

        let mut c_text = ColumnData::new_text(2);
        c_text.push_text(Some("hello\nworld\tlong text here"));
        c_text.push_text(None);

        let mut c_bytes = ColumnData::new_bytes(2);
        c_bytes.push_bytes(Some(&[0xde, 0xad, 0xbe, 0xef]));
        c_bytes.push_bytes(Some(&vec![0u8; 2048]));

        let page = ResultPage {
            row_count: 2,
            columns: vec![
                c_bool, c_i16, c_i32, c_i64, c_f32, c_f64, c_ts, c_uuid, c_text, c_bytes,
            ],
        };
        assert!(page.memory_bytes() > 0);

        let mut buf = String::new();
        assert_eq!(page.format_cell(0, 0, 64, &mut buf), CellKind::Bool);
        assert_eq!(buf, "true");
        assert_eq!(page.format_cell(1, 0, 64, &mut buf), CellKind::Null);
        assert_eq!(buf, "NULL");

        assert_eq!(page.format_cell(0, 1, 64, &mut buf), CellKind::Number);
        assert_eq!(buf, "-42");
        assert_eq!(page.format_cell(0, 2, 64, &mut buf), CellKind::Number);
        assert_eq!(buf, "123456");
        assert_eq!(page.format_cell(0, 3, 64, &mut buf), CellKind::Number);
        assert_eq!(buf, "9000000000");
        assert_eq!(page.format_cell(0, 4, 64, &mut buf), CellKind::Number);
        assert_eq!(buf, "1.5");
        assert_eq!(page.format_cell(0, 5, 64, &mut buf), CellKind::Number);
        assert_eq!(buf, "3.25");

        assert_eq!(page.format_cell(0, 6, 64, &mut buf), CellKind::Text);
        assert_eq!(buf, "2000-01-01 00:00:00Z");
        assert_eq!(page.format_cell(1, 6, 64, &mut buf), CellKind::Text);
        assert_eq!(buf, "2000-01-01 00:00:01.500000Z");

        assert_eq!(page.format_cell(0, 7, 64, &mut buf), CellKind::Text);
        assert_eq!(buf, "01234567-89ab-cdef-0123-456789abcdef");

        assert_eq!(page.format_cell(0, 8, 12, &mut buf), CellKind::Text);
        assert_eq!(buf, "hello↵world …");
        assert_eq!(
            page.full_value_text(0, 8).as_deref(),
            Some("hello\nworld\tlong text here")
        );

        assert_eq!(page.format_cell(0, 9, 64, &mut buf), CellKind::Blob);
        assert_eq!(buf, "[BLOB 4 B]");
        assert_eq!(page.raw_bytes(0, 9), Some(&[0xde, 0xad, 0xbe, 0xef][..]));
        assert_eq!(page.full_value_text(0, 9).as_deref(), Some("\\xdeadbeef"));

        assert_eq!(page.format_cell(1, 9, 64, &mut buf), CellKind::Blob);
        assert_eq!(buf, "[BLOB 2.0 KB]");
    }

    #[test]
    fn result_table_multipage_locate_and_clear() {
        let mut table = ResultTable::new();
        table.set_schema(vec![ColumnMeta {
            name: "id".into(),
            type_name: "int8".into(),
            type_oid: 20,
        }]);

        // Adaptive page 0: 100 rows, page 1: 500 rows, page 2: 250 rows
        for (start, count) in [(0i64, 100usize), (100, 500), (600, 250)] {
            let mut col = ColumnData::new_int64(count);
            for i in 0..count {
                col.push_i64(Some(start + i as i64));
            }
            table.push_page(ResultPage {
                row_count: count,
                columns: vec![col],
            });
        }

        assert_eq!(table.row_count(), 850);
        assert_eq!(table.col_count(), 1);
        assert_eq!(table.page_count(), 3);
        assert_eq!(table.locate_row(0), Some((0, 0)));
        assert_eq!(table.locate_row(99), Some((0, 99)));
        assert_eq!(table.locate_row(100), Some((1, 0)));
        assert_eq!(table.locate_row(599), Some((1, 499)));
        assert_eq!(table.locate_row(600), Some((2, 0)));
        assert_eq!(table.locate_row(849), Some((2, 249)));
        assert_eq!(table.locate_row(850), None);
        assert_eq!(table.cell_preview(642, 0, 32), "642");

        table.clear();
        assert_eq!(table.row_count(), 0);
        assert_eq!(table.page_count(), 0);
        assert_eq!(table.col_count(), 0);
    }
}
