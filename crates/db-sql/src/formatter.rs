//! Basic token-based SQL formatter.
//!
//! The output depends only on the sequence of non-whitespace tokens of the
//! input, and the formatter only ever inserts or removes whitespace (plus
//! uppercasing reserved keywords). Re-lexing the output yields the same
//! non-whitespace tokens, so formatting is idempotent:
//! `format_sql(&format_sql(s)) == format_sql(s)`.
//!
//! Strings, comments, dollar-quoted bodies, quoted identifiers, `:params`,
//! `${vars}` and `::casts` are emitted verbatim.
//!
//! Layout: each clause (`SELECT`, `FROM`, `WHERE`, `JOIN`, `GROUP BY`, ...)
//! starts a new line; `AND`/`OR` in `WHERE`/`HAVING`/`JOIN ... ON` start an
//! indented continuation line; parenthesised subqueries are indented one
//! level; statements are separated by a blank line.

use crate::lexer::{Token, TokenKind, tokenize};

/// Formatter options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOptions {
    /// Spaces per indentation level.
    pub indent: usize,
    /// Uppercase reserved keywords.
    pub uppercase_keywords: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        FormatOptions {
            indent: 2,
            uppercase_keywords: true,
        }
    }
}

/// Formats `sql` with the default options.
pub fn format_sql(sql: &str) -> String {
    format_sql_with(sql, &FormatOptions::default())
}

/// Formats `sql` with `opts`.
pub fn format_sql_with(sql: &str, opts: &FormatOptions) -> String {
    let tokens: Vec<Token> = tokenize(sql)
        .into_iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .collect();
    let mut parts = Vec::new();
    let mut cur: Vec<Token> = Vec::new();
    for t in tokens {
        if t.kind == TokenKind::Semicolon {
            if !cur.is_empty() {
                parts.push(format_statement(&cur, true, opts));
            }
            cur.clear();
        } else {
            cur.push(t);
        }
    }
    if !cur.is_empty() {
        parts.push(format_statement(&cur, false, opts));
    }
    parts.join("\n\n")
}

/// Keywords the formatter uppercases (reserved words that are not plausible
/// unquoted table names, so uppercasing never changes MySQL name lookup).
const UPPERCASE: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "CHECK",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRIMARY",
    "RECURSIVE",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SET",
    "SOME",
    "TABLE",
    "THEN",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Keywords written directly before `(` (`CAST(x AS int)`).
const CALL_KEYWORDS: &[&str] = &["CAST", "ANY", "SOME"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clause {
    With,
    Select,
    From,
    Join,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Limit,
    Offset,
    SetOp,
    InsertInto,
    Values,
    Update,
    Set,
    Delete,
    Returning,
    Window,
}

const CLAUSES: &[(&[&str], Clause)] = &[
    (&["LEFT", "OUTER", "JOIN"], Clause::Join),
    (&["RIGHT", "OUTER", "JOIN"], Clause::Join),
    (&["FULL", "OUTER", "JOIN"], Clause::Join),
    (&["LEFT", "JOIN"], Clause::Join),
    (&["RIGHT", "JOIN"], Clause::Join),
    (&["FULL", "JOIN"], Clause::Join),
    (&["INNER", "JOIN"], Clause::Join),
    (&["CROSS", "JOIN"], Clause::Join),
    (&["NATURAL", "JOIN"], Clause::Join),
    (&["JOIN"], Clause::Join),
    (&["GROUP", "BY"], Clause::GroupBy),
    (&["ORDER", "BY"], Clause::OrderBy),
    (&["UNION", "ALL"], Clause::SetOp),
    (&["UNION"], Clause::SetOp),
    (&["INTERSECT"], Clause::SetOp),
    (&["EXCEPT"], Clause::SetOp),
    (&["INSERT", "INTO"], Clause::InsertInto),
    (&["DELETE", "FROM"], Clause::Delete),
    (&["DELETE"], Clause::Delete),
    (&["UPDATE"], Clause::Update),
    (&["WITH"], Clause::With),
    (&["SELECT"], Clause::Select),
    (&["FROM"], Clause::From),
    (&["WHERE"], Clause::Where),
    (&["HAVING"], Clause::Having),
    (&["LIMIT"], Clause::Limit),
    (&["OFFSET"], Clause::Offset),
    (&["VALUES"], Clause::Values),
    (&["SET"], Clause::Set),
    (&["RETURNING"], Clause::Returning),
    (&["WINDOW"], Clause::Window),
];

/// A parenthesis level. The root level and subquery parens are blocks, in
/// which clause keywords break lines.
struct Frame {
    block: bool,
    clause: Option<Clause>,
    between: usize,
}

/// What was emitted last (for spacing decisions).
#[derive(Clone)]
struct Prev {
    kind: TokenKind,
    upper: String,
    unary: bool,
}

struct Emitter {
    buf: String,
    line_start: bool,
    indent: usize,
}

impl Emitter {
    fn break_line(&mut self, indent: usize) {
        if !self.line_start {
            self.buf.push('\n');
            self.line_start = true;
        }
        self.indent = indent;
    }

    fn put(&mut self, text: &str, space: bool) {
        if self.line_start {
            self.buf.extend(std::iter::repeat_n(' ', self.indent));
        } else if space {
            self.buf.push(' ');
        }
        self.buf.push_str(text);
        self.line_start = false;
    }
}

fn is_kw(tokens: &[Token], i: usize, kw: &str) -> bool {
    tokens.get(i).is_some_and(|t| t.is_keyword(kw))
}

/// `true` for a quoted identifier that is not closed on its line (the lexer
/// stops it at end of line), so nothing may follow it on the same line.
fn unterminated_quoted(t: &Token) -> bool {
    if t.kind != TokenKind::QuotedIdent {
        return false;
    }
    let bytes = t.text.as_bytes();
    let q = bytes[0];
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == q {
            if bytes.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1 != bytes.len();
        }
        i += 1;
    }
    true
}

