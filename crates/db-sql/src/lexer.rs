//! B1 — incremental, per-line SQL lexer.
//!
//! Rust realisation of `specs/bend/lexer_incremental.bend`.
//!
//! A document is a sequence of lines. Each line is lexed by [`lex_line`], a
//! pure function of `(start_state, line_text)`, which yields the line's tokens
//! plus the [`LineState`] the line ends in. That end state is the *only* thing
//! carried across a line break, so the editor can cache one [`LineEntry`] per
//! line ([`LineCache`]) and, after an edit, re-lex only from the edited line
//! until a freshly computed state equals the cached one (early cutoff, Bend
//! `relex_scan` / `relex_pick`).
//!
//! # B1 law
//!
//! For every document and every edit, the incrementally maintained cache is
//! identical to a from-scratch lexing of the edited document:
//!
//! ```text
//! cache.apply_edit(..)  ==>  cache.lines() == lex_full(edited)
//!                            cache.flatten_tokens() == lex_full_tokens(edited)
//! ```
//!
//! # Line splitting
//!
//! Lines are split exactly like `ropey` (default `unicode_lines` feature):
//! `\n`, `\r\n`, `\r`, VT, FF, NEL, LS and PS all end a line, and a document
//! with `n` line breaks has `n + 1` lines. [`split_lines`] (used by
//! [`lex_full`]) and [`LineCache`] (reading a [`Rope`]) therefore always agree
//! on line boundaries. Line terminators are never part of a line's tokens; the
//! flattened document streams represent each one as a [`TokenKind::Whitespace`]
//! token so that document token streams are gap-free.
//!
//! # Multi-line constructs
//!
//! Block comments (nested, like Postgres), single-quoted strings (with `''`
//! escapes) and Postgres dollar-quoted bodies may span lines: they produce one
//! fragment token per line they touch (Bend: "a comment / string /
//! dollar-quoted body that spans several lines yields one fragment token on
//! each line it touches"). [`tokenize`] merges those fragments back into one
//! token per construct, which is what the splitter, binder, formatter and
//! autocomplete consume.

use std::borrow::Cow;
use std::ops::Range;

use ropey::Rope;

// ---------------------------------------------------------------------------
// States and tokens
// ---------------------------------------------------------------------------

/// End-of-line lexer state: the only information carried across a line
/// break (Bend `St`). `PartialEq`/`Eq` are derived, hence sound (Bend
/// `st_eq_sound`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum LineState {
    /// Plain SQL.
    #[default]
    Normal,
    /// Inside a (possibly nested) `/* ... */` block comment.
    InBlockComment {
        /// Current nesting depth (always `>= 1` when produced by the lexer).
        depth: usize,
    },
    /// Inside a `'...'` string literal.
    InSingleQuote,
    /// Inside a Postgres `$tag$ ... $tag$` dollar-quoted body.
    InDollarQuote {
        /// The opening tag (without the `$` delimiters; may be empty).
        tag: String,
    },
}

impl LineState {
    /// `true` for [`LineState::Normal`].
    pub fn is_normal(&self) -> bool {
        matches!(self, LineState::Normal)
    }
}

/// Lexical category of a [`Token`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// SQL keyword (case-insensitive match against the keyword table). A word
    /// directly after a `.` is always an [`TokenKind::Ident`] (`t.where`).
    Keyword,
    /// Unquoted identifier.
    Ident,
    /// `"..."` or `` `...` `` quoted identifier (single line; may be
    /// unterminated at end of line).
    QuotedIdent,
    /// Numeric literal.
    Number,
    /// `'...'` string literal (or a per-line fragment of a multi-line one).
    StringLit,
    /// `$tag$...$tag$` dollar-quoted string (or a per-line fragment).
    DollarQuote,
    /// `-- ...` up to end of line.
    LineComment,
    /// `/* ... */` (nested) block comment (or a per-line fragment).
    BlockComment,
    /// Postgres cast `::type` (or a bare `::`). Never a parameter.
    PgCast,
    /// Named bind parameter `:name`.
    Param,
    /// Identifier substitution variable `${name}`.
    SubstVar,
    /// `;`
    Semicolon,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `,`
    Comma,
    /// `.`
    Dot,
    /// Operator such as `=`, `<>`, `||`, `->>`, `:=`.
    Operator,
    /// Whitespace run, or a line terminator in document-level streams.
    Whitespace,
    /// Anything else (a lone `$`, `$1`, stray characters).
    Unknown,
}

