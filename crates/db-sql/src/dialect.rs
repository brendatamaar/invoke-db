//! B3 — dialect-aware identifier quoting and `${name}` substitution.
//!
//! Rust realisation of `specs/bend/quote_identifier.bend`:
//!
//! ```text
//! for all d: Dialect, name with is_valid_ident(name):
//!   lex_quoted_ident(d, quote_ident(d, name)) == Ok((name, ""))
//! ```
//!
//! * Postgres / SQLite: `"name"` with `"` escaped as `""`.
//! * MySQL: `` `name` `` with `` ` `` escaped as ``` `` ```.
//!
//! The other dialect's quote character is ordinary text inside the quotes.

use std::collections::BTreeMap;

use crate::lexer::{Token, TokenKind, tokenize};

/// SQL dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dialect {
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    MySql,
    /// SQLite.
    Sqlite,
}

impl Dialect {
    /// All supported dialects.
    pub const ALL: [Dialect; 3] = [Dialect::Postgres, Dialect::MySql, Dialect::Sqlite];

    /// The identifier delimiter of the dialect (Bend `delim(style(d))`).
    pub fn ident_quote(self) -> char {
        match self {
            Dialect::Postgres | Dialect::Sqlite => '"',
            Dialect::MySql => '`',
        }
    }
}

/// Why an identifier cannot be quoted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuoteError {
    /// The identifier is empty.
    #[error("identifier is empty")]
    EmptyIdentifier,
    /// The identifier contains a NUL character.
    #[error("identifier contains a NUL character")]
    ContainsNul,
}

/// Why a quoted identifier could not be lexed (Bend `LexError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuoteLexError {
    /// Input does not start with the dialect's delimiter.
    #[error("expected the dialect's identifier quote")]
    ExpectedQuote,
    /// Input ended before the closing delimiter.
    #[error("unterminated quoted identifier")]
    Unterminated,
    /// A NUL appeared inside the quotes.
    #[error("NUL character inside quoted identifier")]
    NulInIdent,
    /// Zero-length identifier (`""`).
    #[error("empty quoted identifier")]
    EmptyIdent,
}

/// Why `${name}` substitution failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubstituteError {
    /// No value was supplied for `${name}`.
    #[error("no value for ${{{name}}}")]
    Missing {
        /// The substitution variable name.
        name: String,
    },
    /// The supplied value is not a valid identifier.
    #[error("invalid identifier for ${{{name}}}: {source}")]
    InvalidIdentifier {
        /// The substitution variable name.
        name: String,
        /// Why the value was rejected.
        #[source]
        source: QuoteError,
    },
}

/// Valid identifier: non-empty and free of NUL (Bend `is_valid_ident`).
pub fn is_valid_ident(name: &str) -> bool {
    !name.is_empty() && !name.contains('\0')
}

/// Quotes `name` as an identifier of `dialect` (Bend `quote_ident`).
pub fn quote_ident(dialect: Dialect, name: &str) -> Result<String, QuoteError> {
    if name.is_empty() {
        return Err(QuoteError::EmptyIdentifier);
    }
    if name.contains('\0') {
        return Err(QuoteError::ContainsNul);
    }
    let q = dialect.ident_quote();
    let mut out = String::with_capacity(name.len() + 2);
    out.push(q);
    for c in name.chars() {
        if c == q {
            out.push(q);
        }
        out.push(c);
    }
    out.push(q);
    Ok(out)
}

/// Lexes exactly one quoted identifier of `dialect` from the front of
/// `input` (Bend `lex_quoted_ident`), returning the unescaped name and the
/// remaining input after the closing delimiter.
pub fn lex_quoted_ident(dialect: Dialect, input: &str) -> Result<(String, &str), QuoteLexError> {
    let q = dialect.ident_quote();
    let mut chars = input.char_indices();
    match chars.next() {
        Some((_, c)) if c == q => {}
        _ => return Err(QuoteLexError::ExpectedQuote),
    }
    let mut name = String::new();
    // `pend`: the previous character was a delimiter whose meaning (closing
    // delimiter or first half of an escaped pair) is not decided yet.
    let mut pend = false;
    for (i, c) in chars {
        if pend {
            if c == q {
                name.push(q);
                pend = false;
                continue;
            }
            return non_empty(name, &input[i..]);
        }
        if c == q {
            pend = true;
        } else if c == '\0' {
            return Err(QuoteLexError::NulInIdent);
        } else {
            name.push(c);
        }
    }
    if pend {
        non_empty(name, "")
    } else {
        Err(QuoteLexError::Unterminated)
    }
}

