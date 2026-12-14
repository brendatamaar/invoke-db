//! Zero-network SQL syntax highlighting backed by `db_sql::LineEntry` tokens
//! and `db_core::schema::SchemaCache`.
//!
//! All lookups against `SchemaCache` are strictly O(1) hash lookups
//! (`get_table`, `find_tables_by_name`) bounded by the number of tokens on the
//! visible line and a small local window of surrounding lines. Never touches
//! the network and never scans the full schema.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use db_core::schema::{ObjectKind, SchemaCache, TableInfo};
use db_sql::{LineCache, LineEntry, Token, TokenKind};
use gpui::{FontStyle, FontWeight, Hsla, TextRun, UnderlineStyle, px};

use crate::tokens::ThemeTokens;

/// Semantic highlight category assigned to each token on a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HighlightKind {
    Plain,
    Keyword,
    StringLit,
    DollarQuote,
    Comment,
    Number,
    Param,
    SubstVar,
    PgCast,
    Operator,
    Punctuation,
    Schema,
    Table,
    View,
    Column,
    Unknown,
}

/// Bounded local table/alias context extracted from lines near the viewport so
/// column references (both qualified `alias.col` and unqualified `col`) can be
/// highlighted in O(tokens on line) without parsing the entire document.
#[derive(Debug, Default)]
pub struct StatementContext<'a> {
    /// `(lowercase_alias, table_info)` pairs discovered in the local window.
    pub aliases: Vec<(String, &'a TableInfo)>,
    /// Referenced tables/views in the local window (deduplicated, capped).
    pub tables: Vec<&'a TableInfo>,
    /// Fingerprint for cache invalidation when local table references change.
    pub fingerprint: u64,
}

const MAX_CONTEXT_TABLES: usize = 16;
const MAX_CONTEXT_ALIASES: usize = 32;
const LOCAL_WINDOW_MARGIN: usize = 24;

impl<'a> StatementContext<'a> {
    /// Collects referenced tables and aliases from a bounded line range
    /// around `visible_range` using O(1) `SchemaCache` lookups.
    pub fn from_line_window(
        line_cache: &LineCache,
        visible_range: Range<usize>,
        schema: Option<&'a SchemaCache>,
    ) -> Self {
        let Some(schema) = schema else {
            return Self::default();
        };
        let entries = line_cache.lines();
        if entries.is_empty() {
            return Self::default();
        }
        let start = visible_range.start.saturating_sub(LOCAL_WINDOW_MARGIN);
        let end = (visible_range.end + LOCAL_WINDOW_MARGIN).min(entries.len());

        let mut ctx = Self::default();
        for entry in &entries[start..end] {
            ctx.absorb_entry(entry, schema);
            if ctx.tables.len() >= MAX_CONTEXT_TABLES && ctx.aliases.len() >= MAX_CONTEXT_ALIASES {
                break;
            }
        }
        ctx.recompute_fingerprint();
        ctx
    }

    /// Collects referenced tables and aliases from a single line entry.
    pub fn from_single_entry(entry: &LineEntry, schema: Option<&'a SchemaCache>) -> Self {
        let Some(schema) = schema else {
            return Self::default();
        };
        let mut ctx = Self::default();
        ctx.absorb_entry(entry, schema);
        ctx.recompute_fingerprint();
        ctx
    }

    fn absorb_entry(&mut self, entry: &LineEntry, schema: &'a SchemaCache) {
        let sig: Vec<&Token> = entry
            .tokens
            .iter()
            .filter(|t| !t.kind.is_trivia())
            .collect();
        let mut i = 0;
        while i < sig.len() {
            if self.tables.len() >= MAX_CONTEXT_TABLES && self.aliases.len() >= MAX_CONTEXT_ALIASES
            {
                break;
            }
            let tok = sig[i];
            if is_ident_like(tok.kind) {
                let ident = unquote_ident(tok);
                let prev_is_dot = i > 0 && sig[i - 1].kind == TokenKind::Dot;
                if !prev_is_dot {
                    // Check `schema.table [AS] [alias]`
                    if i + 2 < sig.len()
                        && sig[i + 1].kind == TokenKind::Dot
                        && is_ident_like(sig[i + 2].kind)
                    {
                        let rhs = unquote_ident(sig[i + 2]);
                        if let Some(tbl) = schema.get_table(ident, rhs) {
                            self.push_table(tbl);
                            if let Some((alias, advance)) = extract_alias(&sig, i + 3) {
                                self.push_alias(alias, tbl);
                                i += 3 + advance;
                                continue;
                            }
                            i += 3;
                            continue;
                        }
                    }

                    // Check bare table name `table [AS] [alias]`
                    let prev_is_table_kw = i > 0 && is_table_introducing_keyword(sig[i - 1]);
                    let matches = schema.find_tables_by_name(ident);
                    if let Some(&tbl) = matches.first()
                        && (prev_is_table_kw
                            || matches.len() == 1
                            || i + 1 < sig.len() && sig[i + 1].kind == TokenKind::Dot)
                    {
                        self.push_table(tbl);
                        if let Some((alias, advance)) = extract_alias(&sig, i + 1) {
                            self.push_alias(alias, tbl);
                            i += 1 + advance;
                            continue;
                        }
                    }
                }
            }
            i += 1;
        }
    }