impl TokenKind {
    /// Whitespace and comments.
    pub fn is_trivia(self) -> bool {
        matches!(
            self,
            TokenKind::Whitespace | TokenKind::LineComment | TokenKind::BlockComment
        )
    }

    /// Line or block comment.
    pub fn is_comment(self) -> bool {
        matches!(self, TokenKind::LineComment | TokenKind::BlockComment)
    }

    /// Tokens whose payload is opaque text (string, comment, dollar-quoted
    /// body, quoted identifier): no `;`, `WHERE` or `:name` inside them is
    /// ever significant.
    pub fn is_opaque(self) -> bool {
        matches!(
            self,
            TokenKind::StringLit
                | TokenKind::DollarQuote
                | TokenKind::LineComment
                | TokenKind::BlockComment
                | TokenKind::QuotedIdent
        )
    }
}

/// A lexed token: its kind, verbatim source text and byte span.
///
/// Spans are relative to the line inside a [`LineEntry`], and relative to the
/// document in flattened streams ([`lex_full_tokens`], [`tokenize`],
/// [`LineCache::flatten_tokens`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Token {
    /// Lexical category.
    pub kind: TokenKind,
    /// Verbatim source text.
    pub text: String,
    /// Start byte offset (inclusive).
    pub start: usize,
    /// End byte offset (exclusive); always `start + text.len()`.
    pub end: usize,
}

impl Token {
    /// Builds a token at `start`; `end` is derived from the text length.
    pub fn new(kind: TokenKind, text: impl Into<String>, start: usize) -> Self {
        let text = text.into();
        let end = start + text.len();
        Token {
            kind,
            text,
            start,
            end,
        }
    }

    /// Copy of the token with its span moved by `offset` bytes.
    pub fn shifted(&self, offset: usize) -> Token {
        Token {
            kind: self.kind,
            text: self.text.clone(),
            start: self.start + offset,
            end: self.end + offset,
        }
    }

    /// Byte span `start..end`.
    pub fn span(&self) -> Range<usize> {
        self.start..self.end
    }

    /// `true` if this is a [`TokenKind::Keyword`] equal to `kw`
    /// (ASCII case-insensitive).
    pub fn is_keyword(&self, kw: &str) -> bool {
        self.kind == TokenKind::Keyword && self.text.eq_ignore_ascii_case(kw)
    }

    /// Name of a `:name` parameter token (without the colon).
    pub fn param_name(&self) -> Option<&str> {
        (self.kind == TokenKind::Param).then(|| &self.text[1..])
    }

    /// Name of a `${name}` substitution token (without `${` and `}`).
    pub fn subst_name(&self) -> Option<&str> {
        (self.kind == TokenKind::SubstVar).then(|| &self.text[2..self.text.len() - 1])
    }
}

/// Cached lexing result of one line (Bend `Entry`, plus the line's start
/// state and its byte geometry).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct LineEntry {
    /// State the line was lexed from (end state of the previous line).
    pub start_state: LineState,
    /// State at the end of the line.
    pub end_state: LineState,
    /// Tokens of the line content, with line-relative spans.
    pub tokens: Vec<Token>,
    /// Byte length of the line content (without terminator).
    pub content_len: usize,
    /// The line terminator (`""` for the last line).
    pub eol: &'static str,
}

impl LineEntry {
    /// Lexes `content` (a line without its terminator) from `start_state`.
    pub fn lex(start_state: &LineState, content: &str, eol: &'static str) -> Self {
        let (tokens, end_state) = lex_line(start_state, content);
        LineEntry {
            start_state: start_state.clone(),
            end_state,
            tokens,
            content_len: content.len(),
            eol,
        }
    }

    /// Byte length of the line including its terminator.
    pub fn byte_len(&self) -> usize {
        self.content_len + self.eol.len()
    }
}

