//! Per-format streaming row writers for CSV (RFC 4180), JSON (RFC 8259),
//! SQL `INSERT` (dialect-aware), and GitHub Flavored Markdown tables.

use std::fmt::Write as FmtWrite;
use std::io::{self, Write};

use crate::driver::DbEngine;
use crate::storage::{ColumnData, ColumnMeta, format_pg_timestamp, format_uuid};

use super::{ExportError, ExportOptions, UTF8_BOM, quote_identifier_for_engine};

/// `std::io::Write` wrapper that counts exact bytes written to the underlying sink.
pub(crate) struct CountingWriter<W: Write> {
    inner: W,
    bytes: usize,
}

impl<W: Write> CountingWriter<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self { inner, bytes: 0 }
    }

    pub(crate) fn bytes_written(&self) -> usize {
        self.bytes
    }

    pub(crate) fn flush_inner(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.bytes += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Write a single RFC 4180 CSV field, quoting and doubling `"` whenever the field
/// contains the delimiter, `"`, `\r`, or `\n`.
pub(crate) fn write_csv_field<W: Write>(
    w: &mut W,
    value: &str,
    delimiter: u8,
) -> Result<(), ExportError> {
    let bytes = value.as_bytes();
    let needs_quotes = bytes
        .iter()
        .any(|&b| b == delimiter || b == b'"' || b == b'\r' || b == b'\n');
    if !needs_quotes {
        w.write_all(bytes)?;
        return Ok(());
    }
    w.write_all(b"\"")?;
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            if idx > start {
                w.write_all(&bytes[start..idx])?;
            }
            w.write_all(b"\"\"")?;
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"\"")?;
    Ok(())
}

pub(crate) fn write_csv_preamble<W: Write>(
    w: &mut W,
    columns: &[ColumnMeta],
    options: &ExportOptions,
) -> Result<(), ExportError> {
    if options.include_bom {
        w.write_all(UTF8_BOM)?;
    }
    if options.include_headers && !columns.is_empty() {
        let delim = [options.csv_delimiter];
        for (idx, col) in columns.iter().enumerate() {
            if idx > 0 {
                w.write_all(&delim)?;
            }
            write_csv_field(w, &col.name, options.csv_delimiter)?;
        }
        w.write_all(b"\r\n")?;
    }
    Ok(())
}

pub(crate) fn write_csv_row<W: Write>(
    w: &mut W,
    columns: &[ColumnData],
    row: usize,
    options: &ExportOptions,
    scratch: &mut String,
) -> Result<(), ExportError> {
    let delim = [options.csv_delimiter];
    for (idx, col) in columns.iter().enumerate() {
        if idx > 0 {
            w.write_all(&delim)?;
        }
        if col.is_null(row) {
            write_csv_field(w, &options.null_text, options.csv_delimiter)?;
            continue;
        }
        match col {
            ColumnData::Bool { values, .. } => {
                w.write_all(if values[row] != 0 { b"true" } else { b"false" })?;
            }
            ColumnData::Int16 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Timestamp { micros, is_tz, .. } => {
                scratch.clear();
                format_pg_timestamp(micros[row], *is_tz, scratch);
                write_csv_field(w, scratch, options.csv_delimiter)?;
            }
            ColumnData::Uuid { values, .. } => {
                scratch.clear();
                format_uuid(&values[row], scratch);
                w.write_all(scratch.as_bytes())?;
            }
            ColumnData::Text { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                let text = String::from_utf8_lossy(slice);
                write_csv_field(w, &text, options.csv_delimiter)?;
            }
            ColumnData::Bytes { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                scratch.clear();
                scratch.push_str("\\x");
                write_hex_into_string(slice, scratch);
                write_csv_field(w, scratch, options.csv_delimiter)?;
            }
        }
    }
    w.write_all(b"\r\n")?;
    Ok(())
}

/// Write an RFC 8259 JSON-escaped string including surrounding quotes.
pub(crate) fn write_json_string<W: Write>(w: &mut W, s: &str) -> Result<(), ExportError> {
    w.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        let escaped: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x0C => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x00..=0x1F => None,
            _ => continue,
        };
        if idx > start {
            w.write_all(&bytes[start..idx])?;
        }
        if let Some(esc) = escaped {
            w.write_all(esc)?;
        } else {
            write!(w, "\\u00{b:02x}")?;
        }
        start = idx + 1;
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"\"")?;
    Ok(())
}