    fn push_table(&mut self, tbl: &'a TableInfo) {
        if self.tables.len() >= MAX_CONTEXT_TABLES {
            return;
        }
        if !self.tables.iter().any(|existing| {
            existing.schema.eq_ignore_ascii_case(&tbl.schema)
                && existing.name.eq_ignore_ascii_case(&tbl.name)
        }) {
            self.tables.push(tbl);
        }
    }

    fn push_alias(&mut self, alias: &str, tbl: &'a TableInfo) {
        if self.aliases.len() >= MAX_CONTEXT_ALIASES {
            return;
        }
        let lower = alias.to_ascii_lowercase();
        if !self.aliases.iter().any(|(a, _)| a == &lower) {
            self.aliases.push((lower, tbl));
        }
    }

    fn resolve_alias(&self, name: &str) -> Option<&'a TableInfo> {
        self.aliases
            .iter()
            .find(|(a, _)| a.eq_ignore_ascii_case(name))
            .map(|(_, t)| *t)
    }

    fn has_column(&self, name: &str) -> bool {
        self.tables.iter().any(|t| table_has_column(t, name))
    }

    fn recompute_fingerprint(&mut self) {
        let mut h = DefaultHasher::new();
        for t in &self.tables {
            t.schema.hash(&mut h);
            t.name.hash(&mut h);
            t.columns.len().hash(&mut h);
        }
        for (alias, t) in &self.aliases {
            alias.hash(&mut h);
            t.schema.hash(&mut h);
            t.name.hash(&mut h);
        }
        self.fingerprint = h.finish();
    }
}

fn is_ident_like(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Ident | TokenKind::QuotedIdent)
}

fn unquote_ident(tok: &Token) -> &str {
    if tok.kind == TokenKind::QuotedIdent && tok.text.len() >= 2 {
        let bytes = tok.text.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'`' && last == b'`') {
            return &tok.text[1..tok.text.len() - 1];
        }
    }
    tok.text.as_str()
}

fn is_table_introducing_keyword(tok: &Token) -> bool {
    tok.kind == TokenKind::Keyword
        && matches!(
            tok.text.to_ascii_uppercase().as_str(),
            "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "TRUNCATE" | "REFERENCES" | "DESCRIBE"
        )
}

fn extract_alias<'a>(sig: &[&'a Token], pos: usize) -> Option<(&'a str, usize)> {
    let first = *sig.get(pos)?;
    if first.is_keyword("AS") {
        let alias = *sig.get(pos + 1)?;
        if is_ident_like(alias.kind) {
            return Some((unquote_ident(alias), 2));
        }
        return None;
    }
    if is_ident_like(first.kind) {
        return Some((unquote_ident(first), 1));
    }
    None
}

fn table_has_column(table: &TableInfo, col_name: &str) -> bool {
    table
        .columns
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(col_name))
}

fn table_highlight_kind(table: &TableInfo) -> HighlightKind {
    match table.kind {
        ObjectKind::View | ObjectKind::MaterializedView => HighlightKind::View,
        _ => HighlightKind::Table,
    }
}

/// Classifies all tokens on a single line using only `entry` and an optional
/// `SchemaCache` (building a single-line context automatically).
pub fn classify_line(
    entry: &LineEntry,
    schema: Option<&SchemaCache>,
) -> Vec<(Range<usize>, HighlightKind)> {
    let ctx = StatementContext::from_single_entry(entry, schema);
    classify_line_with_context(entry, schema, &ctx)
}