// ---------------------------------------------------------------------------
// Keywords
// ---------------------------------------------------------------------------

/// Keyword table (uppercase, sorted for binary search).
pub const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DATABASE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DESCRIBE",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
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
    "MERGE",
    "NATURAL",
    "NOT",
    "NOTHING",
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
    "RENAME",
    "RESTRICT",
    "RETURNING",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "SAVEPOINT",
    "SCHEMA",
    "SELECT",
    "SEQUENCE",
    "SET",
    "SIMILAR",
    "SOME",
    "TABLE",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

const MAX_KEYWORD_LEN: usize = 16;

/// `true` if `word` is a SQL keyword (ASCII case-insensitive).
pub fn is_keyword(word: &str) -> bool {
    if word.len() > MAX_KEYWORD_LEN || !word.is_ascii() {
        return false;
    }
    let mut buf = [0u8; MAX_KEYWORD_LEN];
    for (slot, b) in buf.iter_mut().zip(word.bytes()) {
        *slot = b.to_ascii_uppercase();
    }
    match std::str::from_utf8(&buf[..word.len()]) {
        Ok(upper) => KEYWORDS.binary_search(&upper).is_ok(),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Character classes
// ---------------------------------------------------------------------------

fn ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Characters of a parameter name, dollar tag, substitution name or cast type.
fn name_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Multi-character operators, longest first.
const MULTI_OPS: &[&str] = &[
    "->>", "#>>", "!~*", "->", "#>", "<=", ">=", "<>", "!=", "||", "@>", "<@", "=>", "&&", "<<",
    ">>", "!~", "~*", "??",
];

const OP_CHARS: &str = "+-*/<>=~!@#%^&|?[]{}";

// ---------------------------------------------------------------------------
// The line lexer
// ---------------------------------------------------------------------------

struct LineLexer<'a> {
    src: &'a str,
    pos: usize,
    tokens: Vec<Token>,
}

impl<'a> LineLexer<'a> {
    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_nth(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    fn push(&mut self, kind: TokenKind, start: usize, end: usize) {
        if end > start {
            self.tokens
                .push(Token::new(kind, &self.src[start..end], start));
        }
    }

    fn eat_while(&mut self, pred: impl Fn(char) -> bool) {
        while let Some(c) = self.peek() {
            if !pred(c) {
                break;
            }
            self.pos += c.len_utf8();
        }
    }

    /// Body of a block comment at `depth`; the token starts at `start`.
    fn block_body(&mut self, start: usize, depth: usize) -> LineState {
        let bytes = self.src.as_bytes();
        let mut depth = depth.max(1);
        while self.pos < bytes.len() {
            let b = bytes[self.pos];
            let next = bytes.get(self.pos + 1).copied();
            if b == b'*' && next == Some(b'/') {
                self.pos += 2;
                if depth <= 1 {
                    self.push(TokenKind::BlockComment, start, self.pos);
                    return LineState::Normal;
                }
                depth -= 1;
            } else if b == b'/' && next == Some(b'*') {
                self.pos += 2;
                depth += 1;
            } else {
                self.pos += 1;
            }
        }
        self.push(TokenKind::BlockComment, start, self.pos);
        LineState::InBlockComment { depth }
    }

    /// Body of a single-quoted string; the token starts at `start`.
    fn string_body(&mut self, start: usize) -> LineState {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            if bytes[self.pos] == b'\'' {
                if bytes.get(self.pos + 1) == Some(&b'\'') {
                    self.pos += 2;
                } else {
                    self.pos += 1;
                    self.push(TokenKind::StringLit, start, self.pos);
                    return LineState::Normal;
                }
            } else {
                self.pos += 1;
            }
        }
        self.push(TokenKind::StringLit, start, self.pos);
        LineState::InSingleQuote
    }

    /// Body of a dollar-quoted string tagged `tag`; the token starts at `start`.
    fn dollar_body(&mut self, start: usize, tag: &str) -> LineState {
        let closer = format!("${tag}$");
        match self.src[self.pos..].find(&closer) {
            Some(i) => {
                self.pos += i + closer.len();
                self.push(TokenKind::DollarQuote, start, self.pos);
                LineState::Normal
            }
            None => {
                self.pos = self.src.len();
                self.push(TokenKind::DollarQuote, start, self.pos);
                LineState::InDollarQuote {
                    tag: tag.to_string(),
                }
            }
        }
    }

    /// Quoted identifier delimited by `q` (single line, `qq` escapes).
    fn quoted_ident(&mut self, start: usize, q: u8) {
        let bytes = self.src.as_bytes();
        self.pos += 1;
        while self.pos < bytes.len() {
            if bytes[self.pos] == q {
                if bytes.get(self.pos + 1) == Some(&q) {
                    self.pos += 2;
                } else {
                    self.pos += 1;
                    break;
                }
            } else {
                self.pos += 1;
            }
        }
        self.push(TokenKind::QuotedIdent, start, self.pos);
    }

    /// `$`: substitution variable, dollar-quote opener, `$1`, or a lone `$`.
    /// Returns the state if a dollar quote stays open at end of line.
    fn dollar(&mut self, start: usize) -> Option<LineState> {
        match self.peek_nth(1) {
            Some('{') => {
                let name_start = self.pos + 2;
                let mut p = name_start;
                for c in self.src[name_start..].chars() {
                    if !name_continue(c) {
                        break;
                    }
                    p += c.len_utf8();
                }
                if p > name_start && self.src[p..].starts_with('}') {
                    self.pos = p + 1;
                    self.push(TokenKind::SubstVar, start, self.pos);
                } else {
                    self.pos += 1;
                    self.push(TokenKind::Unknown, start, self.pos);
                }
                None
            }
            Some(c) if c == '$' || ident_start(c) => {
                let tag_start = self.pos + 1;
                let mut p = tag_start;
                for c in self.src[tag_start..].chars() {
                    if !name_continue(c) {
                        break;
                    }
                    p += c.len_utf8();
                }
                if self.src[p..].starts_with('$') {
                    let tag = self.src[tag_start..p].to_string();
                    self.pos = p + 1;
                    let st = self.dollar_body(start, &tag);
                    (!st.is_normal()).then_some(st)
                } else {
                    self.pos += 1;
                    self.push(TokenKind::Unknown, start, self.pos);
                    None
                }
            }
            Some(c) if c.is_ascii_digit() => {
                self.pos += 1;
                self.eat_while(|c| c.is_ascii_digit());
                self.push(TokenKind::Unknown, start, self.pos);
                None
            }
            _ => {
                self.pos += 1;
                self.push(TokenKind::Unknown, start, self.pos);
                None
            }
        }
    }

    /// `:` — `::type` cast, `:name` parameter, `:=` or a lone `:`.
    fn colon(&mut self, start: usize) {
        match self.peek_nth(1) {
            Some(':') => {
                self.pos += 2;
                if self.peek().is_some_and(ident_start) {
                    self.eat_while(name_continue);
                }
                self.push(TokenKind::PgCast, start, self.pos);
            }
            Some(c) if ident_start(c) => {
                self.pos += 1;
                self.eat_while(name_continue);
                self.push(TokenKind::Param, start, self.pos);
            }
            Some('=') => {
                self.pos += 2;
                self.push(TokenKind::Operator, start, self.pos);
            }
            _ => {
                self.pos += 1;
                self.push(TokenKind::Operator, start, self.pos);
            }
        }
    }

    fn number(&mut self, start: usize) {
        self.eat_while(|c| c.is_ascii_digit());
        if self.peek() == Some('.') && self.peek_nth(1).is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
            self.eat_while(|c| c.is_ascii_digit());
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let n1 = self.peek_nth(1);
            let n2 = self.peek_nth(2);
            if n1.is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
                self.eat_while(|c| c.is_ascii_digit());
            } else if matches!(n1, Some('+' | '-')) && n2.is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 2;
                self.eat_while(|c| c.is_ascii_digit());
            }
        }
        // Absorb trailing word characters (`0xFF`, `1abc`) into the literal.
        self.eat_while(name_continue);
        self.push(TokenKind::Number, start, self.pos);
    }

    fn word(&mut self, start: usize) {
        self.eat_while(ident_continue);
        let after_dot = self.tokens.last().is_some_and(|t| t.kind == TokenKind::Dot);
        let kind = if !after_dot && is_keyword(&self.src[start..self.pos]) {
            TokenKind::Keyword
        } else {
            TokenKind::Ident
        };
        self.push(kind, start, self.pos);
    }

    fn operator(&mut self, start: usize, c: char) {
        let rest = &self.src[self.pos..];
        if let Some(op) = MULTI_OPS.iter().find(|op| rest.starts_with(**op)) {
            self.pos += op.len();
            self.push(TokenKind::Operator, start, self.pos);
        } else {
            self.pos += c.len_utf8();
            let kind = if OP_CHARS.contains(c) {
                TokenKind::Operator
            } else {
                TokenKind::Unknown
            };
            self.push(kind, start, self.pos);
        }
    }

    /// Plain SQL from the current position to end of line.
    fn run_normal(&mut self) -> LineState {
        while let Some(c) = self.peek() {
            let start = self.pos;
            let next = self.peek_nth(1);
            match c {
                c if c.is_whitespace() => {
                    self.eat_while(char::is_whitespace);
                    self.push(TokenKind::Whitespace, start, self.pos);
                }
                '-' if next == Some('-') => {
                    self.pos = self.src.len();
                    self.push(TokenKind::LineComment, start, self.pos);
                }
                '/' if next == Some('*') => {
                    self.pos += 2;
                    let st = self.block_body(start, 1);
                    if !st.is_normal() {
                        return st;
                    }
                }
                '\'' => {
                    self.pos += 1;
                    let st = self.string_body(start);
                    if !st.is_normal() {
                        return st;
                    }
                }
                '"' => self.quoted_ident(start, b'"'),
                '`' => self.quoted_ident(start, b'`'),
                '$' => {
                    if let Some(st) = self.dollar(start) {
                        return st;
                    }
                }
                ':' => self.colon(start),
                ';' | '(' | ')' | ',' | '.' => {
                    self.pos += 1;
                    let kind = match c {
                        ';' => TokenKind::Semicolon,
                        '(' => TokenKind::LParen,
                        ')' => TokenKind::RParen,
                        ',' => TokenKind::Comma,
                        _ => TokenKind::Dot,
                    };
                    self.push(kind, start, self.pos);
                }
                c if c.is_ascii_digit() => self.number(start),
                c if ident_start(c) => self.word(start),
                c => self.operator(start, c),
            }
        }
        LineState::Normal
    }
}

