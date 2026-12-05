//! `:name` bind parameters for MySQL (Phase 6, `B4`).
//!
//! MySQL has no named placeholders, so the editor SQL (after `${name}`
//! substitution) is rewritten with [`db_sql::rewrite_mysql_sql`]: each `:name`
//! occurrence becomes a positional `?` **in occurrence order, duplicates
//! included** (`count_preserved` / `order_preserved` laws of
//! `specs/bend/param_mapping.bend`). The statement is then executed as a
//! server-side prepared statement with one value per `?`.
//!
//! Values are sent as `MYSQL_TYPE_VAR_STRING` (`Value::Bytes`) or `NULL`; the
//! server converts the string to the type the expression needs, the same way
//! it treats a quoted literal.

use db_core::driver::{DbError, NamedParam, ParamValue};
use mysql_async::Value;

/// Error returned when `sql` references `:name` but `params` has no value.
pub(crate) fn missing_param(name: &str) -> DbError {
    DbError::QueryError {
        code: None,
        message: format!("no value supplied for parameter :{name}"),
    }
}

/// Converts a form value to the positional MySQL bind value.
pub fn to_mysql_value(value: &ParamValue) -> Value {
    match value {
        ParamValue::Null => Value::NULL,
        ParamValue::Text(s) => Value::Bytes(s.as_bytes().to_vec()),
    }
}

/// Rewrites `sql` to positional `?` and resolves one value per placeholder
/// (`values[i]` binds the `i`-th `?`). Extra entries in `params` are ignored;
/// a missing one is a [`DbError::QueryError`] raised before any I/O.
///
/// Returns `None` when `sql` contains no `:name` parameter, so the caller can
/// keep the plain text-protocol path (which accepts every statement type).
pub fn resolve_mysql_params(
    sql: &str,
    params: &[NamedParam],
) -> Result<Option<(String, Vec<Value>)>, DbError> {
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
                .map(|(_, v)| to_mysql_value(v))
                .ok_or_else(|| missing_param(name))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some((rewritten, values)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str, v: Option<&str>) -> NamedParam {
        (
            name.to_string(),
            v.map_or(ParamValue::Null, |s| ParamValue::Text(s.to_string())),
        )
    }

    #[test]
    fn positional_order_and_duplicates_preserved() {
        let params = [p("b", Some("B")), p("a", Some("A")), p("n", None)];
        let (sql, values) =
            resolve_mysql_params("SELECT :a, ':a', :b /* :c */, :a, :n -- :d", &params)
                .unwrap()
                .unwrap();
        assert_eq!(sql, "SELECT ?, ':a', ? /* :c */, ?, ? -- :d");
        assert_eq!(
            values,
            vec![
                Value::Bytes(b"A".to_vec()),
                Value::Bytes(b"B".to_vec()),
                Value::Bytes(b"A".to_vec()),
                Value::NULL,
            ]
        );
    }

    #[test]
    fn no_params_keeps_plain_path() {
        assert_eq!(resolve_mysql_params("SELECT 1 -- :x", &[]).unwrap(), None);
    }

    #[test]
    fn missing_value_is_query_error() {
        let err = resolve_mysql_params("SELECT :a", &[]).unwrap_err();
        assert!(matches!(err, DbError::QueryError { ref message, .. } if message.contains(":a")));
    }
}
