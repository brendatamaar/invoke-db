//! Multi-row `INSERT` generation with dialect-correct identifiers, safely
//! escaped literals (or bound `:pN` parameters), and engine-aware batching.

use db_sql::dialect::{Dialect, quote_ident};

use crate::driver::{DbEngine, NamedParam, ParamValue};

use super::types::SqlValue;

/// How values reach the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InsertMode {
    /// Validated, escaped SQL literals (no parameter-count limits; default).
    #[default]
    Literals,
    /// `:pN` named parameters bound through
    /// [`DbSession::execute_query_with_params`](crate::driver::DbSession::execute_query_with_params).
    BoundParams,
}

/// Per-statement limits of one `INSERT` batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimits {
    /// Maximum rows per statement.
    pub max_rows: usize,
    /// Soft cap on SQL text bytes per statement (a single oversized row is
    /// still sent alone).
    pub max_bytes: usize,
    /// Maximum bound parameters per statement ([`InsertMode::BoundParams`]).
    pub max_params: usize,
}

impl BatchLimits {
    /// Conservative engine defaults:
    /// * Postgres: 65 535 bind parameters (wire-protocol `int16`), 4 MiB text.
    /// * MySQL: 65 535 placeholders; 1 MiB text keeps far below the
    ///   `max_allowed_packet` default (4 MiB on 5.7, 64 MiB on 8.x).
    /// * SQLite: `SQLITE_MAX_VARIABLE_NUMBER` = 32 766 (3.32+), 500 rows per
    ///   `VALUES` list, 1 MiB text (`SQLITE_MAX_SQL_LENGTH` is 1 GB).
    pub const fn for_engine(engine: DbEngine) -> Self {
        match engine {
            DbEngine::Postgres => Self {
                max_rows: 1000,
                max_bytes: 4 << 20,
                max_params: 65_535,
            },
            DbEngine::MySql => Self {
                max_rows: 1000,
                max_bytes: 1 << 20,
                max_params: 65_535,
            },
            DbEngine::Sqlite => Self {
                max_rows: 500,
                max_bytes: 1 << 20,
                max_params: 32_766,
            },
        }
    }

    /// Apply a user batch size (rows), clamped to `1..=10_000`.
    pub fn with_rows(mut self, rows: Option<usize>) -> Self {
        if let Some(r) = rows {
            self.max_rows = r.clamp(1, 10_000);
        }
        self
    }
}

pub(crate) fn dialect_of(engine: DbEngine) -> Dialect {
    match engine {
        DbEngine::Postgres => Dialect::Postgres,
        DbEngine::MySql => Dialect::MySql,
        DbEngine::Sqlite => Dialect::Sqlite,
    }
}

/// Quote `ident` for `engine` (rejects empty / NUL identifiers).
pub fn quote(engine: DbEngine, ident: &str) -> Result<String, String> {
    quote_ident(dialect_of(engine), ident).map_err(|e| format!("invalid identifier {ident:?}: {e}"))
}

/// `[schema.]table`, quoted.
pub fn qualified_table(
    engine: DbEngine,
    schema: Option<&str>,
    table: &str,
) -> Result<String, String> {
    let t = quote(engine, table)?;
    match schema.filter(|s| !s.is_empty()) {
        Some(s) => Ok(format!("{}.{t}", quote(engine, s)?)),
        None => Ok(t),
    }
}

/// `INSERT INTO [schema.]table (c1, c2) VALUES ` prefix.
pub fn insert_prefix(
    engine: DbEngine,
    schema: Option<&str>,
    table: &str,
    columns: &[&str],
) -> Result<String, String> {
    let mut out = format!("INSERT INTO {} (", qualified_table(engine, schema, table)?);
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&quote(engine, c)?);
    }
    out.push_str(") VALUES ");
    Ok(out)
}

/// `DELETE FROM [schema.]table` (transactional on every engine, unlike MySQL
/// `TRUNCATE` which implicitly commits).
pub fn delete_all_sql(
    engine: DbEngine,
    schema: Option<&str>,
    table: &str,
) -> Result<String, String> {
    Ok(format!(
        "DELETE FROM {}",
        qualified_table(engine, schema, table)?
    ))
}