/// Lexes one line (without its terminator) starting from `start_state`
/// (Bend `lex_line`). Pure and deterministic in `(start_state, line)`.
///
/// Returns the line's tokens (line-relative spans, no empty tokens) and the
/// state at the end of the line.
pub fn lex_line(start_state: &LineState, line: &str) -> (Vec<Token>, LineState) {
    let mut lx = LineLexer {
        src: line,
        pos: 0,
        tokens: Vec::new(),
    };
    let entered = match start_state {
        LineState::Normal => LineState::Normal,
        LineState::InBlockComment { depth } => lx.block_body(0, *depth),
        LineState::InSingleQuote => lx.string_body(0),
        LineState::InDollarQuote { tag } => lx.dollar_body(0, tag),
    };
    let end = if entered.is_normal() {
        lx.run_normal()
    } else {
        entered
    };
    (lx.tokens, end)
}

// ---------------------------------------------------------------------------
// Line splitting (ropey-compatible)
// ---------------------------------------------------------------------------

fn break_str(c: char) -> Option<&'static str> {
    Some(match c {
        '\n' => "\n",
        '\r' => "\r",
        '\u{0B}' => "\u{0B}",
        '\u{0C}' => "\u{0C}",
        '\u{85}' => "\u{85}",
        '\u{2028}' => "\u{2028}",
        '\u{2029}' => "\u{2029}",
        _ => return None,
    })
}

