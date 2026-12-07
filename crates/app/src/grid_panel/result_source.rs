//! Which table the rows of a typed query come from.
//!
//! Inline edits and foreign-key links are built from this answer, so every doubt
//! resolves to "unknown" and the result stays read-only.

use db_core::driver::DbEngine;
use db_sql::{Token, TokenKind, tokenize, unquote_ident};

fn meaningful_tokens(sql: &str) -> Vec<Token> {
    tokenize(sql)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect()
}

fn is_word(token: &Token, word: &str) -> bool {
    matches!(token.kind, TokenKind::Keyword | TokenKind::Ident)
        && token.text.eq_ignore_ascii_case(word)
}

fn is_name(token: &Token) -> bool {
    matches!(token.kind, TokenKind::Ident | TokenKind::QuotedIdent)
}

/// Index of the first token outside parentheses that satisfies `wanted`.
fn find_top_level(tokens: &[Token], wanted: impl Fn(&Token) -> bool) -> Option<usize> {
    let mut depth = 0usize;
    tokens.iter().position(|token| match token.kind {
        TokenKind::LParen => {
            depth += 1;
            false
        }
        TokenKind::RParen => {
            depth = depth.saturating_sub(1);
            false
        }
        _ => depth == 0 && wanted(token),
    })
}

/// `(schema, table)` of a statement that reads exactly one table.
pub fn source_table(sql: &str) -> Option<(Option<String>, String)> {
    let tokens = meaningful_tokens(sql);
    // A common table expression may reuse the name of a real table.
    if is_word(tokens.first()?, "with") {
        return None;
    }
    let from = find_top_level(&tokens, |t| is_word(t, "from"))?;
    let rest = &tokens[from + 1..];
    let several = rest.iter().any(|t| {
        t.kind == TokenKind::Comma
            || ["join", "union", "intersect", "except"]
                .iter()
                .any(|word| is_word(t, word))
    });
    if several {
        return None;
    }

    let first = rest.first().filter(|t| is_name(t))?;
    let dot = |index: usize| rest.get(index).is_some_and(|t| t.kind == TokenKind::Dot);
    if !dot(1) {
        return Some((None, unquote_ident(&first.text)));
    }
    let second = rest.get(2).filter(|t| is_name(t))?;
    // `a.b.c` names something this app cannot address.
    if dot(3) {
        return None;
    }
    Some((
        Some(unquote_ident(&first.text)),
        unquote_ident(&second.text),
    ))
}

/// Schema of a table named without one, on a session that has not changed it.
pub fn default_schema(engine: DbEngine, database: &str) -> Option<String> {
    match engine {
        DbEngine::Postgres => Some("public".into()),
        DbEngine::MySql => (!database.is_empty()).then(|| database.to_string()),
        DbEngine::Sqlite => Some("main".into()),
    }
}

/// Whether running `sql` may change which table an unqualified name refers to
/// for the rest of the session.
pub fn changes_name_resolution(sql: &str) -> bool {
    let tokens = meaningful_tokens(sql);
    let at = |index: usize, word: &str| tokens.get(index).is_some_and(|t| is_word(t, word));
    // PostgreSQL: `SET`, `RESET` and `set_config('search_path', ...)`.
    if tokens
        .iter()
        .any(|t| t.text.to_ascii_lowercase().contains("search_path"))
    {
        return true;
    }
    let temporary = |index: usize| at(index, "temp") || at(index, "temporary");
    // A temporary table hides a permanent one of the same name.
    let creates_temporary = (at(0, "create") && (1..5).any(temporary))
        || (1..tokens.len()).any(|i| temporary(i) && at(i - 1, "into"));
    let switches = at(0, "use")
        || at(0, "attach")
        || at(0, "detach")
        || (at(0, "set")
            && (1..4).any(|i| at(i, "schema") || at(i, "role") || at(i, "authorization")));
    creates_temporary || switches
}