/// Append a safely escaped literal for `value` to `out`.
///
/// * Postgres: `'...'` with `'` doubled; strings containing `\` use `E'...'`
///   with `\` doubled too, so the result is independent of
///   `standard_conforming_strings`.
/// * MySQL: `'...'` with `'` doubled; strings containing `\` are sent as
///   `_utf8mb4 X'..'` hex so the result is independent of
///   `NO_BACKSLASH_ESCAPES`.
/// * SQLite: `'...'` with `'` doubled (no backslash escapes exist).
///
/// NUL bytes are rejected earlier by coercion.
pub fn push_literal(out: &mut String, engine: DbEngine, value: &SqlValue) {
    match value {
        SqlValue::Null => out.push_str("NULL"),
        SqlValue::Number(n) => out.push_str(n),
        SqlValue::Bool(b) => out.push_str(match (engine, b) {
            (DbEngine::Postgres, true) => "TRUE",
            (DbEngine::Postgres, false) => "FALSE",
            (_, true) => "1",
            (_, false) => "0",
        }),
        SqlValue::Text(s) => push_string_literal(out, engine, s),
    }
}

fn push_string_literal(out: &mut String, engine: DbEngine, s: &str) {
    let has_backslash = s.contains('\\');
    match engine {
        DbEngine::MySql if has_backslash => {
            out.push_str("_utf8mb4 X'");
            for b in s.bytes() {
                out.push_str(&format!("{b:02X}"));
            }
            out.push('\'');
        }
        DbEngine::Postgres if has_backslash => {
            out.push_str("E'");
            for ch in s.chars() {
                match ch {
                    '\'' => out.push_str("''"),
                    '\\' => out.push_str("\\\\"),
                    c => out.push(c),
                }
            }
            out.push('\'');
        }
        _ => {
            out.push('\'');
            for ch in s.chars() {
                if ch == '\'' {
                    out.push('\'');
                }
                out.push(ch);
            }
            out.push('\'');
        }
    }
}

/// Text form of a value for [`InsertMode::BoundParams`].
pub fn param_value(value: &SqlValue) -> ParamValue {
    match value {
        SqlValue::Null => ParamValue::Null,
        SqlValue::Number(n) => ParamValue::Text(n.clone()),
        SqlValue::Bool(b) => ParamValue::Text(if *b { "1" } else { "0" }.into()),
        SqlValue::Text(s) => ParamValue::Text(s.clone()),
    }
}

/// One ready statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertStatement {
    pub sql: String,
    /// Empty in [`InsertMode::Literals`].
    pub params: Vec<NamedParam>,
    pub rows: usize,
}

/// Accumulates rows into multi-row `INSERT` statements under [`BatchLimits`].
#[derive(Debug)]
pub struct InsertBatcher {
    engine: DbEngine,
    mode: InsertMode,
    limits: BatchLimits,
    prefix: String,
    width: usize,
    sql: String,
    params: Vec<NamedParam>,
    rows: usize,
    scratch: String,
}

impl InsertBatcher {
    /// `width` = number of inserted columns (each row must have that many values).
    pub fn new(
        engine: DbEngine,
        mode: InsertMode,
        mut limits: BatchLimits,
        prefix: String,
        width: usize,
    ) -> Self {
        if mode == InsertMode::BoundParams && width > 0 {
            limits.max_rows = limits.max_rows.min((limits.max_params / width).max(1));
        }
        Self {
            engine,
            mode,
            limits,
            sql: String::with_capacity(prefix.len() + 4096),
            prefix,
            width,
            params: Vec::new(),
            rows: 0,
            scratch: String::new(),
        }
    }

    pub fn limits(&self) -> BatchLimits {
        self.limits
    }

    /// Rows currently buffered.
    pub fn pending_rows(&self) -> usize {
        self.rows
    }