/// Classifies all tokens on `entry` in O(tokens on line) using O(1) lookups
/// into `schema` and the bounded `context`.
pub fn classify_line_with_context(
    entry: &LineEntry,
    schema: Option<&SchemaCache>,
    context: &StatementContext<'_>,
) -> Vec<(Range<usize>, HighlightKind)> {
    let tokens = &entry.tokens;
    let mut out = Vec::with_capacity(tokens.len());

    // Build index of non-trivia tokens for O(1) neighbor lookbehind/lookahead.
    let mut sig_indices: Vec<usize> = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.iter().enumerate() {
        if !tok.kind.is_trivia() {
            sig_indices.push(idx);
        }
    }

    // Map token index -> position in sig_indices when non-trivia.
    let mut sig_pos = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        let kind = match tok.kind {
            TokenKind::Whitespace => HighlightKind::Plain,
            TokenKind::Keyword => HighlightKind::Keyword,
            TokenKind::StringLit => HighlightKind::StringLit,
            TokenKind::DollarQuote => HighlightKind::DollarQuote,
            TokenKind::LineComment | TokenKind::BlockComment => HighlightKind::Comment,
            TokenKind::Number => HighlightKind::Number,
            TokenKind::Param => HighlightKind::Param,
            TokenKind::SubstVar => HighlightKind::SubstVar,
            TokenKind::PgCast => HighlightKind::PgCast,
            TokenKind::Operator => HighlightKind::Operator,
            TokenKind::Semicolon
            | TokenKind::LParen
            | TokenKind::RParen
            | TokenKind::Comma
            | TokenKind::Dot => HighlightKind::Punctuation,
            TokenKind::Unknown => HighlightKind::Unknown,
            TokenKind::Ident | TokenKind::QuotedIdent => {
                while sig_pos < sig_indices.len() && sig_indices[sig_pos] < idx {
                    sig_pos += 1;
                }
                classify_ident(tokens, &sig_indices, sig_pos, tok, schema, context)
            }
        };
        out.push((tok.span(), kind));
    }

    out
}

fn classify_ident(
    tokens: &[Token],
    sig_indices: &[usize],
    sig_pos: usize,
    tok: &Token,
    schema: Option<&SchemaCache>,
    context: &StatementContext<'_>,
) -> HighlightKind {
    let Some(schema) = schema else {
        return HighlightKind::Plain;
    };

    let name = unquote_ident(tok);
    let prev1 = sig_pos
        .checked_sub(1)
        .and_then(|p| tokens.get(sig_indices[p]));
    let prev2 = sig_pos
        .checked_sub(2)
        .and_then(|p| tokens.get(sig_indices[p]));
    let next1 = sig_indices.get(sig_pos + 1).and_then(|&i| tokens.get(i));
    let next2 = sig_indices.get(sig_pos + 2).and_then(|&i| tokens.get(i));

    let after_dot = prev1.is_some_and(|t| t.kind == TokenKind::Dot);
    let before_dot = next1.is_some_and(|t| t.kind == TokenKind::Dot);

    if after_dot {
        if let Some(qualifier) = prev2.filter(|t| is_ident_like(t.kind)) {
            let qual_name = unquote_ident(qualifier);
            // 1. `schema.table`
            if let Some(tbl) = schema.get_table(qual_name, name) {
                return table_highlight_kind(tbl);
            }
            // 2. `alias.column`
            if let Some(tbl) = context.resolve_alias(qual_name)
                && table_has_column(tbl, name)
            {
                return HighlightKind::Column;
            }
            // 3. `table.column`
            let tables = schema.find_tables_by_name(qual_name);
            if tables.iter().any(|t| table_has_column(t, name)) {
                return HighlightKind::Column;
            }
        }
        // 4. Fallback: known column of any referenced table in the local context
        if context.has_column(name) {
            return HighlightKind::Column;
        }
        return HighlightKind::Plain;
    }

    // Check `schema.table` when standing on `schema`
    if before_dot
        && let Some(rhs) = next2.filter(|t| is_ident_like(t.kind))
        && schema.get_table(name, unquote_ident(rhs)).is_some()
    {
        return HighlightKind::Schema;
    }

    let prev_is_table_kw = prev1.is_some_and(is_table_introducing_keyword);

    // Check known tables/views via O(1) index lookup
    let found_tables = schema.find_tables_by_name(name);
    if let Some(&first_tbl) = found_tables.first() {
        // If not in a table-introducing position and not qualifying a column (`tbl.col`),
        // prefer Column when an active referenced table actually has a column with this name.
        if !prev_is_table_kw && !before_dot && context.has_column(name) {
            return HighlightKind::Column;
        }
        return table_highlight_kind(first_tbl);
    }

    // Check unqualified column belonging to referenced tables in the line/context
    if !before_dot && context.has_column(name) {
        return HighlightKind::Column;
    }

    HighlightKind::Plain
}