fn needs_space(prev: Option<&Prev>, kind: TokenKind, upper: &str, call_ctx: bool) -> bool {
    use TokenKind::*;
    let Some(p) = prev else { return false };
    if matches!(kind, Comma | Semicolon | RParen) || p.kind == LParen {
        return false;
    }
    if p.unary
        && matches!(
            kind,
            Number | Ident | QuotedIdent | Param | SubstVar | LParen
        )
    {
        return false;
    }
    if kind == Dot {
        return !matches!(p.kind, Ident | QuotedIdent | SubstVar);
    }
    if p.kind == Dot {
        // Never glue a keyword: the lexer reads a word directly after `.`
        // as an identifier, which would change the token.
        let glue =
            matches!(kind, Ident | QuotedIdent | SubstVar) || (kind == Operator && upper == "*");
        return !glue;
    }
    if kind == PgCast {
        return !matches!(
            p.kind,
            Ident
                | QuotedIdent
                | RParen
                | Number
                | StringLit
                | Param
                | SubstVar
                | Keyword
                | DollarQuote
                | PgCast
        );
    }
    if kind == LParen {
        let glue = matches!(p.kind, PgCast)
            || (call_ctx && matches!(p.kind, Ident | QuotedIdent))
            || (p.kind == Keyword && CALL_KEYWORDS.contains(&p.upper.as_str()));
        return !glue;
    }
    true
}

fn format_statement(tokens: &[Token], terminated: bool, opts: &FormatOptions) -> String {
    let mut em = Emitter {
        buf: String::new(),
        line_start: true,
        indent: 0,
    };
    let mut frames = vec![Frame {
        block: true,
        clause: None,
        between: 0,
    }];
    let mut prev: Option<Prev> = None;
    // Previous non-comment token index (for clause conditions).
    let mut prev_sig: Option<usize> = None;
    let mut pending_newline = false;

    let level = |frames: &[Frame]| frames.iter().filter(|f| f.block).count() - 1;
    let cont_indent = |frames: &[Frame]| {
        let top = frames.last().expect("root frame");
        opts.indent * level(frames) + if top.clause.is_some() { opts.indent } else { 0 }
    };

    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let kind = t.kind;
        if pending_newline {
            em.break_line(cont_indent(&frames));
            pending_newline = false;
        }
        let base = opts.indent * level(&frames);
        let top_block = frames.last().is_some_and(|f| f.block);

        // Clause keywords start a new line at the current block level.
        let clause = (kind == TokenKind::Keyword && top_block)
            .then(|| match_clause(tokens, i, prev_sig, &frames))
            .flatten();
        if let Some((words, clause)) = clause {
            em.break_line(base);
            for (k, w) in tokens[i..i + words].iter().enumerate() {
                let text = keyword_text(w, opts);
                em.put(&text, k > 0);
            }
            let top = frames.last_mut().expect("root frame");
            top.clause = Some(clause);
            top.between = 0;
            let last = &tokens[i + words - 1];
            prev = Some(Prev {
                kind: TokenKind::Keyword,
                upper: last.text.to_ascii_uppercase(),
                unary: false,
            });
            i += words;
            prev_sig = Some(i - 1);
            continue;
        }

        let upper = t.text.to_ascii_uppercase();
        let mut text = t.text.clone();
        if kind == TokenKind::Keyword {
            text = keyword_text(t, opts);
            let top = frames.last_mut().expect("root frame");
            match upper.as_str() {
                "BETWEEN" => top.between += 1,
                "AND" | "OR" if top.block => {
                    let breaks = matches!(
                        top.clause,
                        Some(Clause::Where | Clause::Having | Clause::Join)
                    );
                    if upper == "AND" && top.between > 0 {
                        top.between -= 1;
                    } else if breaks {
                        em.break_line(base + opts.indent);
                    }
                }
                _ => {}
            }
        }

        let call_ctx = !matches!(
            frames.last().and_then(|f| f.clause),
            None | Some(
                Clause::InsertInto | Clause::From | Clause::Join | Clause::Update | Clause::With
            )
        );

        match kind {
            TokenKind::LParen => {
                let space = needs_space(prev.as_ref(), kind, &upper, call_ctx);
                em.put(&text, space);
                let next_sig = tokens[i + 1..]
                    .iter()
                    .position(|t| !t.kind.is_comment())
                    .map(|k| i + 1 + k);
                let block = next_sig
                    .is_some_and(|j| is_kw(tokens, j, "SELECT") || is_kw(tokens, j, "WITH"));
                frames.push(Frame {
                    block,
                    clause: None,
                    between: 0,
                });
            }
            TokenKind::RParen => {
                if frames.len() > 1 {
                    let f = frames.pop().expect("frame");
                    if f.block {
                        em.break_line(opts.indent * level(&frames));
                    }
                }
                let space = needs_space(prev.as_ref(), kind, &upper, call_ctx);
                em.put(&text, space);
            }
            _ => {
                let space = needs_space(prev.as_ref(), kind, &upper, call_ctx);
                em.put(&text, space);
                if kind == TokenKind::LineComment || unterminated_quoted(t) {
                    pending_newline = true;
                }
            }
        }

        let unary = kind == TokenKind::Operator
            && (t.text == "-" || t.text == "+")
            && prev.as_ref().is_none_or(|p| {
                matches!(
                    p.kind,
                    TokenKind::Operator | TokenKind::LParen | TokenKind::Comma | TokenKind::Keyword
                )
            });
        prev = Some(Prev { kind, upper, unary });
        if !kind.is_comment() {
            prev_sig = Some(i);
        }
        i += 1;
    }

    if terminated {
        if pending_newline {
            em.break_line(cont_indent(&frames));
        }
        em.put(";", false);
    }
    em.buf
}

