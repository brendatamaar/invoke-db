//! `:name` bind parameters for PostgreSQL (Phase 6, `B4`).
//!
//! The editor SQL (after `${name}` substitution) is rewritten with
//! [`db_sql::rewrite_postgres_sql`]: every distinct `:name` becomes `$n`
//! (repeats reuse the same `$n`), while `::type` casts and `:x` inside
//! strings, comments and dollar-quoted bodies are left untouched by the lexer.
//!
//! Every value is bound in the **text** wire format ([`TextParam`]), so the
//! server parses the user's text with the input function of whatever type it
//! inferred for `$n` (`int4`, `date`, `bool`, `jsonb`, ...), exactly as if the
//! user had typed a quoted literal. `NULL` is sent as a SQL NULL.

use std::error::Error;

use bytes::BytesMut;
use db_core::driver::{DbError, NamedParam, ParamValue};
use postgres_types::{Format, IsNull, ToSql, Type, to_sql_checked};

/// A bind value sent in Postgres text format; accepts every parameter type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextParam(pub Option<String>);

impl From<&ParamValue> for TextParam {
    fn from(value: &ParamValue) -> Self {
        match value {
            ParamValue::Null => TextParam(None),
            ParamValue::Text(s) => TextParam(Some(s.clone())),
        }
    }
}

impl ToSql for TextParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        match &self.0 {
            None => Ok(IsNull::Yes),
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

/// Error returned when `sql` references `:name` but `params` has no value.
pub(crate) fn missing_param(name: &str) -> DbError {
    DbError::QueryError {
        code: None,
        message: format!("no value supplied for parameter :{name}"),
    }
}

/// Looks up `name` in `params` (first entry wins).
pub(crate) fn lookup<'p>(params: &'p [NamedParam], name: &str) -> Result<&'p ParamValue, DbError> {
    params
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v)
        .ok_or_else(|| missing_param(name))
}

/// Rewrites `sql` to `$n` placeholders and resolves the positional bind list
/// (`values[n - 1]` binds `$n`). Extra entries in `params` are ignored; a
/// missing one is a [`DbError::QueryError`] raised before any I/O.
///
/// Returns `None` when `sql` contains no `:name` parameter at all, so the
/// caller can use the plain (unparameterised) execution path.
pub fn resolve_pg_params(
    sql: &str,
    params: &[NamedParam],
) -> Result<Option<(String, Vec<TextParam>)>, DbError> {
    let (rewritten, names) = db_sql::rewrite_postgres_sql(sql);
    if names.is_empty() {
        return Ok(None);
    }
    let values = names
        .iter()
        .map(|name| lookup(params, name).map(TextParam::from))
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
    fn rewrites_and_reuses_numbers_for_duplicates() {
        let params = [p("b", Some("2")), p("a", Some("1")), p("unused", None)];
        let (sql, values) = resolve_pg_params("SELECT :a::int, :b, :a", &params)
            .unwrap()
            .unwrap();
        assert_eq!(sql, "SELECT $1::int, $2, $1");
        assert_eq!(
            values,
            vec![TextParam(Some("1".into())), TextParam(Some("2".into()))]
        );
    }

    #[test]
    fn strings_comments_and_dollar_quotes_are_not_params() {
        let sql = "SELECT ':a', $$ :b $$, x::text /* :c */ -- :d";
        assert_eq!(resolve_pg_params(sql, &[]).unwrap(), None);
    }

    #[test]
    fn missing_value_is_query_error() {
        let err = resolve_pg_params("SELECT :a, :b", &[p("a", Some("1"))]).unwrap_err();
        match err {
            DbError::QueryError { message, .. } => assert!(message.contains(":b")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn text_param_encodes_text_format_and_null() {
        let mut buf = BytesMut::new();
        let v = TextParam(Some("2024-01-02".into()));
        assert!(matches!(v.encode_format(&Type::DATE), Format::Text));
        assert!(TextParam::accepts(&Type::INT4));
        assert!(matches!(
            v.to_sql_checked(&Type::DATE, &mut buf),
            Ok(IsNull::No)
        ));
        assert_eq!(&buf[..], b"2024-01-02");

        let mut buf = BytesMut::new();
        assert!(matches!(
            TextParam(None).to_sql_checked(&Type::INT4, &mut buf),
            Ok(IsNull::Yes)
        ));
        assert!(buf.is_empty());
    }
}