/// The palette colour of a [`HighlightKind`], from Invoke Git's `Palette`.
///
/// Every category reads in both themes: `ink`, `ink-muted`, `accent`,
/// `add-ink` and `warning` meet 4.5:1 on `bg-panel`, and the lane colours
/// meet 3:1. `:param`, `${subst}` and `::cast` each take a different lane,
/// and tables and views use the same lanes as their schema-tree badges.
pub fn highlight_rgba(kind: HighlightKind, palette: &::tokens::Palette) -> ::tokens::Rgba {
    let p = palette;
    match kind {
        HighlightKind::Plain => p.ink,
        HighlightKind::Keyword => p.accent,
        HighlightKind::StringLit | HighlightKind::DollarQuote => p.add_ink,
        HighlightKind::Comment => p.ink_faint,
        HighlightKind::Number => p.warning,
        HighlightKind::Param => p.lane_7,
        HighlightKind::SubstVar => p.lane_4,
        HighlightKind::PgCast => p.lane_8,
        HighlightKind::Operator | HighlightKind::Punctuation => p.ink_muted,
        HighlightKind::Schema => p.ink_muted,
        HighlightKind::Table => p.lane_2,
        HighlightKind::View => p.lane_6,
        HighlightKind::Column => p.ink,
        HighlightKind::Unknown => p.danger,
    }
}

/// Maps a [`HighlightKind`] to its colour for the theme `tokens` were built
/// from (see [`highlight_rgba`]).
pub fn highlight_color(kind: HighlightKind, tokens: &ThemeTokens) -> Hsla {
    crate::convert::hsla(highlight_rgba(kind, tokens.palette))
}