/// Splits `doc` into `(content, terminator)` pairs using ropey's line-break
/// rules. Always yields at least one (possibly empty) line; a trailing
/// terminator yields a final empty line, like `Rope::lines()`.
pub fn split_lines(doc: &str) -> Vec<(&str, &'static str)> {
    let mut out = Vec::new();
    let mut line_start = 0;
    let mut iter = doc.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if let Some(mut eol) = break_str(c) {
            let mut end = i + c.len_utf8();
            if c == '\r' && iter.peek().map(|&(_, n)| n) == Some('\n') {
                iter.next();
                eol = "\r\n";
                end += 1;
            }
            out.push((&doc[line_start..i], eol));
            line_start = end;
        }
    }
    out.push((&doc[line_start..], ""));
    out
}

/// Splits a single line (as returned by `Rope::line`) into content and
/// terminator.
fn split_eol(line: &str) -> (&str, &'static str) {
    if let Some(content) = line.strip_suffix("\r\n") {
        return (content, "\r\n");
    }
    match line.chars().next_back().and_then(break_str) {
        Some(eol) => (&line[..line.len() - eol.len()], eol),
        None => (line, ""),
    }
}

// ---------------------------------------------------------------------------
// Full lexing
// ---------------------------------------------------------------------------

/// Lexes every line of `doc`, threading end states (Bend `lex_cache`).
pub fn lex_full(doc: &str) -> Vec<LineEntry> {
    let mut state = LineState::Normal;
    split_lines(doc)
        .into_iter()
        .map(|(content, eol)| {
            let e = LineEntry::lex(&state, content, eol);
            state = e.end_state.clone();
            e
        })
        .collect()
}