pub(crate) fn write_json_row<W: Write>(
    w: &mut W,
    column_meta: &[ColumnMeta],
    columns: &[ColumnData],
    row: usize,
    is_first_row: bool,
    pretty: bool,
    scratch: &mut String,
) -> Result<(), ExportError> {
    if is_first_row {
        if pretty {
            w.write_all(b"[\n  {")?;
        } else {
            w.write_all(b"[{")?;
        }
    } else if pretty {
        w.write_all(b",\n  {")?;
    } else {
        w.write_all(b",{")?;
    }

    let kv_sep: &[u8] = if pretty { b": " } else { b":" };
    let field_sep: &[u8] = if pretty { b", " } else { b"," };

    for (idx, (meta, col)) in column_meta.iter().zip(columns.iter()).enumerate() {
        if idx > 0 {
            w.write_all(field_sep)?;
        }
        write_json_string(w, &meta.name)?;
        w.write_all(kv_sep)?;

        if col.is_null(row) {
            w.write_all(b"null")?;
            continue;
        }
        match col {
            ColumnData::Bool { values, .. } => {
                w.write_all(if values[row] != 0 { b"true" } else { b"false" })?;
            }
            ColumnData::Int16 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float32 { values, .. } => {
                let v = values[row];
                if v.is_finite() {
                    write!(w, "{v}")?;
                } else {
                    w.write_all(b"null")?;
                }
            }
            ColumnData::Float64 { values, .. } => {
                let v = values[row];
                if v.is_finite() {
                    write!(w, "{v}")?;
                } else {
                    w.write_all(b"null")?;
                }
            }
            ColumnData::Timestamp { micros, is_tz, .. } => {
                scratch.clear();
                format_pg_timestamp(micros[row], *is_tz, scratch);
                write_json_string(w, scratch)?;
            }
            ColumnData::Uuid { values, .. } => {
                scratch.clear();
                format_uuid(&values[row], scratch);
                write_json_string(w, scratch)?;
            }
            ColumnData::Text { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                let text = String::from_utf8_lossy(slice);
                write_json_string(w, &text)?;
            }
            ColumnData::Bytes { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                w.write_all(b"\"")?;
                write_hex_bytes(w, slice)?;
                w.write_all(b"\"")?;
            }
        }
    }

    w.write_all(b"}")?;
    Ok(())
}

pub(crate) fn write_json_epilogue<W: Write>(
    w: &mut W,
    rows_written: usize,
    pretty: bool,
) -> Result<(), ExportError> {
    if rows_written == 0 {
        w.write_all(b"[]")?;
    } else if pretty {
        w.write_all(b"\n]")?;
    } else {
        w.write_all(b"]")?;
    }
    Ok(())
}

/// Precompute the dialect-quoted `INSERT INTO <table> (<cols>) VALUES (` prefix once per export.
pub(crate) fn build_sql_insert_prefix(
    columns: &[ColumnMeta],
    options: &ExportOptions,
) -> Result<String, ExportError> {
    let raw_table = options.table_name.as_deref().unwrap_or("exported_rows");
    let quoted_table = quote_identifier_for_engine(options.engine, raw_table)?;
    let qualified_table = match options.schema_name.as_deref() {
        Some(s) if !s.is_empty() => {
            let quoted_schema = quote_identifier_for_engine(options.engine, s)?;
            format!("{quoted_schema}.{quoted_table}")
        }
        _ => quoted_table,
    };

    if columns.is_empty() {
        return match options.engine {
            DbEngine::MySql => Ok(format!("INSERT INTO {qualified_table} () VALUES (")),
            DbEngine::Postgres | DbEngine::Sqlite => {
                Ok(format!("INSERT INTO {qualified_table} DEFAULT VALUES;"))
            }
        };
    }

    let mut prefix = format!("INSERT INTO {qualified_table} (");
    for (idx, col) in columns.iter().enumerate() {
        if idx > 0 {
            prefix.push_str(", ");
        }
        let quoted_col = quote_identifier_for_engine(options.engine, &col.name)?;
        prefix.push_str(&quoted_col);
    }
    prefix.push_str(") VALUES (");
    Ok(prefix)
}

fn write_sql_single_quoted<W: Write>(w: &mut W, value: &str) -> Result<(), ExportError> {
    w.write_all(b"'")?;
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\'' {
            if idx > start {
                w.write_all(&bytes[start..idx])?;
            }
            w.write_all(b"''")?;
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"'")?;
    Ok(())
}

