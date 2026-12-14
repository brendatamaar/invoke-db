//! Token-based contextual autocomplete (no network I/O).
//!
//! Works on the tokens of the *active statement* around the cursor, not on a
//! full parse, because SQL being typed is almost never complete (PRD §SQL
//! editor). Schema information comes from a [`SchemaCatalog`] (the in-memory
//! schema cache); nothing here performs I/O.
//!
//! Contexts:
//!
//! * after `FROM` / `JOIN` / `UPDATE` / `INTO` / `TABLE` (or `,` in a `FROM`
//!   list): tables and schemas;
//! * after `alias.` / `table.`: columns of that table; after `schema.`:
//!   tables of that schema; after `schema.table.`: its columns;
//! * in `SELECT` / `WHERE` / `SET` / `ON` / `GROUP BY` / `ORDER BY` /
//!   `HAVING` / `RETURNING`: columns of the tables referenced by the
//!   statement (via `FROM`/`JOIN`/`UPDATE`/`INTO`, with aliases) plus
//!   keywords;
//! * elsewhere: keywords.
//!
//! Every suggestion is filtered by the identifier prefix under the cursor
//! (ASCII case-insensitive).

use crate::dialect::unquote_ident;
use crate::lexer::{Token, TokenKind, tokenize};

/// A column known to the schema cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionColumn {
    /// Column name.
    pub name: String,
    /// Display type (e.g. `integer`, `varchar(255)`).
    pub data_type: String,
}

/// A table (or view) known to the schema cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionTable {
    /// Owning schema / database, if any.
    pub schema: Option<String>,
    /// Table name.
    pub name: String,
    /// Columns in ordinal order.
    pub columns: Vec<CompletionColumn>,
}

/// Read-only view of the schema cache used for completion.
pub trait SchemaCatalog {
    /// All tables.
    fn tables(&self) -> &[CompletionTable];
    /// All schema names.
    fn schemas(&self) -> &[String];
}

/// A simple in-memory [`SchemaCatalog`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InMemoryCatalog {
    /// Tables.
    pub tables: Vec<CompletionTable>,
    /// Schema names.
    pub schemas: Vec<String>,
}

impl InMemoryCatalog {
    /// Catalog of `tables`; the schema list is derived from them (sorted,
    /// deduplicated).
    pub fn new(tables: Vec<CompletionTable>) -> Self {
        let mut schemas: Vec<String> = tables.iter().filter_map(|t| t.schema.clone()).collect();
        schemas.sort();
        schemas.dedup();
        InMemoryCatalog { tables, schemas }
    }

    /// Catalog with an explicit schema list.
    pub fn with_schemas(tables: Vec<CompletionTable>, schemas: Vec<String>) -> Self {
        InMemoryCatalog { tables, schemas }
    }
}

impl SchemaCatalog for InMemoryCatalog {
    fn tables(&self) -> &[CompletionTable] {
        &self.tables
    }

    fn schemas(&self) -> &[String] {
        &self.schemas
    }
}

/// What a suggestion refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    /// A table or view.
    Table,
    /// A column.
    Column,
    /// A schema / database.
    Schema,
    /// A SQL keyword.
    Keyword,
}

/// One suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// Text to insert.
    pub label: String,
    /// Extra information (column type and table, table schema, ...).
    pub detail: Option<String>,
    /// Kind of suggestion.
    pub kind: CompletionKind,
}

/// Keywords suggested at the start of a statement.
const STATEMENT_KEYWORDS: &[&str] = &[
    "SELECT",
    "INSERT INTO",
    "UPDATE",
    "DELETE FROM",
    "WITH",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "EXPLAIN",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
];

/// Keywords suggested after a table reference in `FROM` / `JOIN`.
const AFTER_TABLE_KEYWORDS: &[&str] = &[
    "AS",
    "WHERE",
    "JOIN",
    "LEFT JOIN",
    "INNER JOIN",
    "RIGHT JOIN",
    "FULL JOIN",
    "CROSS JOIN",
    "ON",
    "USING",
    "GROUP BY",
    "ORDER BY",
    "LIMIT",
    "UNION",
    "SET",
];

