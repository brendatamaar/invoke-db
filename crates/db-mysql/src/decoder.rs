//! MySQL wire decoding onto [`db_core::storage`] and error mapping.

use std::fmt::Write;

use db_core::driver::DbError;
use db_core::storage::{ColumnData, ColumnMeta, NullBitmap, ResultPage};
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::{Column, Error as MysqlError, Row, ServerError, Value};

/// MySQL `binary` collation ID (used on `BLOB`, `BINARY`, `VARBINARY`, `GEOMETRY`).
const MYSQL_BINARY_CHARSET: u16 = 63;

/// MySQL server error codes with dedicated [`DbError`] variants.
pub const ER_DBACCESS_DENIED_ERROR: u16 = 1044;
pub const ER_ACCESS_DENIED_ERROR: u16 = 1045;
pub const ER_NO_SUCH_THREAD: u16 = 1094;
pub const ER_TABLEACCESS_DENIED_ERROR: u16 = 1142;
pub const ER_COLUMNACCESS_DENIED_ERROR: u16 = 1143;
pub const ER_SPECIFIC_ACCESS_DENIED_ERROR: u16 = 1227;
pub const ER_QUERY_INTERRUPTED: u16 = 1317;

/// Extract column metadata from a `mysql_async::Column` slice into [`db_core::storage::ColumnMeta`].
pub fn columns_meta_from_mysql(cols: &[Column]) -> Vec<ColumnMeta> {
    cols.iter()
        .map(|col| ColumnMeta {
            name: col.name_str().into_owned(),
            type_name: mysql_type_name(col),
            type_oid: u32::from(u8::from(col.column_type())),
        })
        .collect()
}

