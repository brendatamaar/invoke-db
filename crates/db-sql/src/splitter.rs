//! B2 — statement splitter and the unsafe `UPDATE`/`DELETE` guard.
//!
//! Rust realisation of `specs/bend/statement_safety.bend`. The lexer (B1)
//! has already folded strings, comments, dollar-quoted bodies and quoted
//! identifiers into opaque tokens, so a `;` or `WHERE` inside them is data,
//! never a [`TokenKind::Semicolon`] / `WHERE` keyword token.
//!
//! Laws (proptested in `tests/bend_parity.rs`):
//!
//! * `split_count`: `#statements == 1 + #Semicolon tokens`.
//! * `split_lossless`: the statements' tokens, re-joined with the semicolons,
//!   give the input stream back; `split_semicolon_free`: no statement holds a
//!   semicolon.
//! * `where_*`: [`has_top_level_where`] is true iff a `WHERE` keyword token
//!   sits at parenthesis depth 0; depth saturates at 0 on a stray `)`.
//! * `guard_*`: [`is_unsafe_dml`] == [`is_write_dml`] `&& !`[`has_top_level_where`].

use crate::lexer::{Token, TokenKind, tokenize};

/// One statement of a token stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSpan {
    /// Position of the statement (0-based) in the split.
    pub index: usize,
    /// Byte offset where the statement starts (first token, or just after
    /// the previous `;`).
    pub start_byte: usize,
    /// Byte offset where the statement ends (its `;`, or its last token).
    pub end_byte: usize,
    /// The statement's tokens (never containing a `Semicolon`).
    pub tokens: Vec<Token>,
}

impl StatementSpan {
    /// `true` if the statement holds only whitespace and comments.
    pub fn is_blank(&self) -> bool {
        self.tokens.iter().all(|t| t.kind.is_trivia())
    }

    /// Source text of the statement (`sql` must be the split document).
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        sql.get(self.start_byte..self.end_byte).unwrap_or("")
    }

    /// Source text without surrounding whitespace.
    pub fn trimmed_text<'a>(&self, sql: &'a str) -> &'a str {
        self.text(sql).trim()
    }

    /// `true` if this is an `UPDATE`/`DELETE` without a top-level `WHERE`.
    pub fn is_unsafe_dml(&self) -> bool {
        is_unsafe_dml(&self.tokens)
    }
}

/// Splits `tokens` on [`TokenKind::Semicolon`] tokens only (Bend
/// `split_statements`). Always returns `1 + #semicolons` statements; empty
/// ones are kept (see [`StatementSpan::is_blank`]).
pub fn split_statements(tokens: &[Token]) -> Vec<StatementSpan> {
    let mut out = Vec::new();
    let mut cur: Vec<Token> = Vec::new();
    let mut start = tokens.first().map_or(0, |t| t.start);
    for t in tokens {
        if t.kind == TokenKind::Semicolon {
            out.push(StatementSpan {
                index: out.len(),
                start_byte: start,
                end_byte: t.start,
                tokens: std::mem::take(&mut cur),
            });
            start = t.end;
        } else {
            cur.push(t.clone());
        }
    }
    let end = tokens.last().map_or(start, |t| t.end.max(start));
    out.push(StatementSpan {
        index: out.len(),
        start_byte: start,
        end_byte: end,
        tokens: cur,
    });
    out
}

/// Lexes and splits `sql`.
pub fn split_sql(sql: &str) -> Vec<StatementSpan> {
    split_statements(&tokenize(sql))
}

/// The non-blank statements of `sql` (what "run all" executes).
pub fn executable_statements(sql: &str) -> Vec<StatementSpan> {
    split_sql(sql)
        .into_iter()
        .filter(|s| !s.is_blank())
        .collect()
}

/// The statement to run for "run statement at cursor": the statement whose
/// span contains `cursor_byte`; if that one is blank (e.g. the cursor sits
/// after the final `;`), the nearest preceding non-blank statement. `None`
/// if there is no non-blank statement at or before the cursor.
pub fn statement_at_offset(sql: &str, cursor_byte: usize) -> Option<StatementSpan> {
    let stmts = split_sql(sql);
    let idx = stmts
        .iter()
        .position(|s| s.start_byte <= cursor_byte && cursor_byte <= s.end_byte)
        .unwrap_or(stmts.len() - 1);
    stmts
        .into_iter()
        .take(idx + 1)
        .rev()
        .find(|s| !s.is_blank())
}

