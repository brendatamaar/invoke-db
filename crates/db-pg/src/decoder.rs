//! PostgreSQL binary wire decoding onto [`db_core::storage`] and error mapping.
//!
//! Promoted from `spike/src/storage.rs` and `spike/src/pg_worker.rs`.

use std::error::Error;
use std::fmt::Write;

use db_core::driver::DbError;
use db_core::storage::{ColumnData, ColumnMeta, NullBitmap, ResultPage};
use postgres_types::{FromSql, Type};
use tokio_postgres::error::SqlState;
use tokio_postgres::{Column, Row};

use crate::binary_text::{is_plain_text, write_pg_text};

/// Zero-copy raw wire slice decoder for `tokio-postgres` accepting any OID.
struct RawPgBytes<'a>(&'a [u8]);

impl<'a> FromSql<'a> for RawPgBytes<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(RawPgBytes(raw))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Extract column metadata from a `tokio_postgres::Column` slice into [`db_core::storage::ColumnMeta`].
pub fn columns_meta_from_pg(cols: &[Column]) -> Vec<ColumnMeta> {
    cols.iter()
        .map(|c| ColumnMeta {
            name: c.name().to_string(),
            type_name: c.type_().name().to_string(),
            type_oid: c.type_().oid(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecoderKind {
    Bool,
    Int16,
    Int32,
    Int64,
    Oid,
    Float32,
    Float64,
    Date,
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
        Type::OID => DecoderKind::Oid,
        Type::FLOAT4 => DecoderKind::Float32,
        Type::FLOAT8 => DecoderKind::Float64,
        Type::DATE => DecoderKind::Date,
        Type::TIMESTAMP => DecoderKind::Timestamp { is_tz: false },
        Type::TIMESTAMPTZ => DecoderKind::Timestamp { is_tz: true },
        Type::UUID => DecoderKind::Uuid,
        Type::NUMERIC => DecoderKind::Numeric,
        Type::JSONB => DecoderKind::Jsonb,
        Type::BYTEA => DecoderKind::Bytea,
        _ => DecoderKind::TextFallback,
    }
}

/// Decode a batch of `tokio_postgres::Row` values directly into a columnar [`ResultPage`].
///
/// Never fails on unknown or custom Postgres OIDs: unrecognized types fall back
/// safely to UTF-8 text or hex-escaped previews inside [`ColumnData::Text`].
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
            DecoderKind::Int64 | DecoderKind::Oid => ColumnData::Int64 {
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
            DecoderKind::Date
            | DecoderKind::Numeric
            | DecoderKind::Jsonb
            | DecoderKind::TextFallback => {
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
                        values.push(u8::from(b[0] != 0));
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
                (DecoderKind::Oid, ColumnData::Int64 { values, nulls }) => match raw {
                    Some(b) if b.len() == 4 => {
                        values.push(i64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])));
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
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
                        );
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
                        );
                        nulls.push(true);
                    }
                },
                (
                    DecoderKind::Date,
                    ColumnData::Text {
                        bytes,
                        offsets,
                        nulls,
                    },
                ) => match raw {
                    Some(b) => {
                        scratch.clear();
                        decode_pg_date_binary(b, &mut scratch);
                        bytes.extend_from_slice(scratch.as_bytes());
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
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
                        // Postgres binary JSONB starts with a 1-byte version prefix (0x01) followed by UTF-8 JSON.
                        let slice = decode_pg_jsonb_slice(b);
                        bytes.extend_from_slice(slice);
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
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
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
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
                        let ty = &col_types[col_idx];
                        scratch.clear();
                        if is_plain_text(ty) {
                            decode_fallback_bytes(b, &mut scratch, bytes);
                        } else if write_pg_text(ty, b, &mut scratch).is_some() {
                            bytes.extend_from_slice(scratch.as_bytes());
                        } else {
                            decode_unknown_bytes(b, &mut scratch, bytes);
                        }
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
                        nulls.push(false);
                    }
                    None => {
                        offsets.push(
                            u32::try_from(bytes.len())
                                .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                        );
                        nulls.push(true);
                    }
                },
                _ => unreachable!("decoder kind and ColumnData variant always match"),
            }
        }
    }

    ResultPage { row_count, columns }
}

