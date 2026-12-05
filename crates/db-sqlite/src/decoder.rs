//! SQLite columnar result decoder and `rusqlite` -> `db_core::DbError` mapper.
//!
//! SQLite uses dynamic typing: a column declared as `INTEGER` may still contain
//! `TEXT`, `REAL`, or `BLOB` values in later rows, and computed/CTE expressions
//! often have no declared type (`decltype == None`). [`PageBuilder`] preserves
//! compact typed columnar storage (`Int64`, `Float64`, `Bool`, `Bytes`) whenever
//! a column is homogeneous, and safely promotes a column to `ColumnData::Text`
//! without panicking if mixed dynamic types appear within a page.

use std::fmt::Write;

use db_core::driver::DbError;
use db_core::storage::{ColumnData, ColumnMeta, ResultPage};
use rusqlite::types::ValueRef;
use rusqlite::{Error as SqliteError, ErrorCode, Row, Statement};

/// Map a `rusqlite::Error` into a unified [`DbError`].
///
/// - `ErrorCode::OperationInterrupted` -> [`DbError::Cancelled`]
/// - `ErrorCode::ReadOnly` / `PermissionDenied` / `AuthorizationForStatementDenied`
///   -> [`DbError::PermissionDenied`]
/// - All other SQLite errors -> [`DbError::QueryError`]
pub fn map_sqlite_error(err: SqliteError) -> DbError {
    match err {
        SqliteError::SqliteFailure(ffi_err, msg_opt) => {
            let message = msg_opt.unwrap_or_else(|| ffi_err.to_string());
            match ffi_err.code {
                ErrorCode::OperationInterrupted => DbError::Cancelled,
                ErrorCode::ReadOnly
                | ErrorCode::PermissionDenied
                | ErrorCode::AuthorizationForStatementDenied => DbError::PermissionDenied(message),
                _ => DbError::QueryError {
                    code: Some(ffi_err.extended_code.to_string()),
                    message,
                },
            }
        }
        other => DbError::QueryError {
            code: None,
            message: other.to_string(),
        },
    }
}

/// Captured column schema + declared SQLite type names for a prepared statement.
#[derive(Debug, Clone)]
pub struct StatementColumns {
    pub metas: Vec<ColumnMeta>,
    pub decl_types: Vec<Option<String>>,
}

/// Inspect column names and declared types from a prepared `rusqlite::Statement`.
pub fn columns_from_statement(stmt: &Statement<'_>) -> StatementColumns {
    let count = stmt.column_count();
    let mut metas = Vec::with_capacity(count);
    let mut decl_types = Vec::with_capacity(count);

    for col in stmt.columns() {
        let name = col.name().to_string();
        let decl = col.decl_type().map(str::to_string);
        let type_name = decl
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("ANY")
            .to_string();
        metas.push(ColumnMeta {
            name,
            type_name,
            type_oid: 0,
        });
        decl_types.push(decl);
    }

    StatementColumns { metas, decl_types }
}

/// Columnar builder for one [`ResultPage`] decoded from `rusqlite::Row`s.
pub struct PageBuilder {
    columns: Vec<SqliteColumnBuilder>,
    row_count: usize,
}

impl PageBuilder {
    pub fn new(decl_types: &[Option<String>], capacity: usize) -> Self {
        let columns = decl_types
            .iter()
            .map(|dt| SqliteColumnBuilder::from_decltype(dt.as_deref(), capacity))
            .collect();
        Self {
            columns,
            row_count: 0,
        }
    }

    /// Decode one `rusqlite::Row` into the columnar buffers.
    pub fn push_row(&mut self, row: &Row<'_>) -> Result<(), DbError> {
        for (idx, col) in self.columns.iter_mut().enumerate() {
            let val = row.get_ref(idx).map_err(map_sqlite_error)?;
            col.push_value(val);
        }
        self.row_count += 1;
        Ok(())
    }

    /// Finalize the page into a zero-copy [`ResultPage`].
    pub fn finish(self) -> ResultPage {
        let columns = self
            .columns
            .into_iter()
            .map(SqliteColumnBuilder::finish)
            .collect();
        ResultPage {
            row_count: self.row_count,
            columns,
        }
    }
}

enum SqliteColumnBuilder {
    /// Declared type was absent or generic (`NUMERIC`/`ANY`); infer storage from
    /// the first non-NULL cell on this page.
    Pending { null_count: usize, capacity: usize },
    /// Concrete columnar buffer; promoted to `ColumnData::Text` if an
    /// incompatible dynamic SQLite value appears in a later row.
    Typed(ColumnData),
}

