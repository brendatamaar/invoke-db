//! SQL text processing for the Invoke DB editor.
//!
//! * [`lexer`] — B1: incremental per-line lexer and [`LineCache`].
//! * [`splitter`] — B2: statement splitter and the unsafe `UPDATE`/`DELETE`
//!   guard.
//! * [`dialect`] — B3: dialect identifier quoting and `${name}`
//!   substitution.
//! * [`params`] — B4: `:name` → `?` binder for MySQL.
//! * [`formatter`] — basic, idempotent SQL formatter.
//! * [`autocomplete`] — token-based contextual autocomplete.
//!
//! Each `B*` module mirrors a machine-checked Bend model in `specs/bend/`;
//! `tests/bend_parity.rs` property-tests the Rust code against those laws.
//! Nothing in this crate performs I/O.

pub mod autocomplete;
pub mod dialect;
pub mod formatter;
pub mod lexer;
pub mod params;
pub mod splitter;

pub use autocomplete::{
    CompletionColumn, CompletionItem, CompletionKind, CompletionTable, InMemoryCatalog,
    SchemaCatalog, complete, complete_tokens,
};
pub use dialect::{
    Dialect, QuoteError, QuoteLexError, SubstituteError, is_valid_ident, lex_quoted_ident,
    quote_ident, subst_var_names, substitute_identifiers, unquote_ident,
};
pub use formatter::{FormatOptions, format_sql, format_sql_with};
pub use lexer::{
    LineCache, LineEntry, LineState, Token, TokenKind, is_keyword, lex_full, lex_full_tokens,
    lex_line, split_lines, tokenize,
};
pub use params::{
    OutTok, bind_back, distinct_params, extract_params, render, rewrite_mysql_sql,
    rewrite_mysql_tokens, rewrite_postgres_sql,
};
pub use splitter::{
    StatementSpan, depth_after, executable_statements, has_top_level_where, is_unsafe_dml,
    is_write_dml, split_sql, split_statements, statement_at_offset, unsafe_statements,
};