fn keyword_text(t: &Token, opts: &FormatOptions) -> String {
    let upper = t.text.to_ascii_uppercase();
    if opts.uppercase_keywords && UPPERCASE.contains(&upper.as_str()) {
        upper
    } else {
        t.text.clone()
    }
}

/// Matches a clause keyword sequence at `i`; returns its word count.
fn match_clause(
    tokens: &[Token],
    i: usize,
    prev_sig: Option<usize>,
    frames: &[Frame],
) -> Option<(usize, Clause)> {
    let prev_kw = |kw: &str| prev_sig.is_some_and(|p| is_kw(tokens, p, kw));
    let prev_is_rparen = prev_sig.is_some_and(|p| tokens[p].kind == TokenKind::RParen);
    let at_start = prev_sig.is_none();
    let top_clause = frames.last().and_then(|f| f.clause);
    for (words, clause) in CLAUSES {
        if !words
            .iter()
            .enumerate()
            .all(|(k, w)| is_kw(tokens, i + k, w))
        {
            continue;
        }
        let ok = match clause {
            Clause::InsertInto | Clause::Update | Clause::Delete => at_start || prev_is_rparen,
            Clause::With => at_start,
            Clause::Set => top_clause == Some(Clause::Update),
            Clause::From => !prev_kw("DISTINCT"),
            _ => true,
        };
        return ok.then_some((words.len(), *clause));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_layout() {
        let sql = "select a, count(*) from users u left join orders o on o.user_id = u.id and o.x between 1 and 2 where u.id = :id and u.name like 'x%' group by a order by a desc limit 10";
        let expected = "SELECT a, count(*)\nFROM users u\nLEFT JOIN orders o ON o.user_id = u.id\n  AND o.x BETWEEN 1 AND 2\nWHERE u.id = :id\n  AND u.name LIKE 'x%'\nGROUP BY a\nORDER BY a DESC\nLIMIT 10";
        assert_eq!(format_sql(sql), expected);
        assert_eq!(format_sql(expected), expected);
    }

    #[test]
    fn subquery_and_multiple_statements() {
        let sql = "delete from t where id in (select id from u where x::int > -1);update t set a=1,b='x;y' where c";
        let out = format_sql(sql);
        assert_eq!(
            out,
            "DELETE FROM t\nWHERE id IN (\n  SELECT id\n  FROM u\n  WHERE x::int > -1\n);\n\nUPDATE t\nSET a = 1, b = 'x;y'\nWHERE c"
        );
        assert_eq!(format_sql(&out), out);
    }

    #[test]
    fn verbatim_tokens() {
        let sql = "select $f$ a\n b $f$, ${tbl}.col, '' -- note\nfrom \"T\"";
        let out = format_sql(sql);
        assert_eq!(
            out,
            "SELECT $f$ a\n b $f$, ${tbl}.col, '' -- note\nFROM \"T\""
        );
        assert_eq!(format_sql(&out), out);
    }
}