pub(crate) fn write_sql_insert_row<W: Write>(
    w: &mut W,
    prefix: &str,
    columns: &[ColumnData],
    row: usize,
    engine: DbEngine,
    scratch: &mut String,
) -> Result<(), ExportError> {
    if columns.is_empty() {
        w.write_all(prefix.as_bytes())?;
        if matches!(engine, DbEngine::MySql) {
            w.write_all(b");\n")?;
        } else {
            w.write_all(b"\n")?;
        }
        return Ok(());
    }

    w.write_all(prefix.as_bytes())?;
    for (idx, col) in columns.iter().enumerate() {
        if idx > 0 {
            w.write_all(b", ")?;
        }
        if col.is_null(row) {
            w.write_all(b"NULL")?;
            continue;
        }
        match col {
            ColumnData::Bool { values, .. } => {
                w.write_all(if values[row] != 0 { b"TRUE" } else { b"FALSE" })?;
            }
            ColumnData::Int16 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float32 { values, .. } => {
                let v = values[row];
                if v.is_finite() {
                    write!(w, "{v}")?;
                } else {
                    w.write_all(b"NULL")?;
                }
            }
            ColumnData::Float64 { values, .. } => {
                let v = values[row];
                if v.is_finite() {
                    write!(w, "{v}")?;
                } else {
                    w.write_all(b"NULL")?;
                }
            }
            ColumnData::Timestamp { micros, is_tz, .. } => {
                scratch.clear();
                format_pg_timestamp(micros[row], *is_tz, scratch);
                write_sql_single_quoted(w, scratch)?;
            }
            ColumnData::Uuid { values, .. } => {
                scratch.clear();
                format_uuid(&values[row], scratch);
                write_sql_single_quoted(w, scratch)?;
            }
            ColumnData::Text { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                let text = String::from_utf8_lossy(slice);
                write_sql_single_quoted(w, &text)?;
            }
            ColumnData::Bytes { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                match engine {
                    DbEngine::Postgres => {
                        w.write_all(b"E'\\\\x")?;
                        write_hex_bytes(w, slice)?;
                        w.write_all(b"'")?;
                    }
                    DbEngine::MySql | DbEngine::Sqlite => {
                        w.write_all(b"X'")?;
                        write_hex_bytes(w, slice)?;
                        w.write_all(b"'")?;
                    }
                }
            }
        }
    }
    w.write_all(b");\n")?;
    Ok(())
}

fn write_markdown_cell<W: Write>(w: &mut W, value: &str) -> Result<(), ExportError> {
    let bytes = value.as_bytes();
    let mut idx = 0usize;
    let mut start = 0usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'|' => {
                if idx > start {
                    w.write_all(&bytes[start..idx])?;
                }
                w.write_all(b"\\|")?;
                idx += 1;
                start = idx;
            }
            b'\r' => {
                if idx > start {
                    w.write_all(&bytes[start..idx])?;
                }
                w.write_all(b"<br>")?;
                idx += 1;
                if idx < bytes.len() && bytes[idx] == b'\n' {
                    idx += 1;
                }
                start = idx;
            }
            b'\n' => {
                if idx > start {
                    w.write_all(&bytes[start..idx])?;
                }
                w.write_all(b"<br>")?;
                idx += 1;
                start = idx;
            }
            _ => idx += 1,
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    Ok(())
}

pub(crate) fn write_markdown_preamble<W: Write>(
    w: &mut W,
    columns: &[ColumnMeta],
) -> Result<(), ExportError> {
    if columns.is_empty() {
        return Ok(());
    }
    w.write_all(b"|")?;
    for col in columns {
        w.write_all(b" ")?;
        write_markdown_cell(w, &col.name)?;
        w.write_all(b" |")?;
    }
    w.write_all(b"\n|")?;
    for _ in columns {
        w.write_all(b" --- |")?;
    }
    w.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn write_markdown_row<W: Write>(
    w: &mut W,
    columns: &[ColumnData],
    row: usize,
    options: &ExportOptions,
    scratch: &mut String,
) -> Result<(), ExportError> {
    if columns.is_empty() {
        return Ok(());
    }
    let null_label = if options.null_text.is_empty() {
        "NULL"
    } else {
        &options.null_text
    };
    w.write_all(b"|")?;
    for col in columns {
        w.write_all(b" ")?;
        if col.is_null(row) {
            write_markdown_cell(w, null_label)?;
            w.write_all(b" |")?;
            continue;
        }
        match col {
            ColumnData::Bool { values, .. } => {
                w.write_all(if values[row] != 0 { b"true" } else { b"false" })?;
            }
            ColumnData::Int16 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Int64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float32 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Float64 { values, .. } => {
                write!(w, "{}", values[row])?;
            }
            ColumnData::Timestamp { micros, is_tz, .. } => {
                scratch.clear();
                format_pg_timestamp(micros[row], *is_tz, scratch);
                w.write_all(scratch.as_bytes())?;
            }
            ColumnData::Uuid { values, .. } => {
                scratch.clear();
                format_uuid(&values[row], scratch);
                w.write_all(scratch.as_bytes())?;
            }
            ColumnData::Text { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                let text = String::from_utf8_lossy(slice);
                write_markdown_cell(w, &text)?;
            }
            ColumnData::Bytes { bytes, offsets, .. } => {
                let slice = &bytes[offsets[row] as usize..offsets[row + 1] as usize];
                w.write_all(b"\\x")?;
                write_hex_bytes(w, slice)?;
            }
        }
        w.write_all(b" |")?;
    }
    w.write_all(b"\n")?;
    Ok(())
}

fn write_hex_bytes<W: Write>(w: &mut W, slice: &[u8]) -> Result<(), ExportError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 2];
    for &b in slice {
        buf[0] = HEX[(b >> 4) as usize];
        buf[1] = HEX[(b & 0x0F) as usize];
        w.write_all(&buf)?;
    }
    Ok(())
}

fn write_hex_into_string(slice: &[u8], out: &mut String) {
    out.reserve(slice.len() * 2);
    for &b in slice {
        let _ = write!(out, "{b:02x}");
    }
}