/// Keywords suggested inside expressions.
const EXPR_KEYWORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "IS NOT NULL",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "EXISTS",
    "AS",
    "DISTINCT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "TRUE",
    "FALSE",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "ASC",
    "DESC",
    "JOIN",
    "ON",
    "UNION",
    "RETURNING",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Select,
    From,
    Join,
    On,
    Where,
    Set,
    GroupBy,
    OrderBy,
    Having,
    Into,
    Update,
    Values,
    Returning,
    Other,
}

impl Ctx {
    fn wants_columns(self) -> bool {
        matches!(
            self,
            Ctx::Select
                | Ctx::On
                | Ctx::Where
                | Ctx::Set
                | Ctx::GroupBy
                | Ctx::OrderBy
                | Ctx::Having
                | Ctx::Returning
        )
    }
}

/// A table reference of the active statement.
#[derive(Debug, Clone)]
struct TableRef {
    schema: Option<String>,
    name: String,
    alias: Option<String>,
}

/// Completions for `sql` at byte offset `cursor_byte`.
pub fn complete(sql: &str, cursor_byte: usize, catalog: &dyn SchemaCatalog) -> Vec<CompletionItem> {
    complete_tokens(&tokenize(sql), cursor_byte, catalog)
}

/// Completions from an already lexed, document-relative, merged token stream
/// (e.g. [`crate::LineCache::tokens`]).
pub fn complete_tokens(
    tokens: &[Token],
    cursor_byte: usize,
    catalog: &dyn SchemaCatalog,
) -> Vec<CompletionItem> {
    // Active statement: tokens between the semicolons around the cursor.
    let mut lo = 0;
    let mut hi = tokens.len();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind != TokenKind::Semicolon {
            continue;
        }
        if t.end <= cursor_byte {
            lo = i + 1;
        } else {
            hi = i;
            break;
        }
    }
    let stmt = &tokens[lo..hi];

    // Token under the cursor.
    let mut prefix = "";
    let mut before_end = cursor_byte;
    if let Some(t) = stmt
        .iter()
        .find(|t| t.start < cursor_byte && cursor_byte <= t.end)
    {
        match t.kind {
            TokenKind::Ident | TokenKind::Keyword => {
                prefix = t.text.get(..cursor_byte - t.start).unwrap_or(&t.text);
                before_end = t.start;
            }
            TokenKind::LineComment => return Vec::new(),
            TokenKind::StringLit
            | TokenKind::DollarQuote
            | TokenKind::BlockComment
            | TokenKind::QuotedIdent => {
                if cursor_byte < t.end || !closed(t) {
                    return Vec::new();
                }
            }
            TokenKind::Param | TokenKind::SubstVar | TokenKind::Number | TokenKind::PgCast => {
                return Vec::new();
            }
            _ => {}
        }
    }

    let sig: Vec<&Token> = stmt.iter().filter(|t| !t.kind.is_trivia()).collect();
    let before: Vec<&Token> = sig
        .iter()
        .copied()
        .filter(|t| t.end <= before_end)
        .collect();
    let refs = table_refs(&sig);
    let mut out = Vec::new();

    // Qualified name: `a.` / `a.b.`
    if before.last().is_some_and(|t| t.kind == TokenKind::Dot) {
        let chain = qualifier_chain(&before[..before.len() - 1]);
        qualified(&chain, &refs, catalog, prefix, &mut out);
        return out;
    }

    let prev = before.last().copied();
    let ctx = context(&before);
    let table_position = prev.is_some_and(|p| {
        ["FROM", "JOIN", "UPDATE", "INTO", "TABLE", "TRUNCATE"]
            .iter()
            .any(|kw| p.is_keyword(kw))
    }) || (prev.is_some_and(|p| p.kind == TokenKind::Comma)
        && ctx == Ctx::From);

    if table_position {
        // Schemas first (accepting one continues as `schema.`), then the
        // tables a bare name resolves to; other schemas' tables need `schema.`.
        push_schemas(catalog, prefix, &mut out);
        push_default_tables(catalog, prefix, &mut out);
    } else if ctx.wants_columns() {
        for r in &refs {
            if let Some(table) = resolve(catalog, r.schema.as_deref(), &r.name) {
                push_columns(table, prefix, &mut out);
            }
        }
        for r in &refs {
            let label = r.alias.as_deref().unwrap_or(&r.name);
            if matches_prefix(label, prefix)
                && !out.iter().any(|i: &CompletionItem| i.label == label)
            {
                out.push(CompletionItem {
                    label: label.to_string(),
                    detail: Some(r.name.clone()),
                    kind: CompletionKind::Table,
                });
            }
        }
        push_keywords(EXPR_KEYWORDS, prefix, &mut out);
    } else if prev.is_none() {
        push_keywords(STATEMENT_KEYWORDS, prefix, &mut out);
    } else if matches!(ctx, Ctx::From | Ctx::Join | Ctx::Update | Ctx::Into) {
        push_keywords(AFTER_TABLE_KEYWORDS, prefix, &mut out);
    } else {
        push_keywords(EXPR_KEYWORDS, prefix, &mut out);
        push_keywords(STATEMENT_KEYWORDS, prefix, &mut out);
    }
    out
}

