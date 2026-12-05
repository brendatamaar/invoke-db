//! `:name` bind parameters for SQLite (Phase 6, `B4`).
//!
//! SQLite would accept `:name` natively, but its tokenizer is not the editor's
//! lexer, so — like MySQL — the editor SQL (after `${name}` substitution) is
//! rewritten with [`db_sql::rewrite_mysql_sql`] to positional `?` in
//! occurrence order (duplicates included) and bound positionally. This keeps
//! "what the editor highlights as a parameter" identical to "what is bound"
//! across all three engines.
//!
//! # Coercion decision
//!
//! Values are bound as **TEXT exactly as typed** (no guessing of numeric
//! types), `NULL` as SQL NULL. SQLite's type affinity then does the usual
//! conversion where a column is involved:
//!
//! * `INSERT`/`UPDATE` into an `INTEGER`/`REAL`/`NUMERIC` column stores
//!   `'42'` as the integer `42`;
//! * `WHERE int_col = :id` compares numerically (the column's affinity is
//!   applied to the parameter);
//! * `LIMIT :n` accepts `'10'`.
//!
//! Only affinity-free expressions see text (e.g. `SELECT :a = 1` is false for
//! `'1'`); write `CAST(:a AS INTEGER)` there. Not coercing avoids silently
//! changing values such as `'007'`, `'1e3'` or long digit strings bound to
//! TEXT columns, which matches the Postgres/MySQL behaviour of "the server
//! interprets the text".

use db_core::driver::{DbError, NamedParam, ParamValue};

/// One positional SQLite bind value (`None` = SQL NULL, `Some` = TEXT).
pub type SqliteBind = Option<String>;

/// Error returned when `sql` references `:name` but `params` has no value.
pub(crate) fn missing_param(name: &str) -> DbError {
    DbError::QueryError {
        code: None,
        message: format!("no value supplied for parameter :{name}"),
    }
}

/// Rewrites `sql` to positional `?` and resolves one value per placeholder
/// (`None` = SQL NULL). Extra entries in `params` are ignored; a missing one
/// is a [`DbError::QueryError`] raised before the statement is prepared.
///
/// Returns `None` when `sql` contains no `:name` parameter.
pub fn resolve_sqlite_params(
    sql: &str,
    params: &[NamedParam],
) -> Result<Option<(String, Vec<SqliteBind>)>, DbError> {
    let (rewritten, names) = db_sql::rewrite_mysql_sql(sql);
    if names.is_empty() {
        return Ok(None);
    }
    let values = names
        .iter()
        .map(|name| {
            params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| match v {
                    ParamValue::Null => None,
                    ParamValue::Text(s) => Some(s.clone()),
                })
                .ok_or_else(|| missing_param(name))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some((rewritten, values)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_with_duplicates_and_null() {
        let params = [
            ("a".to_string(), ParamValue::Text("1".into())),
            ("n".to_string(), ParamValue::Null),
        ];
        let (sql, values) = resolve_sqlite_params("SELECT :a, :n, ':a', :a", &params)
            .unwrap()
            .unwrap();
        assert_eq!(sql, "SELECT ?, ?, ':a', ?");
        assert_eq!(values, vec![Some("1".into()), None, Some("1".into())]);
    }

    #[test]
    fn missing_and_absent() {
        assert_eq!(
            resolve_sqlite_params("SELECT 1 /* :x */", &[]).unwrap(),
            None
        );
        assert!(matches!(
            resolve_sqlite_params("SELECT :x", &[]),
            Err(DbError::QueryError { .. })
        ));
    }
}
