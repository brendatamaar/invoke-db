//! B4 — named-parameter mapping (`:name` → `?` for MySQL).
//!
//! Rust realisation of `specs/bend/param_mapping.bend`. Works on the token
//! stream of the lexer (B1), which already distinguishes `:name`
//! ([`TokenKind::Param`]) from Postgres casts `::type` ([`TokenKind::PgCast`])
//! and swallows `:x` inside strings, comments and dollar-quoted bodies.
//!
//! Laws (proptested in `tests/bend_parity.rs`):
//!
//! * `count_preserved`: `#Placeholder == params.len()`.
//! * `order_preserved`: `params[i]` is the name of the i-th `:name`
//!   occurrence (duplicates included).
//! * `positions_preserved`: placeholders sit exactly where the `:name`
//!   tokens were.
//! * `binding_roundtrip`: `bind_back(out, params) == Some(tokens)`.
//! * `non_param_verbatim`: every other token is emitted unchanged.

use crate::lexer::{Token, TokenKind, tokenize};

/// Output token of the MySQL rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutTok {
    /// A positional `?` that replaced a `:name`.
    Placeholder,
    /// An input token emitted unchanged.
    Verbatim(Token),
}

impl OutTok {
    /// Text of the output token.
    pub fn text(&self) -> &str {
        match self {
            OutTok::Placeholder => "?",
            OutTok::Verbatim(t) => &t.text,
        }
    }
}

/// Parameter names (without `:`) in occurrence order, duplicates included
/// (Bend `extract_params`).
pub fn extract_params(tokens: &[Token]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|t| t.param_name().map(str::to_string))
        .collect()
}

/// Distinct parameter names in first-occurrence order (what the parameter
/// form shows).
pub fn distinct_params(tokens: &[Token]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in tokens.iter().filter_map(Token::param_name) {
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Replaces every `:name` by a placeholder (Bend `rewrite_mysql`) and returns
/// the binding list (Bend `extract_params`).
pub fn rewrite_mysql_tokens(tokens: &[Token]) -> (Vec<OutTok>, Vec<String>) {
    let out = tokens
        .iter()
        .map(|t| match t.kind {
            TokenKind::Param => OutTok::Placeholder,
            _ => OutTok::Verbatim(t.clone()),
        })
        .collect();
    (out, extract_params(tokens))
}

/// Renders an output stream as SQL text.
pub fn render(out: &[OutTok]) -> String {
    out.iter().map(OutTok::text).collect()
}

/// Rewrites `sql` for MySQL: every `:name` becomes `?`; returns the SQL and
/// the ordered binding list (value `i` binds to the `i`-th `?`).
pub fn rewrite_mysql_sql(sql: &str) -> (String, Vec<String>) {
    let (out, params) = rewrite_mysql_tokens(&tokenize(sql));
    (render(&out), params)
}

/// Rewrites `sql` for Postgres prepared statements: each distinct `:name`
/// becomes `$n` (repeats reuse the same number); returns the SQL and the
/// distinct names (`$n` binds `names[n - 1]`).
pub fn rewrite_postgres_sql(sql: &str) -> (String, Vec<String>) {
    let mut names: Vec<String> = Vec::new();
    let mut out = String::with_capacity(sql.len());
    for t in tokenize(sql) {
        match t.param_name() {
            Some(name) => {
                let idx = match names.iter().position(|n| n == name) {
                    Some(i) => i,
                    None => {
                        names.push(name.to_string());
                        names.len() - 1
                    }
                };
                out.push('$');
                out.push_str(&(idx + 1).to_string());
            }
            None => out.push_str(&t.text),
        }
    }
    (out, names)
}

/// Driver-side binding (Bend `bind_back`): substitutes `params` into the
/// placeholders, in order, turning each back into a `:name` token. Returns
/// `None` on too few or too many names.
///
/// Spans of the rebuilt `:name` tokens are recomputed assuming the stream is
/// contiguous (as every lexer stream is), so for a lexed stream `ts`:
/// `bind_back(&rewrite_mysql_tokens(ts).0, &extract_params(ts)) == Some(ts)`.
pub fn bind_back(out_tokens: &[OutTok], params: &[String]) -> Option<Vec<Token>> {
    // Offset of the first token: derived from the first verbatim token and
    // the lengths of the parameters preceding it.
    let mut offset = 0;
    let mut preceding = 0;
    let mut used = 0;
    for o in out_tokens {
        match o {
            OutTok::Placeholder => {
                preceding += 1 + params.get(used)?.len();
                used += 1;
            }
            OutTok::Verbatim(t) => {
                offset = t.start.saturating_sub(preceding);
                break;
            }
        }
    }

    let mut names = params.iter();
    let mut tokens = Vec::with_capacity(out_tokens.len());
    for o in out_tokens {
        let t = match o {
            OutTok::Placeholder => {
                Token::new(TokenKind::Param, format!(":{}", names.next()?), offset)
            }
            OutTok::Verbatim(t) => t.clone(),
        };
        offset = t.end;
        tokens.push(t);
    }
    if names.next().is_some() {
        return None;
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bend_example() {
        let sql = "SELECT :a::int, ':b', /* :c */ :a";
        let (out, params) = rewrite_mysql_sql(sql);
        assert_eq!(out, "SELECT ?::int, ':b', /* :c */ ?");
        assert_eq!(params, vec!["a", "a"]);
        let toks = tokenize(sql);
        let (o, p) = rewrite_mysql_tokens(&toks);
        assert_eq!(bind_back(&o, &p), Some(toks));
        assert_eq!(bind_back(&o, &p[..1]), None);
        assert_eq!(bind_back(&o, &["a".into(), "a".into(), "x".into()]), None);
    }

    #[test]
    fn postgres_numbering() {
        let (sql, names) = rewrite_postgres_sql("SELECT :a, :b, :a -- :c");
        assert_eq!(sql, "SELECT $1, $2, $1 -- :c");
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(
            distinct_params(&tokenize("x = :b OR y = :a AND z = :b")),
            vec!["b", "a"]
        );
    }
}