    /// Add one row. Returns a full statement to execute first when this row
    /// does not fit into the current batch (the row then starts a new batch).
    pub fn push(&mut self, values: &[SqlValue]) -> Option<InsertStatement> {
        debug_assert_eq!(values.len(), self.width);
        self.scratch.clear();
        self.scratch.push('(');
        let base = self.params.len();
        let mut new_params = Vec::new();
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                self.scratch.push_str(", ");
            }
            match self.mode {
                InsertMode::Literals => push_literal(&mut self.scratch, self.engine, v),
                InsertMode::BoundParams => {
                    let name = format!("p{}", base + i);
                    self.scratch.push(':');
                    self.scratch.push_str(&name);
                    new_params.push((name, param_value(v)));
                }
            }
        }
        self.scratch.push(')');

        let would_bytes = self.sql.len() + 2 + self.scratch.len();
        let flushed = if self.rows > 0
            && (self.rows >= self.limits.max_rows || would_bytes > self.limits.max_bytes)
        {
            let stmt = self.take();
            // Renumber parameters for the fresh batch.
            if self.mode == InsertMode::BoundParams {
                self.scratch.clear();
                self.scratch.push('(');
                for (i, (name, _)) in new_params.iter_mut().enumerate() {
                    if i > 0 {
                        self.scratch.push_str(", ");
                    }
                    *name = format!("p{i}");
                    self.scratch.push(':');
                    self.scratch.push_str(name);
                }
                self.scratch.push(')');
            }
            stmt
        } else {
            None
        };

        if self.rows == 0 {
            self.sql.clear();
            self.sql.push_str(&self.prefix);
        } else {
            self.sql.push_str(", ");
        }
        self.sql.push_str(&self.scratch);
        self.params.extend(new_params);
        self.rows += 1;
        flushed
    }

    /// Take the buffered statement (if any rows are pending).
    pub fn take(&mut self) -> Option<InsertStatement> {
        if self.rows == 0 {
            return None;
        }
        let stmt = InsertStatement {
            sql: std::mem::take(&mut self.sql),
            params: std::mem::take(&mut self.params),
            rows: self.rows,
        };
        self.rows = 0;
        Some(stmt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(engine: DbEngine, v: SqlValue) -> String {
        let mut s = String::new();
        push_literal(&mut s, engine, &v);
        s
    }

    #[test]
    fn identifiers_per_dialect() {
        assert_eq!(
            insert_prefix(
                DbEngine::Postgres,
                Some("public"),
                "my \"t\"",
                &["a b", "Ünï"]
            )
            .unwrap(),
            r#"INSERT INTO "public"."my ""t""" ("a b", "Ünï") VALUES "#
        );
        assert_eq!(
            insert_prefix(DbEngine::MySql, Some("db"), "we`ird", &["x\"y"]).unwrap(),
            "INSERT INTO `db`.`we``ird` (`x\"y`) VALUES "
        );
        assert_eq!(
            insert_prefix(DbEngine::Sqlite, None, "t", &["select"]).unwrap(),
            r#"INSERT INTO "t" ("select") VALUES "#
        );
        assert!(insert_prefix(DbEngine::Sqlite, None, "", &["a"]).is_err());
        assert!(insert_prefix(DbEngine::Sqlite, None, "t", &["a\0"]).is_err());
        assert_eq!(
            delete_all_sql(DbEngine::MySql, None, "t").unwrap(),
            "DELETE FROM `t`"
        );
    }

    #[test]
    fn literals_escape_per_dialect() {
        let t = |s: &str| SqlValue::Text(s.into());
        assert_eq!(lit(DbEngine::Postgres, t("O'Brien")), "'O''Brien'");
        assert_eq!(lit(DbEngine::Postgres, t(r"a\'b")), r"E'a\\''b'");
        assert_eq!(lit(DbEngine::Sqlite, t(r"a\'b")), r"'a\''b'");
        assert_eq!(lit(DbEngine::MySql, t("it's")), "'it''s'");
        assert_eq!(lit(DbEngine::MySql, t(r"a\b")), "_utf8mb4 X'615C62'");
        assert_eq!(lit(DbEngine::MySql, t("é\\")), "_utf8mb4 X'C3A95C'");
        assert_eq!(lit(DbEngine::Postgres, t("日本語 🎉")), "'日本語 🎉'");
        assert_eq!(lit(DbEngine::Postgres, SqlValue::Null), "NULL");
        assert_eq!(lit(DbEngine::Postgres, SqlValue::Bool(true)), "TRUE");
        assert_eq!(lit(DbEngine::MySql, SqlValue::Bool(true)), "1");
        assert_eq!(lit(DbEngine::Sqlite, SqlValue::Bool(false)), "0");
        assert_eq!(
            lit(DbEngine::Sqlite, SqlValue::Number("-1.5".into())),
            "-1.5"
        );
    }

    fn row(i: i64) -> Vec<SqlValue> {
        vec![
            SqlValue::Number(i.to_string()),
            SqlValue::Text(format!("r{i}")),
        ]
    }

    #[test]
    fn batching_by_rows() {
        let limits = BatchLimits {
            max_rows: 2,
            max_bytes: 1 << 20,
            max_params: 100,
        };
        let mut b = InsertBatcher::new(
            DbEngine::Sqlite,
            InsertMode::Literals,
            limits,
            "INSERT INTO t (a, b) VALUES ".into(),
            2,
        );
        assert!(b.push(&row(1)).is_none());
        assert!(b.push(&row(2)).is_none());
        let s = b.push(&row(3)).expect("flush at 3rd row");
        assert_eq!(s.sql, "INSERT INTO t (a, b) VALUES (1, 'r1'), (2, 'r2')");
        assert_eq!(s.rows, 2);
        let last = b.take().unwrap();
        assert_eq!(last.sql, "INSERT INTO t (a, b) VALUES (3, 'r3')");
        assert!(b.take().is_none());
    }

    #[test]
    fn batching_by_bytes_and_oversized_row() {
        let limits = BatchLimits {
            max_rows: 1000,
            max_bytes: 40,
            max_params: 100,
        };
        let mut b = InsertBatcher::new(
            DbEngine::Postgres,
            InsertMode::Literals,
            limits,
            "INSERT INTO t VALUES ".into(),
            1,
        );
        assert!(b.push(&[SqlValue::Text("x".repeat(100))]).is_none());
        let s = b
            .push(&[SqlValue::Number("1".into())])
            .expect("byte cap flush");
        assert_eq!(s.rows, 1);
        assert!(b.push(&[SqlValue::Number("2".into())]).is_none());
        assert_eq!(b.take().unwrap().sql, "INSERT INTO t VALUES (1), (2)");
    }

    #[test]
    fn bound_params_batching_and_param_cap() {
        let limits = BatchLimits {
            max_rows: 1000,
            max_bytes: 1 << 20,
            max_params: 5,
        };
        let mut b = InsertBatcher::new(
            DbEngine::Postgres,
            InsertMode::BoundParams,
            limits,
            "INSERT INTO t (a, b) VALUES ".into(),
            2,
        );
        assert_eq!(b.limits().max_rows, 2);
        assert!(b.push(&row(1)).is_none());
        assert!(b.push(&[SqlValue::Null, SqlValue::Bool(true)]).is_none());
        let s = b.push(&row(3)).unwrap();
        assert_eq!(s.sql, "INSERT INTO t (a, b) VALUES (:p0, :p1), (:p2, :p3)");
        assert_eq!(
            s.params,
            vec![
                ("p0".into(), ParamValue::Text("1".into())),
                ("p1".into(), ParamValue::Text("r1".into())),
                ("p2".into(), ParamValue::Null),
                ("p3".into(), ParamValue::Text("1".into())),
            ]
        );
        let s = b.take().unwrap();
        assert_eq!(s.sql, "INSERT INTO t (a, b) VALUES (:p0, :p1)");
        assert_eq!(s.params[0], ("p0".into(), ParamValue::Text("3".into())));
    }

    #[test]
    fn engine_limits() {
        assert_eq!(BatchLimits::for_engine(DbEngine::Sqlite).max_params, 32_766);
        assert_eq!(BatchLimits::for_engine(DbEngine::MySql).max_bytes, 1 << 20);
        assert_eq!(
            BatchLimits::for_engine(DbEngine::Postgres)
                .with_rows(Some(0))
                .max_rows,
            1
        );
        assert_eq!(
            BatchLimits::for_engine(DbEngine::Postgres)
                .with_rows(Some(50))
                .max_rows,
            50
        );
    }
}