/// `true` if an opaque token is properly closed.
fn closed(t: &Token) -> bool {
    match t.kind {
        TokenKind::QuotedIdent => {
            let q = t.text.chars().next();
            crate::dialect::lex_quoted_ident(
                if q == Some('`') {
                    crate::Dialect::MySql
                } else {
                    crate::Dialect::Postgres
                },
                &t.text,
            )
            .is_ok_and(|(_, rest)| rest.is_empty())
        }
        _ => crate::lexer::lex_full(&t.text)
            .last()
            .is_some_and(|e| e.end_state.is_normal()),
    }
}

/// Identifier names before a trailing `.`: `[schema, table]` or `[name]`.
fn qualifier_chain(before: &[&Token]) -> Vec<String> {
    let mut chain = Vec::new();
    let mut i = before.len();
    while i > 0 {
        let t = before[i - 1];
        if !matches!(
            t.kind,
            TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword
        ) {
            break;
        }
        chain.push(unquote_ident(&t.text));
        if i >= 2 && before[i - 2].kind == TokenKind::Dot && chain.len() < 2 {
            i -= 2;
        } else {
            break;
        }
    }
    chain.reverse();
    chain
}

fn qualified(
    chain: &[String],
    refs: &[TableRef],
    catalog: &dyn SchemaCatalog,
    prefix: &str,
    out: &mut Vec<CompletionItem>,
) {
    match chain {
        [q] => {
            // alias.  /  table.
            let by_alias = refs.iter().find(|r| {
                r.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(q))
            });
            let table = match by_alias {
                Some(r) => resolve(catalog, r.schema.as_deref(), &r.name),
                None => refs
                    .iter()
                    .find(|r| r.alias.is_none() && r.name.eq_ignore_ascii_case(q))
                    .and_then(|r| resolve(catalog, r.schema.as_deref(), &r.name))
                    .or_else(|| resolve(catalog, None, q)),
            };
            if let Some(table) = table {
                push_columns(table, prefix, out);
            }
            // schema.
            if by_alias.is_none() && catalog.schemas().iter().any(|s| s.eq_ignore_ascii_case(q)) {
                push_tables(catalog, Some(q), prefix, out);
            }
        }
        [schema, table] => {
            if let Some(t) = resolve(catalog, Some(schema), table) {
                push_columns(t, prefix, out);
            }
        }
        _ => {}
    }
}