/// Strip the Postgres binary JSONB version-1 header byte if present.
pub fn decode_pg_jsonb_slice(raw: &[u8]) -> &[u8] {
    if raw.first() == Some(&1) {
        &raw[1..]
    } else {
        raw
    }
}

/// Fallback decoder for unknown OIDs: writes valid UTF-8 directly, otherwise hex-encodes up to 64 bytes.
fn decode_fallback_bytes(raw: &[u8], scratch: &mut String, out_bytes: &mut Vec<u8>) {
    if std::str::from_utf8(raw).is_ok() {
        out_bytes.extend_from_slice(raw);
    } else {
        scratch.clear();
        scratch.push_str("\\x");
        for byte in raw.iter().take(64) {
            let _ = write!(scratch, "{byte:02x}");
        }
        if raw.len() > 64 {
            scratch.push('…');
        }
        out_bytes.extend_from_slice(scratch.as_bytes());
    }
}

/// A type this driver cannot render: show printable text as is, anything with
/// control bytes as hex (binary data is often valid UTF-8 and would look blank).
fn decode_unknown_bytes(raw: &[u8], scratch: &mut String, out_bytes: &mut Vec<u8>) {
    let binary = raw
        .iter()
        .any(|&b| b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t'));
    if binary {
        scratch.clear();
        scratch.push_str("\\x");
        for byte in raw.iter().take(64) {
            let _ = write!(scratch, "{byte:02x}");
        }
        if raw.len() > 64 {
            scratch.push('…');
        }
        out_bytes.extend_from_slice(scratch.as_bytes());
    } else {
        decode_fallback_bytes(raw, scratch, out_bytes);
    }
}

/// Decode Postgres binary `DATE` (4-byte big-endian days since 2000-01-01) into `YYYY-MM-DD`.
pub fn decode_pg_date_binary(raw: &[u8], out: &mut String) {
    if raw.len() != 4 {
        out.push_str("<date?>");
        return;
    }
    let pg_days = i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if pg_days == i32::MAX {
        out.push_str("infinity");
        return;
    }
    if pg_days == i32::MIN {
        out.push_str("-infinity");
        return;
    }
    // 2000-01-01 is 10957 days after 1970-01-01.
    const PG_EPOCH_UNIX_DAYS: i64 = 10_957;
    let unix_days = PG_EPOCH_UNIX_DAYS + i64::from(pg_days);
    let (year, month, day) = civil_from_days(unix_days);
    let _ = write!(out, "{year:04}-{month:02}-{day:02}");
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

/// Decode Postgres binary `NUMERIC` (base-10000 digits) into a decimal string.
pub fn decode_pg_numeric_binary(raw: &[u8], out: &mut String) {
    if raw.len() < 8 {
        out.push_str("<numeric?>");
        return;
    }
    let ndigits = usize::from(u16::from_be_bytes([raw[0], raw[1]]));
    let weight = i32::from(i16::from_be_bytes([raw[2], raw[3]]));
    let sign = u16::from_be_bytes([raw[4], raw[5]]);
    let dscale = usize::from(u16::from_be_bytes([raw[6], raw[7]]));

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

    // Integer part
    if weight < 0 || ndigits == 0 {
        out.push('0');
    } else {
        for i in 0..=(weight as usize) {
            let d = if i < ndigits { digit(i) } else { 0 };
            if i == 0 {
                let _ = write!(out, "{d}");
            } else {
                let _ = write!(out, "{d:04}");
            }
        }
    }

    // Fractional part
    if dscale > 0 {
        out.push('.');
        let mut frac = String::with_capacity(dscale + 4);
        let first_frac_group = (weight + 1).max(0) as usize;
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
            let _ = write!(frac, "{d:04}");
            idx += 1;
        }
        out.push_str(&frac[..dscale]);
    }
}

/// Format a `tokio_postgres::Error` into a human-readable string including SQLSTATE, detail, and hint.
pub fn format_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db) = err.as_db_error() {
        let mut msg = format!("{}: {}", db.code().code(), db.message());
        if let Some(detail) = db.detail() {
            let _ = write!(msg, " | detail: {detail}");
        }
        if let Some(hint) = db.hint() {
            let _ = write!(msg, " | hint: {hint}");
        }
        msg
    } else {
        err.to_string()
    }
}