impl SqliteColumnBuilder {
    fn from_decltype(decltype: Option<&str>, capacity: usize) -> Self {
        let Some(raw) = decltype.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Pending {
                null_count: 0,
                capacity,
            };
        };

        let upper = raw.to_ascii_uppercase();
        if upper.contains("BOOL") {
            Self::Typed(ColumnData::new_bool(capacity))
        } else if upper.contains("INT") {
            Self::Typed(ColumnData::new_int64(capacity))
        } else if upper.contains("BLOB") || upper.contains("BINARY") || upper.contains("BYTEA") {
            Self::Typed(ColumnData::new_bytes(capacity))
        } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
            Self::Typed(ColumnData::new_float64(capacity))
        } else if upper.contains("CHAR")
            || upper.contains("CLOB")
            || upper.contains("TEXT")
            || upper.contains("DATE")
            || upper.contains("TIME")
            || upper.contains("UUID")
            || upper.contains("JSON")
        {
            Self::Typed(ColumnData::new_text(capacity))
        } else {
            // `NUMERIC`, `DECIMAL`, custom types: defer to actual cell values.
            Self::Pending {
                null_count: 0,
                capacity,
            }
        }
    }

    fn push_value(&mut self, value: ValueRef<'_>) {
        match self {
            Self::Pending {
                null_count,
                capacity,
            } => match value {
                ValueRef::Null => {
                    *null_count += 1;
                }
                ValueRef::Integer(v) => {
                    let cap = (*capacity).max(*null_count + 1);
                    let mut col = ColumnData::new_int64(cap);
                    for _ in 0..*null_count {
                        col.push_i64(None);
                    }
                    col.push_i64(Some(v));
                    *self = Self::Typed(col);
                }
                ValueRef::Real(v) => {
                    let cap = (*capacity).max(*null_count + 1);
                    let mut col = ColumnData::new_float64(cap);
                    for _ in 0..*null_count {
                        col.push_f64(None);
                    }
                    col.push_f64(Some(v));
                    *self = Self::Typed(col);
                }
                ValueRef::Text(bytes) => {
                    let cap = (*capacity).max(*null_count + 1);
                    let mut col = ColumnData::new_text(cap);
                    for _ in 0..*null_count {
                        col.push_text(None);
                    }
                    push_utf8_bytes(&mut col, bytes);
                    *self = Self::Typed(col);
                }
                ValueRef::Blob(bytes) => {
                    let cap = (*capacity).max(*null_count + 1);
                    let mut col = ColumnData::new_bytes(cap);
                    for _ in 0..*null_count {
                        col.push_bytes(None);
                    }
                    col.push_bytes(Some(bytes));
                    *self = Self::Typed(col);
                }
            },
            Self::Typed(col) => push_into_typed(col, value),
        }
    }

    fn finish(self) -> ColumnData {
        match self {
            Self::Pending { null_count, .. } => {
                let mut col = ColumnData::new_text(null_count);
                for _ in 0..null_count {
                    col.push_text(None);
                }
                col
            }
            Self::Typed(col) => col,
        }
    }
}

fn push_into_typed(col: &mut ColumnData, value: ValueRef<'_>) {
    match col {
        ColumnData::Bool { .. } => match value {
            ValueRef::Null => col.push_bool(None),
            ValueRef::Integer(0) => col.push_bool(Some(false)),
            ValueRef::Integer(1) => col.push_bool(Some(true)),
            other => {
                promote_column_to_text(col);
                push_value_as_text(col, other);
            }
        },
        ColumnData::Int64 { .. } => match value {
            ValueRef::Null => col.push_i64(None),
            ValueRef::Integer(v) => col.push_i64(Some(v)),
            other => {
                promote_column_to_text(col);
                push_value_as_text(col, other);
            }
        },
        ColumnData::Float64 { .. } => match value {
            ValueRef::Null => col.push_f64(None),
            ValueRef::Real(v) => col.push_f64(Some(v)),
            ValueRef::Integer(v) if (v as f64) as i64 == v => col.push_f64(Some(v as f64)),
            other => {
                promote_column_to_text(col);
                push_value_as_text(col, other);
            }
        },
        ColumnData::Bytes { .. } => match value {
            ValueRef::Null => col.push_bytes(None),
            ValueRef::Blob(b) => col.push_bytes(Some(b)),
            other => {
                promote_column_to_text(col);
                push_value_as_text(col, other);
            }
        },
        ColumnData::Text { .. } => push_value_as_text(col, value),
        _ => {
            promote_column_to_text(col);
            push_value_as_text(col, value);
        }
    }
}