/// Human-readable MySQL column type name derived from wire type, flags, and charset.
pub fn mysql_type_name(col: &Column) -> String {
    let ct = col.column_type();
    let flags = col.flags();
    let is_unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
    let is_binary_charset = col.character_set() == MYSQL_BINARY_CHARSET;

    let base = match ct {
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        ColumnType::MYSQL_TYPE_TINY => {
            if col.column_length() == 1 && !is_unsigned {
                return "BOOLEAN".to_string();
            }
            "TINYINT"
        }
        ColumnType::MYSQL_TYPE_SHORT => "SMALLINT",
        ColumnType::MYSQL_TYPE_INT24 => "MEDIUMINT",
        ColumnType::MYSQL_TYPE_LONG => "INT",
        ColumnType::MYSQL_TYPE_LONGLONG => "BIGINT",
        ColumnType::MYSQL_TYPE_FLOAT => "FLOAT",
        ColumnType::MYSQL_TYPE_DOUBLE => "DOUBLE",
        ColumnType::MYSQL_TYPE_NULL => "NULL",
        ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP",
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => "DATE",
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => "TIME",
        ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => "DATETIME",
        ColumnType::MYSQL_TYPE_YEAR => "YEAR",
        ColumnType::MYSQL_TYPE_BIT => "BIT",
        ColumnType::MYSQL_TYPE_JSON => "JSON",
        ColumnType::MYSQL_TYPE_ENUM => "ENUM",
        ColumnType::MYSQL_TYPE_SET => "SET",
        ColumnType::MYSQL_TYPE_GEOMETRY => "GEOMETRY",
        ColumnType::MYSQL_TYPE_VECTOR => "VECTOR",
        ColumnType::MYSQL_TYPE_TINY_BLOB => {
            if is_binary_charset || col.character_set() == 0 {
                "TINYBLOB"
            } else {
                "TINYTEXT"
            }
        }
        ColumnType::MYSQL_TYPE_MEDIUM_BLOB => {
            if is_binary_charset || col.character_set() == 0 {
                "MEDIUMBLOB"
            } else {
                "MEDIUMTEXT"
            }
        }
        ColumnType::MYSQL_TYPE_LONG_BLOB => {
            if is_binary_charset || col.character_set() == 0 {
                "LONGBLOB"
            } else {
                "LONGTEXT"
            }
        }
        ColumnType::MYSQL_TYPE_BLOB => {
            if is_binary_charset || col.character_set() == 0 {
                "BLOB"
            } else {
                "TEXT"
            }
        }
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING => {
            if is_binary_charset {
                "VARBINARY"
            } else {
                "VARCHAR"
            }
        }
        ColumnType::MYSQL_TYPE_STRING => {
            if flags.contains(ColumnFlags::ENUM_FLAG) {
                "ENUM"
            } else if flags.contains(ColumnFlags::SET_FLAG) {
                "SET"
            } else if is_binary_charset {
                "BINARY"
            } else {
                "CHAR"
            }
        }
        ColumnType::MYSQL_TYPE_TYPED_ARRAY => "ARRAY",
        ColumnType::MYSQL_TYPE_UNKNOWN => "UNKNOWN",
    };

    if is_unsigned
        && matches!(
            ct,
            ColumnType::MYSQL_TYPE_TINY
                | ColumnType::MYSQL_TYPE_SHORT
                | ColumnType::MYSQL_TYPE_INT24
                | ColumnType::MYSQL_TYPE_LONG
                | ColumnType::MYSQL_TYPE_LONGLONG
                | ColumnType::MYSQL_TYPE_FLOAT
                | ColumnType::MYSQL_TYPE_DOUBLE
                | ColumnType::MYSQL_TYPE_DECIMAL
                | ColumnType::MYSQL_TYPE_NEWDECIMAL
        )
    {
        format!("{base} UNSIGNED")
    } else {
        base.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecoderKind {
    Bool,
    Int16,
    Int32,
    Int64,
    Float32,
    Float64,
    Bytes,
    Text,
}

fn classify_mysql_column(col: &Column) -> DecoderKind {
    let ct = col.column_type();
    let flags = col.flags();
    let is_unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
    let charset = col.character_set();

    match ct {
        ColumnType::MYSQL_TYPE_TINY => {
            if col.column_length() == 1 && !is_unsigned {
                DecoderKind::Bool
            } else {
                // Both signed i8 (-128..=127) and unsigned u8 (0..=255) fit losslessly in i16.
                DecoderKind::Int16
            }
        }
        ColumnType::MYSQL_TYPE_YEAR => DecoderKind::Int16,
        ColumnType::MYSQL_TYPE_SHORT => {
            if is_unsigned {
                DecoderKind::Int32
            } else {
                DecoderKind::Int16
            }
        }
        ColumnType::MYSQL_TYPE_INT24 => DecoderKind::Int32,
        ColumnType::MYSQL_TYPE_LONG => {
            if is_unsigned {
                DecoderKind::Int64
            } else {
                DecoderKind::Int32
            }
        }
        ColumnType::MYSQL_TYPE_LONGLONG => {
            if is_unsigned {
                // u64 values > i64::MAX cannot fit in ColumnData::Int64 without overflow.
                DecoderKind::Text
            } else {
                DecoderKind::Int64
            }
        }
        ColumnType::MYSQL_TYPE_FLOAT => DecoderKind::Float32,
        ColumnType::MYSQL_TYPE_DOUBLE => DecoderKind::Float64,
        ColumnType::MYSQL_TYPE_BIT | ColumnType::MYSQL_TYPE_GEOMETRY => DecoderKind::Bytes,
        ColumnType::MYSQL_TYPE_TINY_BLOB
        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
        | ColumnType::MYSQL_TYPE_LONG_BLOB
        | ColumnType::MYSQL_TYPE_BLOB => {
            // Real MySQL TEXT columns always carry a non-zero, non-binary charset;
            // BLOB columns carry charset 63 (and synthetic test Columns default to 0).
            if charset == MYSQL_BINARY_CHARSET || charset == 0 {
                DecoderKind::Bytes
            } else {
                DecoderKind::Text
            }
        }
        ColumnType::MYSQL_TYPE_STRING
        | ColumnType::MYSQL_TYPE_VAR_STRING
        | ColumnType::MYSQL_TYPE_VARCHAR => {
            if charset == MYSQL_BINARY_CHARSET {
                DecoderKind::Bytes
            } else {
                DecoderKind::Text
            }
        }
        _ => DecoderKind::Text,
    }
}

/// Decode a batch of `mysql_async::Row` values directly into a columnar [`ResultPage`].
///
/// Handles both MySQL text-protocol rows (where non-NULL cells arrive as `Value::Bytes`)
/// and binary-protocol / typed `Value` variants (`NULL`, `Bytes`, `Int`, `UInt`, `Float`,
/// `Double`, `Date`, `Time`) so no MySQL column type fails to decode.
pub fn decode_mysql_rows(rows: &[Row], cols: &[Column]) -> ResultPage {
    let row_count = rows.len();
    let kinds: Vec<DecoderKind> = cols.iter().map(classify_mysql_column).collect();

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
            DecoderKind::Bytes => {
                let mut offsets = Vec::with_capacity(row_count + 1);
                offsets.push(0);
                ColumnData::Bytes {
                    bytes: Vec::with_capacity(row_count * 32),
                    offsets,
                    nulls: NullBitmap::with_capacity(row_count),
                }
            }
            DecoderKind::Text => {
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
        for (col_idx, ((col, kind), col_data)) in cols
            .iter()
            .zip(kinds.iter())
            .zip(columns.iter_mut())
            .enumerate()
        {
            let value = row.as_ref(col_idx).unwrap_or(&Value::NULL);
            push_mysql_value(col.column_type(), *kind, value, col_data, &mut scratch);
        }
    }

    ResultPage { row_count, columns }
}

fn push_mysql_value(
    col_type: ColumnType,
    kind: DecoderKind,
    value: &Value,
    col_data: &mut ColumnData,
    scratch: &mut String,
) {
    match (kind, col_data) {
        (DecoderKind::Bool, ColumnData::Bool { values, nulls }) => {
            match decode_bool(value) {
                Some(b) => {
                    values.push(u8::from(b));
                    nulls.push(false);
                }
                None => {
                    values.push(0);
                    nulls.push(true);
                }
            }
        }
        (DecoderKind::Int16, ColumnData::Int16 { values, nulls }) => {
            match decode_i16(value) {
                Some(v) => {
                    values.push(v);
                    nulls.push(false);
                }
                None => {
                    values.push(0);
                    nulls.push(true);
                }
            }
        }
        (DecoderKind::Int32, ColumnData::Int32 { values, nulls }) => {
            match decode_i32(value) {
                Some(v) => {
                    values.push(v);
                    nulls.push(false);
                }
                None => {
                    values.push(0);
                    nulls.push(true);
                }
            }
        }
        (DecoderKind::Int64, ColumnData::Int64 { values, nulls }) => {
            match decode_i64(value) {
                Some(v) => {
                    values.push(v);
                    nulls.push(false);
                }
                None => {
                    values.push(0);
                    nulls.push(true);
                }
            }
        }
        (DecoderKind::Float32, ColumnData::Float32 { values, nulls }) => {
            match decode_f32(value) {
                Some(v) => {
                    values.push(v);
                    nulls.push(false);
                }
                None => {
                    values.push(0.0);
                    nulls.push(true);
                }
            }
        }
        (DecoderKind::Float64, ColumnData::Float64 { values, nulls }) => {
            match decode_f64(value) {
                Some(v) => {
                    values.push(v);
                    nulls.push(false);
                }
                None => {
                    values.push(0.0);
                    nulls.push(true);
                }
            }
        }
        (
            DecoderKind::Bytes,
            ColumnData::Bytes {
                bytes,
                offsets,
                nulls,
            },
        ) => match value {
            Value::NULL => {
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
                );
                nulls.push(true);
            }
            Value::Bytes(raw) => {
                bytes.extend_from_slice(raw);
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
                );
                nulls.push(false);
            }
            other => {
                scratch.clear();
                format_mysql_value_text(col_type, other, scratch);
                bytes.extend_from_slice(scratch.as_bytes());
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Bytes page buffer exceeded 4 GiB"),
                );
                nulls.push(false);
            }
        },
        (
            DecoderKind::Text,
            ColumnData::Text {
                bytes,
                offsets,
                nulls,
            },
        ) => match value {
            Value::NULL => {
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                );
                nulls.push(true);
            }
            Value::Bytes(raw) => {
                decode_text_bytes(raw, scratch, bytes);
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                );
                nulls.push(false);
            }
            other => {
                scratch.clear();
                format_mysql_value_text(col_type, other, scratch);
                bytes.extend_from_slice(scratch.as_bytes());
                offsets.push(
                    u32::try_from(bytes.len())
                        .expect("ColumnData::Text page buffer exceeded 4 GiB"),
                );
                nulls.push(false);
            }
        },
        _ => unreachable!("decoder kind and ColumnData variant always match"),
    }
}