/// Whether the select list shows something else under the name of a column of
/// the table, as in `SELECT order_id AS id`. Editing such a result would write
/// to the wrong column or row.
pub fn disguises_a_column<'a>(sql: &str, columns: impl Iterator<Item = &'a str> + Clone) -> bool {
    let tokens = meaningful_tokens(sql);
    let Some(start) = find_top_level(&tokens, |t| is_word(t, "select") || is_word(t, "returning"))
    else {
        return false;
    };
    let mut list = &tokens[start + 1..];
    if let Some(end) = find_top_level(list, |t| is_word(t, "from")) {
        list = &list[..end];
    }
    if list
        .first()
        .is_some_and(|t| is_word(t, "distinct") || is_word(t, "all"))
    {
        list = &list[1..];
    }

    let mut rest = list;
    loop {
        let comma = find_top_level(rest, |t| t.kind == TokenKind::Comma);
        let item = &rest[..comma.unwrap_or(rest.len())];
        // `name`, `t.name` and `t.*` show a column as itself.
        let plain = item.len() % 2 == 1
            && item
                .iter()
                .skip(1)
                .step_by(2)
                .all(|t| t.kind == TokenKind::Dot);
        if !plain && let Some(last) = item.iter().rfind(|t| t.kind != TokenKind::Semicolon) {
            let shown_as = unquote_ident(&last.text);
            if columns.clone().any(|c| c.eq_ignore_ascii_case(&shown_as)) {
                return true;
            }
        }
        match comma {
            Some(index) => rest = &rest[index + 1..],
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(schema: Option<&str>, table: &str) -> Option<(Option<String>, String)> {
        Some((schema.map(str::to_string), table.to_string()))
    }

    #[test]
    fn reads_the_table_of_a_single_table_statement() {
        assert_eq!(
            source_table("select * from balance"),
            named(None, "balance")
        );
        assert_eq!(
            source_table("SELECT * FROM `app`.`balance` WHERE id = 1 LIMIT 5;"),
            named(Some("app"), "balance")
        );
        assert_eq!(
            source_table("delete from t where id = 1 returning *"),
            named(None, "t")
        );
    }

    #[test]
    fn a_subquery_or_function_before_from_is_not_the_source() {
        assert_eq!(
            source_table("select id, (select name from company) as c from balance"),
            named(None, "balance")
        );
        assert_eq!(
            source_table("select extract(year from created_at), id from orders where id = 1"),
            named(None, "orders")
        );
    }

    #[test]
    fn several_or_unknown_sources_give_nothing() {
        for sql in [
            "select * from a join b on a.id = b.id",
            "select * from a, b",
            "select * from a union select * from b",
            "select * from (select * from a) as t",
            "with a as (select 1 as id) select * from a",
            "select * from x.y.z",
            "select 1",
            "",
        ] {
            assert_eq!(source_table(sql), None, "{sql}");
        }
    }

    #[test]
    fn default_schema_follows_the_engine() {
        let schema = default_schema;
        assert_eq!(schema(DbEngine::Postgres, "app").as_deref(), Some("public"));
        assert_eq!(schema(DbEngine::MySql, "app").as_deref(), Some("app"));
        assert_eq!(schema(DbEngine::MySql, ""), None);
        assert_eq!(schema(DbEngine::Sqlite, "x.db").as_deref(), Some("main"));
    }

    #[test]
    fn notices_statements_that_move_unqualified_names() {
        for sql in [
            "use other_db",
            "-- switch\nUSE `other`;",
            "set search_path = sales, public",
            "select set_config('search_path', 'sales', false)",
            "set session role reporting",
            "set schema 'sales'",
            "attach database 'x.db' as x",
            "create temporary table balance (id int)",
            "create or replace temp view balance as select 1",
            "select * into temp balance from t",
        ] {
            assert!(changes_name_resolution(sql), "{sql}");
        }
        for sql in [
            "select * from balance",
            "update t set role = 'admin' where id = 1",
            "create table temp_data (id int)",
            "set names utf8mb4",
            "select 'use other'",
        ] {
            assert!(!changes_name_resolution(sql), "{sql}");
        }
    }

    #[test]
    fn a_renamed_value_must_not_pose_as_a_column() {
        let columns = ["id", "name", "balance_id"];
        let disguised = |sql: &str| disguises_a_column(sql, columns.iter().copied());
        assert!(disguised("select balance_id as id, name from t"));
        assert!(disguised("select balance_id id from t"));
        assert!(disguised("select id, upper(name) as `name` from t"));
        assert!(disguised("delete from t returning balance_id as id"));
        assert!(!disguised("select * from t"));
        assert!(!disguised("select distinct t.id, t.*, name from t"));
        assert!(!disguised("select id, count(*) as total from t"));
        assert!(!disguised("select id, coalesce(name, 'x') from t;"));
    }
}