fn promote_column_to_text(col: &mut ColumnData) {
    if matches!(col, ColumnData::Text { .. }) {
        return;
    }
    let len = col.len();
    let mut promoted = ColumnData::new_text(len + 16);
    for row in 0..len {
        match col.full_value_text(row) {
            Some(text) => promoted.push_text(Some(&text)),
            None => promoted.push_text(None),
        }
    }
    *col = promoted;
}

fn push_utf8_bytes(col: &mut ColumnData, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(s) => col.push_text(Some(s)),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes);
            col.push_text(Some(&lossy));
        }
    }
}

fn push_value_as_text(col: &mut ColumnData, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => col.push_text(None),
        ValueRef::Integer(v) => {
            let s = v.to_string();
            col.push_text(Some(&s));
        }
        ValueRef::Real(v) => {
            let s = v.to_string();
            col.push_text(Some(&s));
        }
        ValueRef::Text(bytes) => push_utf8_bytes(col, bytes),
        ValueRef::Blob(bytes) => {
            let mut hex = String::with_capacity(2 + bytes.len() * 2);
            hex.push_str("\\x");
            for b in bytes {
                let _ = write!(hex, "{b:02x}");
            }
            col.push_text(Some(&hex));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::storage::CellKind;
    use rusqlite::Connection;

    #[test]
    fn decodes_typed_and_dynamic_mixed_columns_without_panicking() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                id INTEGER,
                score REAL,
                active BOOLEAN,
                payload BLOB,
                mixed INTEGER
            );
            INSERT INTO items VALUES (1, 1.5, 1, X'DEADBEEF', 42);
            INSERT INTO items VALUES (2, 2, 0, NULL, 'dynamic-string');
            INSERT INTO items VALUES (NULL, NULL, NULL, X'0102', 3.25);",
        )
        .unwrap();

        let mut stmt = conn
            .prepare("SELECT id, score, active, payload, mixed FROM items")
            .unwrap();
        let cols = columns_from_statement(&stmt);
        let mut builder = PageBuilder::new(&cols.decl_types, 8);
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            builder.push_row(row).unwrap();
        }
        let page = builder.finish();

        assert_eq!(page.row_count, 3);
        assert!(matches!(page.columns[0], ColumnData::Int64 { .. }));
        assert!(matches!(page.columns[1], ColumnData::Float64 { .. }));
        assert!(matches!(page.columns[2], ColumnData::Bool { .. }));
        assert!(matches!(page.columns[3], ColumnData::Bytes { .. }));
        // Column `mixed` was declared INTEGER but saw TEXT and REAL -> promoted to Text!
        assert!(matches!(page.columns[4], ColumnData::Text { .. }));

        assert_eq!(page.full_value_text(0, 0).as_deref(), Some("1"));
        assert_eq!(page.full_value_text(2, 0), None);
        assert_eq!(page.full_value_text(0, 2).as_deref(), Some("true"));
        assert_eq!(page.full_value_text(1, 2).as_deref(), Some("false"));
        assert_eq!(page.raw_bytes(0, 3), Some(&[0xDE, 0xAD, 0xBE, 0xEF][..]));
        assert_eq!(page.raw_bytes(1, 3), None);

        assert_eq!(page.full_value_text(0, 4).as_deref(), Some("42"));
        assert_eq!(page.full_value_text(1, 4).as_deref(), Some("dynamic-string"));
        assert_eq!(page.full_value_text(2, 4).as_deref(), Some("3.25"));

        let mut preview = String::new();
        assert_eq!(page.format_cell(0, 3, 64, &mut preview), CellKind::Blob);
        assert_eq!(preview, "[BLOB 4 B]");
    }

    #[test]
    fn maps_interrupted_and_readonly_errors() {
        let interrupted = SqliteError::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        );
        assert!(matches!(map_sqlite_error(interrupted), DbError::Cancelled));

        let readonly = SqliteError::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some("attempt to write a readonly database".into()),
        );
        assert!(matches!(
            map_sqlite_error(readonly),
            DbError::PermissionDenied(_)
        ));
    }
}
