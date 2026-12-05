//! Pure MySQL DDL quoting, `SHOW CREATE` query construction, and formatting helpers
//! using [`db_sql::dialect::quote_ident`] with [`Dialect::MySql`] backticks.

use db_core::driver::DbError;
use db_core::schema::ObjectKind;
use db_sql::dialect::{Dialect, quote_ident};
use mysql_async::{Row, Value};

/// Quote a single MySQL identifier with backticks via [`db_sql::dialect::quote_ident`].
pub fn quote_mysql_ident(ident: &str) -> Result<String, DbError> {
    quote_ident(Dialect::MySql, ident)
        .map_err(|e| DbError::Internal(format!("invalid MySQL identifier: {e}")))
}

/// Quote an optional `schema` and `name` pair as `` `schema`.`name` `` (or `` `name` ``
/// when `schema` is empty).
pub fn quote_qualified_name(schema: &str, name: &str) -> Result<String, DbError> {
    let q_name = quote_mysql_ident(name)?;
    if schema.is_empty() {
        Ok(q_name)
    } else {
        let q_schema = quote_mysql_ident(schema)?;
        Ok(format!("{q_schema}.{q_name}"))
    }
}

/// Build the `SHOW CREATE <OBJECT>` statement for a MySQL schema object.
pub fn show_create_sql(
    schema: &str,
    object_name: &str,
    kind: ObjectKind,
) -> Result<String, DbError> {
    let fq = quote_qualified_name(schema, object_name)?;
    match kind {
        ObjectKind::Table => Ok(format!("SHOW CREATE TABLE {fq}")),
        ObjectKind::View => Ok(format!("SHOW CREATE VIEW {fq}")),
        ObjectKind::Function => Ok(format!("SHOW CREATE FUNCTION {fq}")),
        ObjectKind::Procedure => Ok(format!("SHOW CREATE PROCEDURE {fq}")),
        ObjectKind::MaterializedView => Err(DbError::Unsupported(
            "MySQL does not support materialized views".into(),
        )),
    }
}

/// Normalize a raw DDL string returned by `SHOW CREATE ...` so it is trimmed and
/// terminates with a single `;`.
pub fn format_ddl(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

/// Extract the DDL text from a `SHOW CREATE ...` result row.
///
/// - `SHOW CREATE TABLE` returns `(Table, Create Table)` -> column 1
/// - `SHOW CREATE VIEW` returns `(View, Create View, ...)` -> column 1
/// - `SHOW CREATE FUNCTION` returns `(Function, sql_mode, Create Function, ...)` -> column 2
/// - `SHOW CREATE PROCEDURE` returns `(Procedure, sql_mode, Create Procedure, ...)` -> column 2
pub fn extract_show_create_ddl(row: &Row, kind: ObjectKind) -> Result<String, DbError> {
    let (preferred_col, fallback_idx) = match kind {
        ObjectKind::Table => ("Create Table", 1usize),
        ObjectKind::View => ("Create View", 1usize),
        ObjectKind::Function => ("Create Function", 2usize),
        ObjectKind::Procedure => ("Create Procedure", 2usize),
        ObjectKind::MaterializedView => {
            return Err(DbError::Unsupported(
                "MySQL does not support materialized views".into(),
            ));
        }
    };

    let col_idx = row
        .columns_ref()
        .iter()
        .position(|c| c.name_str().eq_ignore_ascii_case(preferred_col))
        .unwrap_or(fallback_idx);

    let raw = match row.as_ref(col_idx) {
        Some(Value::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        Some(Value::NULL) | None => {
            return Err(DbError::QueryError {
                code: None,
                message: format!(
                    "SHOW CREATE returned NULL DDL (missing privilege or object definition for {preferred_col})"
                ),
            });
        }
        Some(other) => {
            let mut out = String::new();
            crate::decoder::format_mysql_value_text(
                mysql_async::consts::ColumnType::MYSQL_TYPE_VAR_STRING,
                other,
                &mut out,
            );
            out
        }
    };

    Ok(format_ddl(&raw))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mysql_async::Column;
    use mysql_async::consts::ColumnType;
    use mysql_common::row::new_row;

    use super::*;

    #[test]
    fn quotes_mysql_identifiers_with_backticks_and_escaping() {
        assert_eq!(quote_mysql_ident("users").unwrap(), "`users`");
        assert_eq!(quote_mysql_ident("my`table").unwrap(), "`my``table`");
        assert_eq!(quote_mysql_ident("has \"quotes\"").unwrap(), "`has \"quotes\"`");
        assert_eq!(
            quote_qualified_name("app_db", "order`items").unwrap(),
            "`app_db`.`order``items`"
        );
        assert_eq!(quote_qualified_name("", "users").unwrap(), "`users`");

        assert!(quote_mysql_ident("").is_err());
        assert!(quote_mysql_ident("bad\0ident").is_err());
    }

    #[test]
    fn builds_show_create_sql_for_each_object_kind() {
        assert_eq!(
            show_create_sql("shop", "orders", ObjectKind::Table).unwrap(),
            "SHOW CREATE TABLE `shop`.`orders`"
        );
        assert_eq!(
            show_create_sql("shop", "active`views", ObjectKind::View).unwrap(),
            "SHOW CREATE VIEW `shop`.`active``views`"
        );
        assert_eq!(
            show_create_sql("shop", "calc_tax", ObjectKind::Function).unwrap(),
            "SHOW CREATE FUNCTION `shop`.`calc_tax`"
        );
        assert_eq!(
            show_create_sql("shop", "rebuild_stats", ObjectKind::Procedure).unwrap(),
            "SHOW CREATE PROCEDURE `shop`.`rebuild_stats`"
        );
        assert!(matches!(
            show_create_sql("shop", "mv", ObjectKind::MaterializedView),
            Err(DbError::Unsupported(_))
        ));
    }

    #[test]
    fn formats_and_extracts_show_create_rows() {
        assert_eq!(
            format_ddl("  CREATE TABLE `t` (`id` INT)  "),
            "CREATE TABLE `t` (`id` INT);"
        );
        assert_eq!(
            format_ddl("CREATE TABLE `t` (`id` INT);"),
            "CREATE TABLE `t` (`id` INT);"
        );

        let tbl_cols: Arc<[Column]> = Arc::from([
            Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(b"Table"),
            Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(b"Create Table"),
        ]);
        let tbl_row = new_row(
            vec![
                Value::Bytes(b"users".to_vec()),
                Value::Bytes(b"CREATE TABLE `users` (`id` bigint NOT NULL)".to_vec()),
            ],
            tbl_cols,
        );
        assert_eq!(
            extract_show_create_ddl(&tbl_row, ObjectKind::Table).unwrap(),
            "CREATE TABLE `users` (`id` bigint NOT NULL);"
        );

        let fn_cols: Arc<[Column]> = Arc::from([
            Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(b"Function"),
            Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(b"sql_mode"),
            Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_name(b"Create Function"),
        ]);
        let fn_row = new_row(
            vec![
                Value::Bytes(b"add_one".to_vec()),
                Value::Bytes(b"STRICT_TRANS_TABLES".to_vec()),
                Value::Bytes(
                    b"CREATE FUNCTION `add_one`(x INT) RETURNS INT DETERMINISTIC RETURN x + 1"
                        .to_vec(),
                ),
            ],
            fn_cols,
        );
        assert_eq!(
            extract_show_create_ddl(&fn_row, ObjectKind::Function).unwrap(),
            "CREATE FUNCTION `add_one`(x INT) RETURNS INT DETERMINISTIC RETURN x + 1;"
        );
    }
}