/// Flattened per-line token stream of `doc` with document-relative spans
/// (Bend `lex_full`); every line terminator appears as a
/// [`TokenKind::Whitespace`] token. This is the B1 test oracle.
pub fn lex_full_tokens(doc: &str) -> Vec<Token> {
    flatten_entries(&lex_full(doc))
}

/// Gap-free document token stream with multi-line strings, comments and
/// dollar-quoted bodies merged into single tokens. This is the stream used by
/// the splitter, the binder, the formatter and autocomplete.
pub fn tokenize(doc: &str) -> Vec<Token> {
    merge_entries(&lex_full(doc))
}

/// Flattens line entries into a document stream (Bend `flatten`), shifting
/// spans to document offsets and emitting line terminators as whitespace.
pub fn flatten_entries(entries: &[LineEntry]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut offset = 0;
    for e in entries {
        out.extend(e.tokens.iter().map(|t| t.shifted(offset)));
        offset += e.content_len;
        if !e.eol.is_empty() {
            out.push(Token::new(TokenKind::Whitespace, e.eol, offset));
            offset += e.eol.len();
        }
    }
    out
}

/// Like [`flatten_entries`], but merges the per-line fragments of multi-line
/// constructs (and the line terminators inside them) into one token each.
pub fn merge_entries(entries: &[LineEntry]) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut open: Option<Token> = None;
    let mut offset = 0;
    for e in entries {
        let mut toks = e.tokens.iter().map(|t| t.shifted(offset));
        let mut continuing = false;
        if let Some(o) = open.as_mut() {
            // The line starts inside the open construct: its first token (if
            // any) is the continuation fragment.
            if !e.tokens.is_empty() {
                let frag = toks.next().expect("non-empty");
                o.text.push_str(&frag.text);
                o.end = frag.end;
            }
            // Still open iff the fragment is the whole line and the line ends
            // in a non-normal state.
            continuing = e.tokens.len() <= 1 && !e.end_state.is_normal();
            if !continuing {
                out.push(open.take().expect("open"));
            }
        }
        out.extend(toks);
        if !continuing && !e.end_state.is_normal() {
            open = out.pop();
        }
        offset += e.content_len;
        if !e.eol.is_empty() {
            match open.as_mut() {
                Some(o) => {
                    o.text.push_str(e.eol);
                    o.end += e.eol.len();
                }
                None => out.push(Token::new(TokenKind::Whitespace, e.eol, offset)),
            }
            offset += e.eol.len();
        }
    }
    out.extend(open);
    out
}