fn decode_bool(value: &Value) -> Option<bool> {
    match value {
        Value::NULL => None,
        Value::Int(v) => Some(*v != 0),
        Value::UInt(v) => Some(*v != 0),
        Value::Float(v) => Some(*v != 0.0),
        Value::Double(v) => Some(*v != 0.0),
        Value::Bytes(raw) => {
            if let Ok(s) = std::str::from_utf8(raw) {
                let trimmed = s.trim();
                if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
                    return Some(false);
                }
                if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
                    return Some(true);
                }
                if let Ok(n) = trimmed.parse::<i64>() {
                    return Some(n != 0);
                }
            }
            if raw.len() == 1 {
                Some(raw[0] != 0)
            } else {
                None
            }
        }
        Value::Date(..) | Value::Time(..) => None,
    }
}

fn decode_i16(value: &Value) -> Option<i16> {
    match value {
        Value::NULL => None,
        Value::Int(v) => i16::try_from(*v).ok(),
        Value::UInt(v) => i16::try_from(*v).ok(),
        Value::Bytes(raw) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<i16>().ok()),
        Value::Float(v) => Some(*v as i16),
        Value::Double(v) => Some(*v as i16),
        Value::Date(..) | Value::Time(..) => None,
    }
}

fn decode_i32(value: &Value) -> Option<i32> {
    match value {
        Value::NULL => None,
        Value::Int(v) => i32::try_from(*v).ok(),
        Value::UInt(v) => i32::try_from(*v).ok(),
        Value::Bytes(raw) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok()),
        Value::Float(v) => Some(*v as i32),
        Value::Double(v) => Some(*v as i32),
        Value::Date(..) | Value::Time(..) => None,
    }
}