/// Parenthesis depth after `tokens`, starting from 0; a `)` at depth 0 keeps
/// the depth at 0 (Bend `depth_after`, saturating).
pub fn depth_after(tokens: &[Token]) -> usize {
    tokens.iter().fold(0, |d, t| depth_step(t, d))
}

fn depth_step(t: &Token, d: usize) -> usize {
    match t.kind {
        TokenKind::LParen => d + 1,
        TokenKind::RParen => d.saturating_sub(1),
        _ => d,
    }
}

/// `true` iff a `WHERE` keyword token occurs at parenthesis depth 0 (Bend
/// `has_top_level_where`). `WHERE` inside strings, comments, dollar-quoted
/// bodies or subqueries never counts.
pub fn has_top_level_where(tokens: &[Token]) -> bool {
    let mut depth = 0;
    for t in tokens {
        if depth == 0 && t.is_keyword("WHERE") {
            return true;
        }
        depth = depth_step(t, depth);
    }
    false
}

/// The first token that is not whitespace or a comment.
pub fn leading_token(tokens: &[Token]) -> Option<&Token> {
    tokens.iter().find(|t| !t.kind.is_trivia())
}

/// `true` if the statement starts (after whitespace/comments) with the
/// keyword `UPDATE` or `DELETE` (Bend `is_write_dml`).
pub fn is_write_dml(tokens: &[Token]) -> bool {
    leading_token(tokens).is_some_and(|t| t.is_keyword("UPDATE") || t.is_keyword("DELETE"))
}

/// `UPDATE`/`DELETE` without a top-level `WHERE` (Bend `is_unsafe_dml`).
pub fn is_unsafe_dml(tokens: &[Token]) -> bool {
    is_write_dml(tokens) && !has_top_level_where(tokens)
}

/// The non-blank statements of `sql` that need the "no WHERE" confirmation.
pub fn unsafe_statements(sql: &str) -> Vec<StatementSpan> {
    split_sql(sql)
        .into_iter()
        .filter(StatementSpan::is_unsafe_dml)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_respects_opaque_tokens() {
        let sql = "SELECT ';' /* ; */; -- ;\nSELECT $$;$$ ; SELECT \"a;b\"";
        let stmts = split_sql(sql);
        assert_eq!(stmts.len(), 3);
        assert_eq!(stmts[0].text(sql), "SELECT ';' /* ; */");
        assert_eq!(stmts[2].trimmed_text(sql), "SELECT \"a;b\"");
    }

    #[test]
    fn statement_at_cursor() {
        let sql = "SELECT 1;\nSELECT 2;\n";
        assert_eq!(
            statement_at_offset(sql, 3).unwrap().trimmed_text(sql),
            "SELECT 1"
        );
        assert_eq!(
            statement_at_offset(sql, 12).unwrap().trimmed_text(sql),
            "SELECT 2"
        );
        // After the final semicolon: falls back to the previous statement.
        assert_eq!(
            statement_at_offset(sql, sql.len())
                .unwrap()
                .trimmed_text(sql),
            "SELECT 2"
        );
        assert!(statement_at_offset("  -- c", 2).is_none());
    }

    #[test]
    fn guard() {
        let unsafe_sql = [
            "DELETE FROM t",
            "update t set a = 1",
            "/* c */ DELETE FROM t -- where",
            "DELETE FROM t WHERE_x = 1",
            "UPDATE t SET a = (SELECT b FROM u WHERE u.id = 1)",
            "DELETE FROM t /* WHERE */",
            "UPDATE t SET a = 'WHERE'",
            "UPDATE t SET a = $$ WHERE $$",
            "UPDATE t SET a = t.where",
        ];
        for sql in unsafe_sql {
            assert!(is_unsafe_dml(&tokenize(sql)), "{sql}");
        }
        let safe_sql = [
            "DELETE FROM t WHERE id = 1",
            "update t set a = 1 where b",
            "SELECT * FROM t",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1) WHERE x",
        ];
        for sql in safe_sql {
            assert!(!is_unsafe_dml(&tokenize(sql)), "{sql}");
        }
        assert_eq!(
            unsafe_statements("SELECT 1; DELETE FROM t; DELETE FROM t WHERE x").len(),
            1
        );
    }

    #[test]
    fn depth_saturates() {
        assert_eq!(depth_after(&tokenize(")))(")), 1);
    }
}