// ---------------------------------------------------------------------------
// Incremental cache
// ---------------------------------------------------------------------------

/// Reads line `i` of `rope` as `(content, terminator)`.
fn rope_line(rope: &Rope, i: usize) -> (String, &'static str) {
    let raw: Cow<'_, str> = rope.line(i).into();
    let (content, eol) = split_eol(&raw);
    (content.to_string(), eol)
}

/// Per-line lexer cache of an editor buffer (Bend `lex_cache` + `relex_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineCache {
    entries: Vec<LineEntry>,
}

impl LineCache {
    /// Lexes every line of `rope`.
    pub fn build(rope: &Rope) -> Self {
        let mut entries = Vec::with_capacity(rope.len_lines());
        let mut state = LineState::Normal;
        for i in 0..rope.len_lines() {
            let (content, eol) = rope_line(rope, i);
            let e = LineEntry::lex(&state, &content, eol);
            state = e.end_state.clone();
            entries.push(e);
        }
        LineCache { entries }
    }

    /// Lexes every line of `doc` (same result as `build(&Rope::from_str(doc))`).
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(doc: &str) -> Self {
        LineCache {
            entries: lex_full(doc),
        }
    }

    /// The cached line entries.
    pub fn lines(&self) -> &[LineEntry] {
        &self.entries
    }

    /// Number of cached lines.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` if the cache holds no line (never the case after `build`).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Line `start_line` of `rope` was edited in place (same line count):
    /// re-lex it and the following lines until the state entering a line
    /// equals the cached one (Bend `relex_from`). Returns how many lines were
    /// re-lexed.
    pub fn relex_from(&mut self, start_line: usize, rope: &Rope) -> usize {
        let start = start_line.min(self.entries.len());
        let end = (start + 1).min(self.entries.len());
        self.apply_edit(start..end, end - start, rope)
    }

    /// Block edit (Bend `relex_edit`): the old lines `line_range` were
    /// replaced by `new_line_count` lines, and `rope` is the edited buffer.
    /// Covers single-line edits (`k..k+1`, 1), multi-line inserts (`k..k+1`,
    /// n), deletes (`k..k+n`, 1 or 0) and replacements.
    ///
    /// `line_range` must include every old line whose text or terminator
    /// changed. The new lines are re-lexed unconditionally; scanning then
    /// continues into the unchanged suffix and stops as soon as the state
    /// entering a line equals its cached `start_state`. If the resulting line
    /// count disagrees with `rope`, the cache is rebuilt from scratch.
    ///
    /// Returns how many lines were re-lexed.
    pub fn apply_edit(
        &mut self,
        line_range: Range<usize>,
        new_line_count: usize,
        rope: &Rope,
    ) -> usize {
        let len = self.entries.len();
        let start = line_range.start.min(len);
        let end = line_range.end.clamp(start, len);
        self.entries.splice(
            start..end,
            std::iter::repeat_with(LineEntry::default).take(new_line_count),
        );
        self.relex_core(start, new_line_count, rope)
    }

    fn relex_core(&mut self, first: usize, forced: usize, rope: &Rope) -> usize {
        let total = rope.len_lines();
        if self.entries.len() != total {
            *self = LineCache::build(rope);
            return total;
        }
        let mut state = match first {
            0 => LineState::Normal,
            k => self.entries[k - 1].end_state.clone(),
        };
        let mut i = first;
        while i < total {
            if i >= first + forced && self.entries[i].start_state == state {
                break; // early cutoff: the cached tail is still exact
            }
            let (content, eol) = rope_line(rope, i);
            let e = LineEntry::lex(&state, &content, eol);
            state = e.end_state.clone();
            self.entries[i] = e;
            i += 1;
        }
        i - first
    }

    /// Flattened per-line token stream with document spans; equal to
    /// [`lex_full_tokens`] of the buffer.
    pub fn flatten_tokens(&self) -> Vec<Token> {
        flatten_entries(&self.entries)
    }

    /// Merged document token stream; equal to [`tokenize`] of the buffer.
    pub fn tokens(&self) -> Vec<Token> {
        merge_entries(&self.entries)
    }