/// Map a Postgres `SqlState` + formatted message to [`DbError`].
pub(crate) fn map_sql_state(state: &SqlState, formatted_message: String) -> DbError {
    if *state == SqlState::QUERY_CANCELED {
        DbError::Cancelled
    } else if *state == SqlState::INSUFFICIENT_PRIVILEGE {
        DbError::PermissionDenied(formatted_message)
    } else if *state == SqlState::INVALID_AUTHORIZATION_SPECIFICATION
        || *state == SqlState::INVALID_PASSWORD
        || state.code() == "28000"
        || state.code() == "28P01"
    {
        DbError::AuthenticationFailed
    } else {
        DbError::QueryError {
            code: Some(state.code().to_string()),
            message: formatted_message,
        }
    }
}

/// Map a `tokio_postgres::Error` to the unified [`DbError`].
pub fn map_pg_error(err: &tokio_postgres::Error) -> DbError {
    if let Some(db) = err.as_db_error() {
        map_sql_state(db.code(), format_pg_error(err))
    } else {
        DbError::ConnectionFailed(err.to_string())
    }
}

/// Map a [`db_transport::TransportError`] into [`DbError`].
pub fn map_transport_error(err: db_transport::TransportError) -> DbError {
    match err {
        db_transport::TransportError::Timeout => DbError::Timeout,
        db_transport::TransportError::ConnectFailed(msg) => DbError::ConnectionFailed(msg),
        db_transport::TransportError::InvalidEndpoint(msg) => {
            DbError::ConnectionFailed(format!("invalid endpoint: {msg}"))
        }
        db_transport::TransportError::Closed => DbError::Transport("transport is closed".into()),
        db_transport::TransportError::Io(e) => DbError::Transport(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_numeric(ndigits: u16, weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(8 + digits.len() * 2);
        buf.extend_from_slice(&ndigits.to_be_bytes());
        buf.extend_from_slice(&weight.to_be_bytes());
        buf.extend_from_slice(&sign.to_be_bytes());
        buf.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            buf.extend_from_slice(&d.to_be_bytes());
        }
        buf
    }

    #[test]
    fn numeric_binary_decodes_standard_and_special_values() {
        let mut out = String::new();

        // 0
        decode_pg_numeric_binary(&encode_numeric(0, 0, 0x0000, 0, &[]), &mut out);
        assert_eq!(out, "0");

        // 12345.67 -> digits [1, 2345, 6700], weight 1, dscale 2
        out.clear();
        decode_pg_numeric_binary(
            &encode_numeric(3, 1, 0x0000, 2, &[1, 2345, 6700]),
            &mut out,
        );
        assert_eq!(out, "12345.67");

        // -0.00000123 -> digits [123], weight -2, sign 0x4000, dscale 8
        out.clear();
        decode_pg_numeric_binary(&encode_numeric(1, -2, 0x4000, 8, &[123]), &mut out);
        assert_eq!(out, "-0.00000123");

        // 100000000 -> digits [1], weight 2, dscale 0
        out.clear();
        decode_pg_numeric_binary(&encode_numeric(1, 2, 0x0000, 0, &[1]), &mut out);
        assert_eq!(out, "100000000");

        // Special values
        for (sign, expected) in [
            (0xC000u16, "NaN"),
            (0xD000u16, "Infinity"),
            (0xF000u16, "-Infinity"),
        ] {
            out.clear();
            decode_pg_numeric_binary(&encode_numeric(0, 0, sign, 0, &[]), &mut out);
            assert_eq!(out, expected);
        }

        // Truncated input never panics
        out.clear();
        decode_pg_numeric_binary(&[0, 1, 0], &mut out);
        assert_eq!(out, "<numeric?>");
    }

    #[test]
    fn jsonb_strips_version_one_prefix() {
        assert_eq!(
            decode_pg_jsonb_slice(b"\x01{\"ok\":true}"),
            b"{\"ok\":true}"
        );
        assert_eq!(decode_pg_jsonb_slice(b"{\"plain\":1}"), b"{\"plain\":1}");
        assert_eq!(decode_pg_jsonb_slice(b""), b"");
    }

    #[test]
    fn date_binary_decodes_epoch_and_infinities() {
        let mut out = String::new();
        decode_pg_date_binary(&0i32.to_be_bytes(), &mut out);
        assert_eq!(out, "2000-01-01");

        out.clear();
        decode_pg_date_binary(&(-10957i32).to_be_bytes(), &mut out);
        assert_eq!(out, "1970-01-01");

        out.clear();
        decode_pg_date_binary(&i32::MAX.to_be_bytes(), &mut out);
        assert_eq!(out, "infinity");

        out.clear();
        decode_pg_date_binary(&i32::MIN.to_be_bytes(), &mut out);
        assert_eq!(out, "-infinity");
    }

    #[test]
    fn fallback_bytes_preserves_utf8_and_hex_encodes_invalid_utf8() {
        let mut scratch = String::new();
        let mut out = Vec::new();
        decode_fallback_bytes(b"hello world", &mut scratch, &mut out);
        assert_eq!(out, b"hello world");

        out.clear();
        decode_fallback_bytes(&[0xff, 0x00, 0xab], &mut scratch, &mut out);
        assert_eq!(out, b"\\xff00ab");

        // > 64 non-UTF8 bytes truncates with ellipsis
        out.clear();
        let long_bin = vec![0xffu8; 80];
        decode_fallback_bytes(&long_bin, &mut scratch, &mut out);
        let rendered = std::str::from_utf8(&out).unwrap();
        assert!(rendered.starts_with("\\x"));
        assert!(rendered.ends_with('…'));
    }

    #[test]
    fn sql_state_mapping_covers_cancel_permission_auth_and_query_error() {
        assert!(matches!(
            map_sql_state(&SqlState::QUERY_CANCELED, "canceled".into()),
            DbError::Cancelled
        ));
        assert!(matches!(
            map_sql_state(&SqlState::INSUFFICIENT_PRIVILEGE, "denied".into()),
            DbError::PermissionDenied(_)
        ));
        assert!(matches!(
            map_sql_state(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION, "auth".into()),
            DbError::AuthenticationFailed
        ));
        assert!(matches!(
            map_sql_state(&SqlState::INVALID_PASSWORD, "bad pass".into()),
            DbError::AuthenticationFailed
        ));
        match map_sql_state(&SqlState::SYNTAX_ERROR, "42601: syntax error".into()) {
            DbError::QueryError { code, message } => {
                assert_eq!(code.as_deref(), Some("42601"));
                assert_eq!(message, "42601: syntax error");
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn classify_covers_core_and_fallback_types() {
        assert_eq!(classify_pg_type(&Type::BOOL), DecoderKind::Bool);
        assert_eq!(classify_pg_type(&Type::INT2), DecoderKind::Int16);
        assert_eq!(classify_pg_type(&Type::INT4), DecoderKind::Int32);
        assert_eq!(classify_pg_type(&Type::INT8), DecoderKind::Int64);
        assert_eq!(classify_pg_type(&Type::FLOAT4), DecoderKind::Float32);
        assert_eq!(classify_pg_type(&Type::FLOAT8), DecoderKind::Float64);
        assert_eq!(
            classify_pg_type(&Type::TIMESTAMP),
            DecoderKind::Timestamp { is_tz: false }
        );
        assert_eq!(
            classify_pg_type(&Type::TIMESTAMPTZ),
            DecoderKind::Timestamp { is_tz: true }
        );
        assert_eq!(classify_pg_type(&Type::UUID), DecoderKind::Uuid);
        assert_eq!(classify_pg_type(&Type::BYTEA), DecoderKind::Bytea);
        assert_eq!(classify_pg_type(&Type::NUMERIC), DecoderKind::Numeric);
        assert_eq!(classify_pg_type(&Type::JSONB), DecoderKind::Jsonb);
        assert_eq!(classify_pg_type(&Type::TEXT), DecoderKind::TextFallback);
        assert_eq!(classify_pg_type(&Type::INET), DecoderKind::TextFallback);
    }
}