fn decode_i64(value: &Value) -> Option<i64> {
    match value {
        Value::NULL => None,
        Value::Int(v) => Some(*v),
        Value::UInt(v) => i64::try_from(*v).ok(),
        Value::Bytes(raw) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok()),
        Value::Float(v) => Some(*v as i64),
        Value::Double(v) => Some(*v as i64),
        Value::Date(..) | Value::Time(..) => None,
    }
}

fn decode_f32(value: &Value) -> Option<f32> {
    match value {
        Value::NULL => None,
        Value::Float(v) => Some(*v),
        Value::Double(v) => Some(*v as f32),
        Value::Int(v) => Some(*v as f32),
        Value::UInt(v) => Some(*v as f32),
        Value::Bytes(raw) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok()),
        Value::Date(..) | Value::Time(..) => None,
    }
}

fn decode_f64(value: &Value) -> Option<f64> {
    match value {
        Value::NULL => None,
        Value::Double(v) => Some(*v),
        Value::Float(v) => Some(f64::from(*v)),
        Value::Int(v) => Some(*v as f64),
        Value::UInt(v) => Some(*v as f64),
        Value::Bytes(raw) => std::str::from_utf8(raw)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok()),
        Value::Date(..) | Value::Time(..) => None,
    }
}

/// Write valid UTF-8 bytes directly, or hex-encode invalid UTF-8 bytes (up to 64 bytes)
/// so [`ColumnData::Text`] always remains valid UTF-8.
fn decode_text_bytes(raw: &[u8], scratch: &mut String, out_bytes: &mut Vec<u8>) {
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

/// Format any non-NULL [`mysql_async::Value`] into a human-readable string.
pub fn format_mysql_value_text(col_type: ColumnType, value: &Value, out: &mut String) {
    match value {
        Value::NULL => out.push_str("NULL"),
        Value::Int(v) => {
            let _ = write!(out, "{v}");
        }
        Value::UInt(v) => {
            let _ = write!(out, "{v}");
        }
        Value::Float(v) => {
            let _ = write!(out, "{v}");
        }
        Value::Double(v) => {
            let _ = write!(out, "{v}");
        }
        Value::Date(year, month, day, hour, minute, second, micros) => {
            format_mysql_date(
                col_type, *year, *month, *day, *hour, *minute, *second, *micros, out,
            );
        }
        Value::Time(is_neg, days, hours, minutes, seconds, micros) => {
            format_mysql_time(*is_neg, *days, *hours, *minutes, *seconds, *micros, out);
        }
        Value::Bytes(raw) => match std::str::from_utf8(raw) {
            Ok(s) => out.push_str(s),
            Err(_) => {
                out.push_str("\\x");
                for byte in raw.iter().take(64) {
                    let _ = write!(out, "{byte:02x}");
                }
                if raw.len() > 64 {
                    out.push('…');
                }
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub fn format_mysql_date(
    col_type: ColumnType,
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    micros: u32,
    out: &mut String,
) {
    let date_only = matches!(
        col_type,
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE
    ) || (!matches!(
        col_type,
        ColumnType::MYSQL_TYPE_DATETIME
            | ColumnType::MYSQL_TYPE_DATETIME2
            | ColumnType::MYSQL_TYPE_TIMESTAMP
            | ColumnType::MYSQL_TYPE_TIMESTAMP2
    ) && hour == 0
        && minute == 0
        && second == 0
        && micros == 0);

    if date_only {
        let _ = write!(out, "{year:04}-{month:02}-{day:02}");
    } else if micros == 0 {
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
}

pub fn format_mysql_time(
    is_neg: bool,
    days: u32,
    hours: u8,
    minutes: u8,
    seconds: u8,
    micros: u32,
    out: &mut String,
) {
    if is_neg {
        out.push('-');
    }
    let total_hours = days.saturating_mul(24).saturating_add(u32::from(hours));
    if micros == 0 {
        let _ = write!(out, "{total_hours:02}:{minutes:02}:{seconds:02}");
    } else {
        let _ = write!(
            out,
            "{total_hours:02}:{minutes:02}:{seconds:02}.{micros:06}"
        );
    }
}

/// Format a [`mysql_async::Error`] into a human-readable string.
pub fn format_mysql_error(err: &MysqlError) -> String {
    match err {
        MysqlError::Server(s) => format_server_error(s),
        other => other.to_string(),
    }
}

/// Format a MySQL [`ServerError`] into `ERROR <code> (<state>): <message>`.
pub fn format_server_error(err: &ServerError) -> String {
    format!("ERROR {} ({}): {}", err.code, err.state, err.message)
}

/// Map a MySQL server error code, SQLSTATE, and message to [`DbError`].
pub fn map_mysql_server_error(code: u16, state: &str, message: &str) -> DbError {
    let formatted = format!("ERROR {code} ({state}): {message}");
    match code {
        ER_QUERY_INTERRUPTED => DbError::Cancelled,
        ER_DBACCESS_DENIED_ERROR
        | ER_TABLEACCESS_DENIED_ERROR
        | ER_COLUMNACCESS_DENIED_ERROR
        | ER_SPECIFIC_ACCESS_DENIED_ERROR => DbError::PermissionDenied(formatted),
        ER_ACCESS_DENIED_ERROR => DbError::AuthenticationFailed,
        _ => DbError::QueryError {
            code: Some(code.to_string()),
            message: formatted,
        },
    }
}

/// Map a [`mysql_async::Error`] to the unified [`DbError`].
pub fn map_mysql_error(err: &MysqlError) -> DbError {
    match err {
        MysqlError::Server(server_err) => {
            map_mysql_server_error(server_err.code, &server_err.state, &server_err.message)
        }
        MysqlError::Io(io_err) => DbError::ConnectionFailed(io_err.to_string()),
        MysqlError::Driver(driver_err) => DbError::ConnectionFailed(driver_err.to_string()),
        MysqlError::Url(url_err) => DbError::ConnectionFailed(url_err.to_string()),
        MysqlError::Other(other_err) => DbError::ConnectionFailed(other_err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use db_core::storage::CellKind;
    use mysql_common::row::new_row;

    use super::*;

    fn make_col(name: &str, col_type: ColumnType) -> Column {
        Column::new(col_type).with_name(name.as_bytes())
    }

    #[test]
    fn columns_meta_maps_names_types_and_oids() {
        let cols = vec![
            make_col("flag", ColumnType::MYSQL_TYPE_TINY).with_column_length(1),
            make_col("cnt", ColumnType::MYSQL_TYPE_LONG).with_flags(ColumnFlags::UNSIGNED_FLAG),
            make_col("body", ColumnType::MYSQL_TYPE_BLOB).with_character_set(45),
            make_col("raw_bin", ColumnType::MYSQL_TYPE_BLOB).with_character_set(63),
            make_col("payload", ColumnType::MYSQL_TYPE_JSON),
        ];

        let meta = columns_meta_from_mysql(&cols);
        assert_eq!(meta.len(), 5);
        assert_eq!(meta[0].name, "flag");
        assert_eq!(meta[0].type_name, "BOOLEAN");
        assert_eq!(meta[0].type_oid, u32::from(u8::from(ColumnType::MYSQL_TYPE_TINY)));

        assert_eq!(meta[1].name, "cnt");
        assert_eq!(meta[1].type_name, "INT UNSIGNED");

        assert_eq!(meta[2].type_name, "TEXT");
        assert_eq!(meta[3].type_name, "BLOB");
        assert_eq!(meta[4].type_name, "JSON");
    }

    #[test]
    fn decodes_all_mysql_value_variants_and_nulls() {
        let cols_vec = vec![
            make_col("b", ColumnType::MYSQL_TYPE_TINY).with_column_length(1),
            make_col("s16", ColumnType::MYSQL_TYPE_SHORT),
            make_col("i32", ColumnType::MYSQL_TYPE_LONG),
            make_col("i64", ColumnType::MYSQL_TYPE_LONGLONG),
            make_col("u64_big", ColumnType::MYSQL_TYPE_LONGLONG)
                .with_flags(ColumnFlags::UNSIGNED_FLAG),
            make_col("f32", ColumnType::MYSQL_TYPE_FLOAT),
            make_col("f64", ColumnType::MYSQL_TYPE_DOUBLE),
            make_col("d", ColumnType::MYSQL_TYPE_DATE),
            make_col("dt", ColumnType::MYSQL_TYPE_DATETIME),
            make_col("tm", ColumnType::MYSQL_TYPE_TIME),
            make_col("txt", ColumnType::MYSQL_TYPE_VAR_STRING).with_character_set(45),
            make_col("bin", ColumnType::MYSQL_TYPE_BLOB).with_character_set(63),
        ];
        let cols_arc: Arc<[Column]> = Arc::from(cols_vec.clone());

        let row0 = new_row(
            vec![
                Value::Int(1),
                Value::Int(-12),
                Value::Bytes(b"42000".to_vec()),
                Value::Int(9_000_000_000),
                Value::UInt(u64::MAX),
                Value::Float(1.5),
                Value::Double(3.25),
                Value::Date(2026, 12, 5, 0, 0, 0, 0),
                Value::Date(2026, 12, 5, 14, 30, 5, 123_456),
                Value::Time(true, 1, 2, 3, 4, 500),
                Value::Bytes(b"hello utf8".to_vec()),
                Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
            ],
            Arc::clone(&cols_arc),
        );

        let row1 = new_row(vec![Value::NULL; cols_vec.len()], Arc::clone(&cols_arc));

        // Row 2 exercises text-protocol Value::Bytes for numbers/booleans + invalid UTF-8 fallback.
        let row2 = new_row(
            vec![
                Value::Bytes(b"0".to_vec()),
                Value::Bytes(b"321".to_vec()),
                Value::Int(-7),
                Value::Bytes(b"-999".to_vec()),
                Value::Bytes(b"18446744073709551615".to_vec()),
                Value::Bytes(b"2.5".to_vec()),
                Value::Bytes(b"-0.125".to_vec()),
                Value::Bytes(b"2026-01-02".to_vec()),
                Value::Date(2026, 1, 2, 0, 0, 0, 0),
                Value::Time(false, 0, 9, 8, 7, 0),
                Value::Bytes(vec![0xff, 0x00, 0xab]),
                Value::Bytes(vec![0x01, 0x02]),
            ],
            Arc::clone(&cols_arc),
        );

        let page = decode_mysql_rows(&[row0, row1, row2], &cols_vec);
        assert_eq!(page.row_count, 3);
        assert!(matches!(page.columns[0], ColumnData::Bool { .. }));
        assert!(matches!(page.columns[1], ColumnData::Int16 { .. }));
        assert!(matches!(page.columns[2], ColumnData::Int32 { .. }));
        assert!(matches!(page.columns[3], ColumnData::Int64 { .. }));
        assert!(matches!(page.columns[4], ColumnData::Text { .. }));
        assert!(matches!(page.columns[5], ColumnData::Float32 { .. }));
        assert!(matches!(page.columns[6], ColumnData::Float64 { .. }));
        assert!(matches!(page.columns[7], ColumnData::Text { .. }));
        assert!(matches!(page.columns[8], ColumnData::Text { .. }));
        assert!(matches!(page.columns[9], ColumnData::Text { .. }));
        assert!(matches!(page.columns[10], ColumnData::Text { .. }));
        assert!(matches!(page.columns[11], ColumnData::Bytes { .. }));

        assert_eq!(page.full_value_text(0, 0).as_deref(), Some("true"));
        assert_eq!(page.full_value_text(0, 1).as_deref(), Some("-12"));
        assert_eq!(page.full_value_text(0, 2).as_deref(), Some("42000"));
        assert_eq!(page.full_value_text(0, 3).as_deref(), Some("9000000000"));
        assert_eq!(
            page.full_value_text(0, 4).as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(page.full_value_text(0, 5).as_deref(), Some("1.5"));
        assert_eq!(page.full_value_text(0, 6).as_deref(), Some("3.25"));
        assert_eq!(page.full_value_text(0, 7).as_deref(), Some("2026-12-05"));
        assert_eq!(
            page.full_value_text(0, 8).as_deref(),
            Some("2026-12-05 14:30:05.123456")
        );
        assert_eq!(
            page.full_value_text(0, 9).as_deref(),
            Some("-26:03:04.000500")
        );
        assert_eq!(page.full_value_text(0, 10).as_deref(), Some("hello utf8"));
        assert_eq!(page.raw_bytes(0, 11), Some([0xde, 0xad, 0xbe, 0xef].as_slice()));

        // Row 1 is all NULLs.
        let mut buf = String::new();
        for c in 0..cols_vec.len() {
            assert_eq!(page.format_cell(1, c, 64, &mut buf), CellKind::Null);
            assert_eq!(buf, "NULL");
            assert!(page.full_value_text(1, c).is_none());
        }

        // Row 2 checks.
        assert_eq!(page.full_value_text(2, 0).as_deref(), Some("false"));
        assert_eq!(page.full_value_text(2, 1).as_deref(), Some("321"));
        assert_eq!(page.full_value_text(2, 2).as_deref(), Some("-7"));
        assert_eq!(page.full_value_text(2, 3).as_deref(), Some("-999"));
        assert_eq!(page.full_value_text(2, 7).as_deref(), Some("2026-01-02"));
        assert_eq!(
            page.full_value_text(2, 8).as_deref(),
            Some("2026-01-02 00:00:00")
        );
        assert_eq!(page.full_value_text(2, 9).as_deref(), Some("09:08:07"));
        assert_eq!(page.full_value_text(2, 10).as_deref(), Some("\\xff00ab"));
        assert_eq!(page.raw_bytes(2, 11), Some([0x01, 0x02].as_slice()));
    }

    #[test]
    fn maps_mysql_error_codes_to_db_error_variants() {
        let interrupted = MysqlError::Server(ServerError {
            code: ER_QUERY_INTERRUPTED,
            state: "70100".into(),
            message: "Query execution was interrupted".into(),
        });
        assert!(matches!(map_mysql_error(&interrupted), DbError::Cancelled));

        for perm_code in [
            ER_DBACCESS_DENIED_ERROR,
            ER_TABLEACCESS_DENIED_ERROR,
            ER_COLUMNACCESS_DENIED_ERROR,
            ER_SPECIFIC_ACCESS_DENIED_ERROR,
        ] {
            let err = MysqlError::Server(ServerError {
                code: perm_code,
                state: "42000".into(),
                message: "command denied".into(),
            });
            match map_mysql_error(&err) {
                DbError::PermissionDenied(msg) => {
                    assert!(msg.contains(&perm_code.to_string()));
                }
                other => panic!("expected PermissionDenied for {perm_code}, got {other:?}"),
            }
        }

        let auth_err = MysqlError::Server(ServerError {
            code: ER_ACCESS_DENIED_ERROR,
            state: "28000".into(),
            message: "Access denied for user 'bob'@'localhost'".into(),
        });
        assert!(matches!(
            map_mysql_error(&auth_err),
            DbError::AuthenticationFailed
        ));

        let syntax_err = MysqlError::Server(ServerError {
            code: 1064,
            state: "42000".into(),
            message: "You have an error in your SQL syntax".into(),
        });
        match map_mysql_error(&syntax_err) {
            DbError::QueryError { code, message } => {
                assert_eq!(code.as_deref(), Some("1064"));
                assert!(message.contains("1064"));
                assert!(message.contains("SQL syntax"));
            }
            other => panic!("expected QueryError, got {other:?}"),
        }

        let io_err = MysqlError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "connection refused",
        )
        .into());
        assert!(matches!(
            map_mysql_error(&io_err),
            DbError::ConnectionFailed(_)
        ));
    }
}