/// Builds contiguous GPUI [`TextRun`]s covering `0..line_text.len()` with zero
/// gaps, applying syntax colors, weights/styles, and optional IME underline.
pub fn build_text_runs(
    line_text: &str,
    entry: &LineEntry,
    schema: Option<&SchemaCache>,
    context: &StatementContext<'_>,
    tokens: &ThemeTokens,
    marked_subrange: Option<Range<usize>>,
) -> Vec<TextRun> {
    let total_len = line_text.len();
    if total_len == 0 {
        return Vec::new();
    }

    let base_font = tokens.mono_font();
    let mut keyword_font = base_font.clone();
    keyword_font.weight = FontWeight::SEMIBOLD;
    let mut comment_font = base_font.clone();
    comment_font.style = FontStyle::Italic;
    let mut param_font = base_font.clone();
    param_font.weight = FontWeight::MEDIUM;

    let spans = classify_line_with_context(entry, schema, context);

    // First build gap-free `(Range<usize>, HighlightKind)` covering `0..total_len`.
    let mut covered: Vec<(Range<usize>, HighlightKind)> = Vec::with_capacity(spans.len() + 2);
    let mut cursor = 0usize;
    for (span, kind) in spans {
        let s = span.start.min(total_len);
        let e = span.end.clamp(s, total_len);
        if s > cursor {
            covered.push((cursor..s, HighlightKind::Plain));
        }
        if e > s {
            covered.push((s..e, kind));
            cursor = e;
        }
    }
    if cursor < total_len {
        covered.push((cursor..total_len, HighlightKind::Plain));
    }

    let marked = marked_subrange.and_then(|r| {
        let s = r.start.min(total_len);
        let e = r.end.clamp(s, total_len);
        (e > s).then_some(s..e)
    });

    let underline_style = UnderlineStyle {
        thickness: px(1.5),
        color: Some(tokens.accent),
        wavy: false,
    };

    let mut runs: Vec<TextRun> = Vec::with_capacity(covered.len() + 2);

    let push_segment =
        |runs: &mut Vec<TextRun>, seg_len: usize, kind: HighlightKind, underlined: bool| {
            if seg_len == 0 {
                return;
            }
            let color = highlight_color(kind, tokens);
            let font = match kind {
                HighlightKind::Keyword => keyword_font.clone(),
                HighlightKind::Comment => comment_font.clone(),
                HighlightKind::Param | HighlightKind::SubstVar => param_font.clone(),
                _ => base_font.clone(),
            };
            let underline = underlined.then_some(underline_style);

            // Merge adjacent runs with identical styling to minimize GPUI shaping work.
            if let Some(last) = runs.last_mut()
                && last.color == color
                && last.font == font
                && last.underline == underline
            {
                last.len += seg_len;
                return;
            }
            runs.push(TextRun {
                len: seg_len,
                font,
                color,
                background_color: None,
                underline,
                strikethrough: None,
            });
        };

    for (range, kind) in covered {
        match &marked {
            None => push_segment(&mut runs, range.end - range.start, kind, false),
            Some(m) => {
                if range.end <= m.start || range.start >= m.end {
                    push_segment(&mut runs, range.end - range.start, kind, false);
                } else {
                    if range.start < m.start {
                        push_segment(&mut runs, m.start - range.start, kind, false);
                    }
                    let ov_start = range.start.max(m.start);
                    let ov_end = range.end.min(m.end);
                    push_segment(&mut runs, ov_end - ov_start, kind, true);
                    if range.end > m.end {
                        push_segment(&mut runs, range.end - m.end, kind, false);
                    }
                }
            }
        }
    }

    runs
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    const ALL: [HighlightKind; 16] = [
        HighlightKind::Plain,
        HighlightKind::Keyword,
        HighlightKind::StringLit,
        HighlightKind::DollarQuote,
        HighlightKind::Comment,
        HighlightKind::Number,
        HighlightKind::Param,
        HighlightKind::SubstVar,
        HighlightKind::PgCast,
        HighlightKind::Operator,
        HighlightKind::Punctuation,
        HighlightKind::Schema,
        HighlightKind::Table,
        HighlightKind::View,
        HighlightKind::Column,
        HighlightKind::Unknown,
    ];

    #[test]
    fn every_syntax_colour_reads_on_the_editor_in_both_themes() {
        for theme in ::tokens::Theme::ALL {
            let p = theme.palette();
            for kind in ALL {
                let color = highlight_rgba(kind, p);
                // The editor surface and its active-line band.
                for (name, bg) in [("bg-panel", p.bg_panel), ("bg-raised", p.bg_raised)] {
                    let r = color.contrast_ratio(bg);
                    assert!(r >= 3.0, "{kind:?} on {name} in {theme:?}: {r:.2}");
                }
                // Selected text stays readable on the `accent-soft` selection.
                let r = color.contrast_ratio(p.accent_soft);
                assert!(r >= 3.0, "{kind:?} on accent-soft in {theme:?}: {r:.2}");
            }
            // Plain text, keywords, strings and numbers are body text: 4.5:1.
            for kind in [
                HighlightKind::Plain,
                HighlightKind::Keyword,
                HighlightKind::StringLit,
                HighlightKind::Number,
                HighlightKind::Comment,
            ] {
                let r = highlight_rgba(kind, p).contrast_ratio(p.bg_panel);
                assert!(r >= 4.5, "{kind:?} in {theme:?}: {r:.2}");
            }
        }
    }

    #[test]
    fn placeholder_kinds_and_identifiers_are_distinct_in_both_themes() {
        for theme in ::tokens::Theme::ALL {
            let p = theme.palette();
            let c = |k| highlight_rgba(k, p);
            let distinct = [
                HighlightKind::Keyword,
                HighlightKind::StringLit,
                HighlightKind::Number,
                HighlightKind::Param,
                HighlightKind::SubstVar,
                HighlightKind::PgCast,
                HighlightKind::Table,
                HighlightKind::View,
                HighlightKind::Plain,
            ];
            for (i, a) in distinct.iter().enumerate() {
                for b in &distinct[i + 1..] {
                    assert_ne!(c(*a), c(*b), "{a:?} and {b:?} share a colour in {theme:?}");
                }
            }
            assert_ne!(c(HighlightKind::Table), c(HighlightKind::Column));
        }
    }

    #[test]
    fn highlight_color_follows_the_theme_tokens() {
        for tokens in [ThemeTokens::dark(), ThemeTokens::light()] {
            for kind in ALL {
                assert_eq!(
                    highlight_color(kind, &tokens),
                    crate::convert::hsla(highlight_rgba(kind, tokens.palette))
                );
            }
        }
    }
}