/// Clause context at the cursor: the innermost clause keyword, looking
/// outwards through parentheses that have not set one.
fn context(before: &[&Token]) -> Ctx {
    let mut stack: Vec<Option<Ctx>> = vec![None];
    for (i, t) in before.iter().enumerate() {
        match t.kind {
            TokenKind::LParen => stack.push(None),
            TokenKind::RParen => {
                if stack.len() > 1 {
                    stack.pop();
                }
            }
            TokenKind::Keyword => {
                let next_is = |kw: &str| before.get(i + 1).is_some_and(|n| n.is_keyword(kw));
                let prev_is = |kw: &str| i > 0 && before[i - 1].is_keyword(kw);
                let up = t.text.to_ascii_uppercase();
                let ctx = match up.as_str() {
                    "SELECT" => Some(Ctx::Select),
                    "FROM" if !prev_is("DISTINCT") => Some(Ctx::From),
                    "JOIN" => Some(Ctx::Join),
                    "ON" => Some(Ctx::On),
                    "WHERE" => Some(Ctx::Where),
                    "SET" => Some(Ctx::Set),
                    "BY" if prev_is("GROUP") => Some(Ctx::GroupBy),
                    "BY" if prev_is("ORDER") => Some(Ctx::OrderBy),
                    "HAVING" => Some(Ctx::Having),
                    "INTO" => Some(Ctx::Into),
                    "UPDATE" => Some(Ctx::Update),
                    "VALUES" => Some(Ctx::Values),
                    "RETURNING" => Some(Ctx::Returning),
                    "GROUP" | "ORDER" if next_is("BY") => None,
                    "LIMIT" | "OFFSET" | "UNION" | "INTERSECT" | "EXCEPT" => Some(Ctx::Other),
                    _ => None,
                };
                if let Some(c) = ctx {
                    *stack.last_mut().expect("root") = Some(c);
                }
            }
            _ => {}
        }
    }
    stack
        .into_iter()
        .rev()
        .flatten()
        .next()
        .unwrap_or(Ctx::Other)
}

/// Table references (`FROM`/`JOIN`/`UPDATE`/`INTO` targets with aliases) of
/// the whole statement, including the part after the cursor.
fn table_refs(sig: &[&Token]) -> Vec<TableRef> {
    let mut refs = Vec::new();
    let mut i = 0;
    while i < sig.len() {
        let t = sig[i];
        let starts = ["FROM", "JOIN", "UPDATE", "INTO"]
            .iter()
            .any(|kw| t.is_keyword(kw))
            && !(t.is_keyword("FROM") && i > 0 && sig[i - 1].is_keyword("DISTINCT"));
        if !starts {
            i += 1;
            continue;
        }
        let list = t.is_keyword("FROM");
        i += 1;
        loop {
            // Derived table: skip `( ... )`.
            if sig.get(i).is_some_and(|t| t.kind == TokenKind::LParen) {
                let mut depth = 0usize;
                while i < sig.len() {
                    match sig[i].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                skip_alias(sig, &mut i);
            } else if let Some(mut parts) = name_at(sig, i) {
                i += parts.len() * 2 - 1;
                let name = parts.pop().expect("non-empty");
                let schema = parts.pop();
                let alias = skip_alias(sig, &mut i);
                refs.push(TableRef {
                    schema,
                    name,
                    alias,
                });
            } else {
                break;
            }
            if list && sig.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
                i += 1;
            } else {
                break;
            }
        }
    }
    refs
}

/// `a`, `a.b`, `a.b.c` at `i` (identifier parts, unquoted).
fn name_at(sig: &[&Token], mut i: usize) -> Option<Vec<String>> {
    let is_name = |t: &Token| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent);
    let mut parts = Vec::new();
    loop {
        let t = sig.get(i).filter(|t| is_name(t))?;
        parts.push(unquote_ident(&t.text));
        let dot = sig.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot);
        let more = sig.get(i + 2).is_some_and(|t| is_name(t));
        if dot && more && parts.len() < 3 {
            i += 2;
        } else {
            return Some(parts);
        }
    }
}