fn non_empty(name: String, rest: &str) -> Result<(String, &str), QuoteLexError> {
    if name.is_empty() {
        Err(QuoteLexError::EmptyIdent)
    } else {
        Ok((name, rest))
    }
}

/// Unquotes a [`TokenKind::QuotedIdent`] / [`TokenKind::Ident`] token text:
/// quoted text is unescaped with the matching dialect convention; anything
/// else is returned as is.
pub fn unquote_ident(text: &str) -> String {
    let dialect = match text.chars().next() {
        Some('"') => Dialect::Postgres,
        Some('`') => Dialect::MySql,
        _ => return text.to_string(),
    };
    match lex_quoted_ident(dialect, text) {
        Ok((name, _)) => name,
        Err(_) => text[1..].to_string(),
    }
}

/// Names of the `${name}` substitution variables in `tokens`, in occurrence
/// order (duplicates included).
pub fn subst_var_names(tokens: &[Token]) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|t| t.subst_name().map(str::to_string))
        .collect()
}

/// Replaces every `${name}` token of `sql` (never inside strings, comments,
/// dollar-quoted bodies or quoted identifiers) by `values[name]` quoted as an
/// identifier of `dialect`.
pub fn substitute_identifiers(
    dialect: Dialect,
    sql: &str,
    values: &BTreeMap<String, String>,
) -> Result<String, SubstituteError> {
    let mut out = String::with_capacity(sql.len());
    for t in tokenize(sql) {
        if t.kind != TokenKind::SubstVar {
            out.push_str(&t.text);
            continue;
        }
        let name = t.subst_name().unwrap_or_default();
        let value = values.get(name).ok_or_else(|| SubstituteError::Missing {
            name: name.to_string(),
        })?;
        let quoted =
            quote_ident(dialect, value).map_err(|source| SubstituteError::InvalidIdentifier {
                name: name.to_string(),
                source,
            })?;
        out.push_str(&quoted);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bend_examples() {
        assert_eq!(quote_ident(Dialect::MySql, "a`b").unwrap(), "`a``b`");
        assert_eq!(
            lex_quoted_ident(Dialect::Sqlite, "\"a\" b"),
            Ok(("a".to_string(), " b"))
        );
        assert_eq!(
            lex_quoted_ident(Dialect::Postgres, "\"\""),
            Err(QuoteLexError::EmptyIdent)
        );
        assert_eq!(
            lex_quoted_ident(Dialect::MySql, "`\0`"),
            Err(QuoteLexError::NulInIdent)
        );
        assert_eq!(
            lex_quoted_ident(Dialect::MySql, "\"a\""),
            Err(QuoteLexError::ExpectedQuote)
        );
        assert_eq!(
            lex_quoted_ident(Dialect::Postgres, "\"ab"),
            Err(QuoteLexError::Unterminated)
        );
        assert_eq!(
            quote_ident(Dialect::Postgres, ""),
            Err(QuoteError::EmptyIdentifier)
        );
        assert_eq!(
            quote_ident(Dialect::Postgres, "a\0"),
            Err(QuoteError::ContainsNul)
        );
    }

    #[test]
    fn substitution() {
        let mut v = BTreeMap::new();
        v.insert("t".to_string(), "My \"Table\"".to_string());
        let sql = "SELECT * FROM ${t} WHERE x = '${t}' -- ${t}";
        assert_eq!(
            substitute_identifiers(Dialect::Postgres, sql, &v).unwrap(),
            "SELECT * FROM \"My \"\"Table\"\"\" WHERE x = '${t}' -- ${t}"
        );
        assert_eq!(
            substitute_identifiers(Dialect::MySql, "SELECT ${t}", &v).unwrap(),
            "SELECT `My \"Table\"`"
        );
        assert_eq!(
            substitute_identifiers(Dialect::MySql, "SELECT ${u}", &v),
            Err(SubstituteError::Missing { name: "u".into() })
        );
        v.insert("e".into(), String::new());
        assert!(matches!(
            substitute_identifiers(Dialect::Sqlite, "SELECT ${e}", &v),
            Err(SubstituteError::InvalidIdentifier { .. })
        ));
    }

    #[test]
    fn unquote() {
        assert_eq!(unquote_ident("\"a\"\"b\""), "a\"b");
        assert_eq!(unquote_ident("`x`"), "x");
        assert_eq!(unquote_ident("plain"), "plain");
    }
}