    /// Byte offset at which line `line` starts (clamped to the end).
    pub fn line_start_byte(&self, line: usize) -> usize {
        self.entries
            .iter()
            .take(line)
            .map(LineEntry::byte_len)
            .sum()
    }
}

impl std::str::FromStr for LineCache {
    type Err = std::convert::Infallible;

    fn from_str(doc: &str) -> Result<Self, Self::Err> {
        Ok(LineCache::from_str(doc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<(TokenKind, String)> {
        lex_line(&LineState::Normal, line)
            .0
            .into_iter()
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| (t.kind, t.text))
            .collect()
    }

    #[test]
    fn keywords_sorted_and_bounded() {
        assert!(KEYWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(KEYWORDS.iter().all(|k| k.len() <= MAX_KEYWORD_LEN));
        assert!(is_keyword("select") && is_keyword("WhErE"));
        assert!(!is_keyword("users") && !is_keyword("sélect"));
    }

    #[test]
    fn params_casts_and_subst() {
        use TokenKind::*;
        assert_eq!(
            kinds("SELECT :a::int, ${tbl}.x, ':b' -- :c"),
            vec![
                (Keyword, "SELECT".into()),
                (Param, ":a".into()),
                (PgCast, "::int".into()),
                (Comma, ",".into()),
                (SubstVar, "${tbl}".into()),
                (Dot, ".".into()),
                (Ident, "x".into()),
                (Comma, ",".into()),
                (StringLit, "':b'".into()),
                (LineComment, "-- :c".into()),
            ]
        );
    }

    #[test]
    fn word_after_dot_is_ident() {
        assert_eq!(kinds("t.where")[2], (TokenKind::Ident, "where".into()));
    }

    #[test]
    fn bend_witness_states() {
        // ex_doc / ex_states from lexer_incremental.bend.
        let doc = "a /*\n/* b */\n*/ 'x\n' $f$ ;\n; $f$ ;";
        let ends: Vec<LineState> = lex_full(doc).into_iter().map(|e| e.end_state).collect();
        assert_eq!(
            ends,
            vec![
                LineState::InBlockComment { depth: 1 },
                LineState::InBlockComment { depth: 1 },
                LineState::InSingleQuote,
                LineState::InDollarQuote { tag: "f".into() },
                LineState::Normal,
            ]
        );
    }

    #[test]
    fn bend_witness_cutoff() {
        let old = "a /*\n/* b */\n*/ 'x\n' $f$ ;\n; $f$ ;";
        let mut cache = LineCache::from_str(old);
        let new = "a /*\n/* b */\n*/'y\n' $f$ ;\n; $f$ ;";
        let rope = Rope::from_str(new);
        assert_eq!(cache.relex_from(2, &rope), 1, "early cutoff after line 2");
        assert_eq!(cache.lines(), lex_full(new).as_slice());

        let new2 = "a\n/* b */\n*/ 'x\n' $f$ ;\n; $f$ ;";
        let mut cache = LineCache::from_str(old);
        cache.relex_from(0, &Rope::from_str(new2));
        assert_eq!(cache.flatten_tokens(), lex_full_tokens(new2));
    }

    #[test]
    fn merge_multiline() {
        let doc = "x /* a\n\nb */ 'p\nq' y";
        let toks: Vec<_> = tokenize(doc)
            .into_iter()
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| t.text)
            .collect();
        assert_eq!(toks, vec!["x", "/* a\n\nb */", "'p\nq'", "y"]);
        let all: String = tokenize(doc).into_iter().map(|t| t.text).collect();
        assert_eq!(all, doc);
    }

    #[test]
    fn split_matches_rope() {
        for doc in [
            "",
            "a",
            "a\n",
            "a\r\nb\rc\u{2028}d\u{85}e\u{0B}f\u{0C}",
            "\r\r\n\n",
        ] {
            let rope = Rope::from_str(doc);
            assert_eq!(split_lines(doc).len(), rope.len_lines(), "{doc:?}");
            assert_eq!(LineCache::build(&rope), LineCache::from_str(doc));
        }
    }
}