/// Optional `[AS] alias` at `*i`.
fn skip_alias(sig: &[&Token], i: &mut usize) -> Option<String> {
    let mut j = *i;
    if sig.get(j).is_some_and(|t| t.is_keyword("AS")) {
        j += 1;
    }
    match sig.get(j) {
        Some(t) if matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent) => {
            *i = j + 1;
            Some(unquote_ident(&t.text))
        }
        _ => None,
    }
}

/// Finds a table by name (and schema), preferring an exact-case match.
fn resolve<'a>(
    catalog: &'a dyn SchemaCatalog,
    schema: Option<&str>,
    name: &str,
) -> Option<&'a CompletionTable> {
    let schema_ok = |t: &CompletionTable| match schema {
        None => true,
        Some(s) => t
            .schema
            .as_deref()
            .is_some_and(|ts| ts.eq_ignore_ascii_case(s)),
    };
    let tables = catalog.tables();
    tables
        .iter()
        .find(|t| t.name == name && schema_ok(t))
        .or_else(|| {
            tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(name) && schema_ok(t))
        })
}

/// ASCII case-insensitive prefix test.
fn matches_prefix(label: &str, prefix: &str) -> bool {
    label.len() >= prefix.len()
        && label.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn push_columns(table: &CompletionTable, prefix: &str, out: &mut Vec<CompletionItem>) {
    for c in &table.columns {
        if matches_prefix(&c.name, prefix) {
            out.push(CompletionItem {
                label: c.name.clone(),
                detail: Some(c.data_type.clone()),
                kind: CompletionKind::Column,
            });
        }
    }
}

fn push_tables(
    catalog: &dyn SchemaCatalog,
    schema: Option<&str>,
    prefix: &str,
    out: &mut Vec<CompletionItem>,
) {
    for t in catalog.tables() {
        let in_schema = match schema {
            None => true,
            Some(s) => t
                .schema
                .as_deref()
                .is_some_and(|ts| ts.eq_ignore_ascii_case(s)),
        };
        if in_schema && matches_prefix(&t.name, prefix) {
            out.push(CompletionItem {
                label: t.name.clone(),
                detail: t.schema.clone(),
                kind: CompletionKind::Table,
            });
        }
    }
}

/// Tables reachable by a bare name: schema-less ones, `public`, or every table
/// when the catalog has at most one schema. Falls back to all tables when none
/// of those exist (e.g. a custom `search_path`).
fn push_default_tables(catalog: &dyn SchemaCatalog, prefix: &str, out: &mut Vec<CompletionItem>) {
    let single = catalog.schemas().len() <= 1;
    let is_default = |t: &CompletionTable| {
        single
            || t.schema
                .as_deref()
                .is_none_or(|s| s.eq_ignore_ascii_case("public"))
    };
    let start = out.len();
    for t in catalog
        .tables()
        .iter()
        .filter(|t| is_default(t) && matches_prefix(&t.name, prefix))
    {
        out.push(CompletionItem {
            label: t.name.clone(),
            detail: t.schema.clone(),
            kind: CompletionKind::Table,
        });
    }
    if out.len() == start && !catalog.tables().iter().any(is_default) {
        push_tables(catalog, None, prefix, out);
    }
}

fn push_schemas(catalog: &dyn SchemaCatalog, prefix: &str, out: &mut Vec<CompletionItem>) {
    for s in catalog.schemas() {
        if matches_prefix(s, prefix) {
            out.push(CompletionItem {
                label: s.clone(),
                detail: Some("schema".to_string()),
                kind: CompletionKind::Schema,
            });
        }
    }
}

fn push_keywords(list: &[&str], prefix: &str, out: &mut Vec<CompletionItem>) {
    for kw in list {
        if matches_prefix(kw, prefix) && !out.iter().any(|i| i.label == *kw) {
            out.push(CompletionItem {
                label: (*kw).to_string(),
                detail: None,
                kind: CompletionKind::Keyword,
            });
        }
    }
}
