//! Property tests proving the Rust `db-sql` implementation obeys the laws
//! machine-checked in `specs/bend/` (B1–B4).

use db_sql::lexer::{flatten_entries, merge_entries};
use db_sql::splitter::leading_token;
use db_sql::*;
use proptest::prelude::*;
use proptest::sample::Index;
use ropey::Rope;

// ===========================================================================
// Generators
// ===========================================================================

/// SQL fragments exercising every lexer mode (no line-break characters).
fn fragment() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "/*",
        "*/",
        "/* nested /* c */ */",
        "/* :c ; WHERE */",
        "'",
        "''",
        "'str''q'",
        "'; WHERE :x'",
        "$$",
        "$tag$",
        "$tag$body;$tag$",
        "$q$:not_a_param$q$",
        "$",
        "$1",
        "--",
        "-- c ; :x",
        ":p",
        ":name",
        "::int",
        "::",
        "x::text",
        "${v}",
        "${",
        "}",
        ";",
        "(",
        ")",
        "select",
        "WHERE",
        "update",
        "DELETE",
        " ",
        "  ",
        "\t",
        "a",
        "t.where",
        "1.5",
        "1e3",
        ",",
        ".",
        "\"q\"\"x\"",
        "\"",
        "`b`",
        "`",
        "é",
        "日本",
        "*",
        "/",
        "-",
        ":",
        "=",
        "<>",
        "->>",
        "{",
        "?",
        "\\",
    ])
}

fn line() -> impl Strategy<Value = String> {
    prop::collection::vec(fragment(), 0..8).prop_map(|v| v.concat())
}

/// Terminators that never merge with neighbouring text (no lone `\r`).
fn eol() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["\n", "\r\n", "\u{2028}"])
}

/// A document as `(content, terminator)` lines; only the last has `""`.
fn doc_lines() -> impl Strategy<Value = Vec<(String, &'static str)>> {
    prop::collection::vec((line(), eol()), 1..10).prop_map(|mut v| {
        if let Some(last) = v.last_mut() {
            last.1 = "";
        }
        v
    })
}

fn render_doc(lines: &[(String, &'static str)]) -> String {
    lines.iter().map(|(c, e)| format!("{c}{e}")).collect()
}

/// A block edit: replace old lines `a..b` with `new` lines.
#[derive(Debug, Clone)]
struct Edit {
    a: Index,
    b: Index,
    new: Vec<(String, &'static str)>,
}

fn edit() -> impl Strategy<Value = Edit> {
    (
        any::<Index>(),
        any::<Index>(),
        prop::collection::vec((line(), eol()), 0..4),
    )
        .prop_map(|(a, b, new)| Edit { a, b, new })
}

/// Applies `e` to `lines`; returns `(range, new_line_count)`.
fn apply(lines: &mut Vec<(String, &'static str)>, e: &Edit) -> (std::ops::Range<usize>, usize) {
    let n = lines.len();
    let a = e.a.index(n);
    let b = a + e.b.index(n - a + 1);
    let mut new = e.new.clone();
    if b == n {
        if new.is_empty() {
            new.push((String::new(), ""));
        }
        new.last_mut().expect("non-empty").1 = "";
    }
    let count = new.len();
    lines.splice(a..b, new);
    (a..b, count)
}

fn proj(tokens: &[Token]) -> Vec<(TokenKind, String)> {
    tokens.iter().map(|t| (t.kind, t.text.clone())).collect()
}

fn concat(tokens: &[Token]) -> String {
    tokens.iter().map(|t| t.text.as_str()).collect()
}

/// Synthetic token stream with contiguous spans.
fn mk(parts: &[(TokenKind, &str)]) -> Vec<Token> {
    let mut off = 0;
    parts
        .iter()
        .map(|(k, s)| {
            let t = Token::new(*k, *s, off);
            off = t.end;
            t
        })
        .collect()
}

// ===========================================================================
// B1 — incremental lexer
// ===========================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Full lexing is lossless and the ropey cache agrees with `lex_full`.
    #[test]
    fn b1_lex_full_lossless_and_rope_consistent(lines in doc_lines()) {
        let doc = render_doc(&lines);
        prop_assert_eq!(concat(&lex_full_tokens(&doc)), doc.clone());
        prop_assert_eq!(concat(&tokenize(&doc)), doc.clone());
        let cache = LineCache::build(&Rope::from_str(&doc));
        let full = lex_full(&doc);
        prop_assert_eq!(cache.lines(), full.as_slice());
        prop_assert_eq!(cache.flatten_tokens(), lex_full_tokens(&doc));
        prop_assert_eq!(cache.tokens(), tokenize(&doc));
    }

    /// Line splitting matches ropey for every terminator kind, including
    /// lone `\r`, VT, FF, NEL, LS and PS.
    #[test]
    fn b1_split_lines_matches_rope(
        parts in prop::collection::vec(prop_oneof![
            fragment().prop_map(str::to_string),
            prop::sample::select(vec!["\n", "\r", "\r\n", "\u{0B}", "\u{0C}", "\u{85}", "\u{2028}", "\u{2029}"])
                .prop_map(str::to_string),
        ], 0..20)
    ) {
        let doc = parts.concat();
        let rope = Rope::from_str(&doc);
        prop_assert_eq!(split_lines(&doc).len(), rope.len_lines());
        prop_assert_eq!(LineCache::build(&rope), LineCache::from_str(&doc));
    }

    /// `lex_line` is a pure function of `(start_state, line)` and its tokens
    /// tile the line exactly.
    #[test]
    fn b1_lex_line_pure_and_tiling(l in line(), st in prop_oneof![
        Just(LineState::Normal),
        (1usize..4).prop_map(|depth| LineState::InBlockComment { depth }),
        Just(LineState::InSingleQuote),
        prop::sample::select(vec!["", "tag", "q"]).prop_map(|t| LineState::InDollarQuote { tag: t.into() }),
    ]) {
        let (t1, s1) = lex_line(&st, &l);
        let (t2, s2) = lex_line(&st, &l);
        prop_assert_eq!(&t1, &t2);
        prop_assert_eq!(s1, s2);
        prop_assert_eq!(concat(&t1), l.clone());
        let mut off = 0;
        for t in &t1 {
            prop_assert_eq!(t.start, off);
            prop_assert!(t.end > t.start);
            off = t.end;
        }
    }

    /// relex_correct: editing one line in place and calling `relex_from(k)`
    /// gives exactly `lex_full` of the edited document.
    #[test]
    fn b1_relex_correct(mut lines in doc_lines(), k in any::<Index>(), new_line in line()) {
        let old = render_doc(&lines);
        let mut cache = LineCache::from_str(&old);
        let k = k.index(lines.len());
        lines[k].0 = new_line;
        let edited = render_doc(&lines);
        let rope = Rope::from_str(&edited);
        prop_assert_eq!(rope.len_lines(), lines.len());
        cache.relex_from(k, &rope);
        let full = lex_full(&edited);
        prop_assert_eq!(cache.lines(), full.as_slice());
        prop_assert_eq!(cache.flatten_tokens(), lex_full_tokens(&edited));
    }

    /// relex_edit_correct: multi-line inserts / deletes / replacements,
    /// applied in sequence, keep the cache equal to a full re-lex.
    #[test]
    fn b1_relex_edit_correct(mut lines in doc_lines(), edits in prop::collection::vec(edit(), 1..6)) {
        let mut cache = LineCache::build(&Rope::from_str(&render_doc(&lines)));
        for e in &edits {
            let old_len = lines.len();
            let (range, count) = apply(&mut lines, e);
            let edited = render_doc(&lines);
            let rope = Rope::from_str(&edited);
            prop_assert_eq!(rope.len_lines(), old_len - range.len() + count);
            cache.apply_edit(range, count, &rope);
            let full = lex_full(&edited);
            prop_assert_eq!(cache.lines(), full.as_slice());
            prop_assert_eq!(cache.flatten_tokens(), lex_full_tokens(&edited));
            prop_assert_eq!(cache.tokens(), merge_entries(&full));
        }
    }

    /// Early cutoff never re-lexes more than needed when the edit keeps the
    /// edited line's end state (Bend `ex_relex_cutoff`).
    #[test]
    fn b1_early_cutoff(mut lines in doc_lines(), k in any::<Index>()) {
        let old = render_doc(&lines);
        let mut cache = LineCache::from_str(&old);
        let k = k.index(lines.len());
        // Appending a plain identifier to a line ending in Normal state keeps
        // its end state.
        prop_assume!(cache.lines()[k].end_state.is_normal());
        prop_assume!(!lines[k].0.contains("--"));
        lines[k].0.push_str(" zz");
        let edited = render_doc(&lines);
        let relexed = cache.relex_from(k, &Rope::from_str(&edited));
        prop_assert_eq!(relexed, 1);
        prop_assert_eq!(cache.flatten_tokens(), lex_full_tokens(&edited));
    }
}

#[test]
fn b1_flatten_is_bend_flatten() {
    let doc = "a /*\n/* b */\n*/ 'x\n' $f$ ;\n; $f$ ;";
    assert_eq!(flatten_entries(&lex_full(doc)), lex_full_tokens(doc));
    // Uncommenting line 0 changes the boundary states of lines 0 and 1; line 2
    // still ends in InSingleQuote, so scanning stops after 3 lines.
    let mut cache = LineCache::from_str(doc);
    let edited = "a\n/* b */\n*/ 'x\n' $f$ ;\n; $f$ ;";
    assert_eq!(cache.relex_from(0, &Rope::from_str(edited)), 3);
    assert_eq!(cache.flatten_tokens(), lex_full_tokens(edited));
}

// ===========================================================================
// B2 — splitter and guard
// ===========================================================================

fn b2_token() -> impl Strategy<Value = (TokenKind, &'static str)> {
    use TokenKind::*;
    prop::sample::select(vec![
        (Keyword, "WHERE"),
        (Keyword, "where"),
        (Keyword, "UPDATE"),
        (Keyword, "DELETE"),
        (Keyword, "SELECT"),
        (Keyword, "INSERT"),
        (Keyword, "FROM"),
        (Keyword, "SET"),
        (Ident, "t"),
        (StringLit, "'; WHERE'"),
        (LineComment, "-- ; WHERE"),
        (BlockComment, "/* ; WHERE */"),
        (DollarQuote, "$$ ; WHERE $$"),
        (QuotedIdent, "\"WHERE;\""),
        (Semicolon, ";"),
        (LParen, "("),
        (RParen, ")"),
        (Whitespace, " "),
        (Operator, "="),
    ])
}

fn opaque() -> impl Strategy<Value = (TokenKind, &'static str)> {
    use TokenKind::*;
    prop::sample::select(vec![
        (StringLit, "';WHERE;'"),
        (LineComment, "-- WHERE;"),
        (BlockComment, "/* ; WHERE */"),
        (DollarQuote, "$x$;WHERE$x$"),
        (QuotedIdent, "`WHERE;`"),
    ])
}

/// Independent oracle for `has_top_level_where` (Bend `TopWhere`).
fn top_where_oracle(ts: &[Token]) -> bool {
    (0..ts.len()).any(|i| ts[i].is_keyword("WHERE") && depth_after(&ts[..i]) == 0)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// split_count, split_lossless, split_semicolon_free.
    #[test]
    fn b2_split_laws(parts in prop::collection::vec(b2_token(), 0..30)) {
        let ts = mk(&parts);
        let stmts = split_statements(&ts);
        let semis: Vec<&Token> = ts.iter().filter(|t| t.kind == TokenKind::Semicolon).collect();
        prop_assert_eq!(stmts.len(), 1 + semis.len());
        let mut rejoined = Vec::new();
        for (i, s) in stmts.iter().enumerate() {
            prop_assert_eq!(s.index, i);
            prop_assert!(s.tokens.iter().all(|t| t.kind != TokenKind::Semicolon));
            prop_assert!(s.start_byte <= s.end_byte);
            rejoined.extend(s.tokens.iter().cloned());
            if let Some(semi) = semis.get(i) {
                prop_assert_eq!(s.end_byte, semi.start);
                rejoined.push((*semi).clone());
            }
        }
        prop_assert_eq!(rejoined, ts);
    }

    /// split_{string,comment,dollar}_no_split / split_keeps_non_semicolon.
    #[test]
    fn b2_opaque_never_splits(o in opaque(), parts in prop::collection::vec(b2_token(), 0..20)) {
        let base = split_statements(&mk(&parts));
        let mut with = vec![o];
        with.extend(parts.iter().copied());
        let split = split_statements(&mk(&with));
        prop_assert_eq!(split.len(), base.len());
        let mut first = vec![(o.0, o.1.to_string())];
        first.extend(proj(&base[0].tokens));
        prop_assert_eq!(proj(&split[0].tokens), first);
        for (a, b) in split.iter().zip(&base).skip(1) {
            prop_assert_eq!(proj(&a.tokens), proj(&b.tokens));
        }
    }

    /// where_complete + where_sound (against the TopWhere oracle), immunity
    /// of opaque tokens, nested WHERE ignored, saturating depth.
    #[test]
    fn b2_where_laws(
        pre in prop::collection::vec(b2_token(), 0..20),
        post in prop::collection::vec(b2_token(), 0..20),
        o in opaque(),
        closers in 0usize..4,
    ) {
        let ts = mk(&pre);
        prop_assert_eq!(has_top_level_where(&ts), top_where_oracle(&ts));

        let mut with_o = vec![o];
        with_o.extend(pre.iter().copied());
        prop_assert_eq!(has_top_level_where(&mk(&with_o)), has_top_level_where(&ts));

        let mut with_where = pre.clone();
        with_where.push((TokenKind::Keyword, "WHERE"));
        with_where.extend(post.iter().copied());
        let mut without = pre.clone();
        without.extend(post.iter().copied());
        if depth_after(&ts) == 0 {
            prop_assert!(has_top_level_where(&mk(&with_where)));
        } else {
            // subquery_where_ignored
            prop_assert_eq!(has_top_level_where(&mk(&with_where)), has_top_level_where(&mk(&without)));
        }

        // A run of stray `)` never drives the depth below zero.
        let mut stray = vec![(TokenKind::RParen, ")"); closers];
        stray.extend(pre.iter().copied());
        prop_assert_eq!(depth_after(&mk(&stray)), depth_after(&ts));
    }

    /// guard_flags_missing_where, guard_sound, guard_no_false_alarm.
    #[test]
    fn b2_guard_laws(lead in prop::sample::select(vec!["UPDATE", "delete", "SELECT", "INSERT"]),
                     trivia in prop::collection::vec(prop::sample::select(vec![
                         (TokenKind::Whitespace, " "), (TokenKind::LineComment, "-- x"),
                         (TokenKind::BlockComment, "/* UPDATE */")]), 0..3),
                     rest in prop::collection::vec(b2_token(), 0..20)) {
        let mut parts = trivia.clone();
        parts.push((TokenKind::Keyword, lead));
        parts.extend(rest.iter().copied());
        let ts = mk(&parts);
        let write = lead.eq_ignore_ascii_case("UPDATE") || lead.eq_ignore_ascii_case("DELETE");
        prop_assert_eq!(is_write_dml(&ts), write);
        prop_assert_eq!(is_unsafe_dml(&ts), write && !top_where_oracle(&ts));
        if !write {
            prop_assert!(!is_unsafe_dml(&ts));
        }
        prop_assert!(leading_token(&ts).is_some_and(|t| t.text == lead));
    }

    /// End-to-end through the lexer: semicolons and WHERE hidden in strings,
    /// comments, dollar-quotes, quoted identifiers or subqueries.
    #[test]
    fn b2_sql_level(hidden in prop::collection::vec(prop::sample::select(vec![
        "'; WHERE x'", "/* ; WHERE */", "-- ; WHERE\n", "$q$ ; WHERE $q$", "\"WHERE;\"",
        "(SELECT 1 FROM u WHERE y)", "'multi\n; WHERE\nline'", "/* a\n; WHERE */", "= t.where",
    ]), 0..6), n in 1usize..4, kw in prop::sample::select(vec!["DELETE FROM t", "update t set a = 1"])) {
        let body = hidden.join(" ");
        let stmt = format!("{kw} {body}");
        let sql = vec![stmt.clone(); n].join(";\n");
        let stmts = split_sql(&sql);
        prop_assert_eq!(stmts.len(), n);
        for s in &stmts {
            prop_assert!(s.is_unsafe_dml(), "{}", s.text(&sql));
            prop_assert_eq!(s.trimmed_text(&sql), stmt.trim());
        }
        let safe = format!("{stmt}\nWHERE id = 1");
        prop_assert!(!is_unsafe_dml(&tokenize(&safe)));
    }
}

// ===========================================================================
// B3 — identifier quoting
// ===========================================================================

fn ident_name() -> impl Strategy<Value = String> {
    prop_oneof![
        "\\PC{1,16}",
        prop::collection::vec(
            prop::sample::select(vec![
                "\"", "`", "\"\"", "``", " ", ";", "--", "/*", "'", "a", "é", "日", "SELECT",
                "WHERE", "\n", "\r\n", "$", ":x", "\\", ".", "[", "]",
            ]),
            1..10
        )
        .prop_map(|v| v.concat()),
        any::<String>().prop_filter("non-empty", |s| !s.is_empty()),
    ]
    .prop_filter("no NUL", |s| !s.contains('\0'))
}

fn dialect() -> impl Strategy<Value = Dialect> {
    prop::sample::select(Dialect::ALL.to_vec())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// quote_ident_roundtrip.
    #[test]
    fn b3_quote_ident_roundtrip(d in dialect(), name in ident_name(), rest in "[ a-z;,)]{0,5}") {
        prop_assert!(is_valid_ident(&name));
        let quoted = quote_ident(d, &name).unwrap();
        prop_assert_eq!(lex_quoted_ident(d, &quoted), Ok((name.clone(), "")));
        // The lexer stops right after the closing delimiter.
        let with_rest = format!("{quoted}{rest}");
        prop_assert_eq!(lex_quoted_ident(d, &with_rest), Ok((name.clone(), rest.as_str())));
        prop_assert_eq!(unquote_ident(&quoted), name.clone());
        // B1 quoted-identifier path: one QuotedIdent token (single-line names).
        if split_lines(&name).len() == 1 {
            let toks = lex_full_tokens(&quoted);
            prop_assert_eq!(toks.len(), 1);
            prop_assert_eq!(toks[0].kind, TokenKind::QuotedIdent);
            prop_assert_eq!(&toks[0].text, &quoted);
        }
    }

    /// Invalid identifiers are rejected.
    #[test]
    fn b3_invalid_rejected(d in dialect(), a in "\\PC{0,5}", b in "\\PC{0,5}") {
        prop_assert_eq!(quote_ident(d, ""), Err(QuoteError::EmptyIdentifier));
        let with_nul = format!("{a}\0{b}");
        prop_assert!(!is_valid_ident(&with_nul));
        prop_assert_eq!(quote_ident(d, &with_nul), Err(QuoteError::ContainsNul));
        let q = d.ident_quote();
        let empty = format!("{q}{q}");
        prop_assert_eq!(lex_quoted_ident(d, &empty), Err(QuoteLexError::EmptyIdent));
    }
}

// ===========================================================================
// B4 — parameter mapping
// ===========================================================================

#[derive(Debug, Clone)]
enum Piece {
    Param(&'static str),
    Verbatim(&'static str),
}

fn piece() -> impl Strategy<Value = Piece> {
    prop_oneof![
        3 => prop::sample::select(vec!["a", "b", "id", "user_id", "x1"]).prop_map(Piece::Param),
        5 => prop::sample::select(vec![
            "SELECT", "x", "=", ",", "(", ")", "1", "x::int", "col::varchar(10)", "y ::text",
            "':not_a_param'", "'it''s :x'", "'multi\n:line'", "-- :not_a_param\n",
            "/* :not_a_param */", "/* nested /* :d */ */", "/* a\n:b */", "$q$:not_a_param$q$",
            "$$ :z $$", "$t$\n:w\n$t$", "\"col:x\"", "`:y`", "${tbl}", ":=", "a: b", "\n",
        ]).prop_map(Piece::Verbatim),
    ]
}

fn render_pieces(ps: &[Piece]) -> (String, Vec<String>) {
    let mut sql = String::new();
    let mut names = Vec::new();
    for p in ps {
        match p {
            Piece::Param(n) => {
                sql.push(':');
                sql.push_str(n);
                names.push((*n).to_string());
            }
            Piece::Verbatim(v) => sql.push_str(v),
        }
        sql.push(' ');
    }
    (sql, names)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// count_preserved, order_preserved, positions_preserved,
    /// binding_roundtrip, non_param_verbatim — on lexed SQL.
    #[test]
    fn b4_laws(ps in prop::collection::vec(piece(), 0..25)) {
        let (sql, expected) = render_pieces(&ps);
        let ts = tokenize(&sql);
        let params = extract_params(&ts);
        prop_assert_eq!(&params, &expected, "{}", sql);

        let (out, binding) = rewrite_mysql_tokens(&ts);
        prop_assert_eq!(&binding, &params);
        prop_assert_eq!(out.len(), ts.len());
        let placeholders: Vec<usize> = out.iter().enumerate()
            .filter(|(_, o)| matches!(o, OutTok::Placeholder)).map(|(i, _)| i).collect();
        let param_pos: Vec<usize> = ts.iter().enumerate()
            .filter(|(_, t)| t.kind == TokenKind::Param).map(|(i, _)| i).collect();
        prop_assert_eq!(placeholders.len(), binding.len());
        prop_assert_eq!(&placeholders, &param_pos);
        for (i, (o, t)) in out.iter().zip(&ts).enumerate() {
            if t.kind == TokenKind::Param {
                // order: the i-th placeholder binds the i-th :name occurrence
                let k = param_pos.iter().position(|&p| p == i).unwrap();
                prop_assert_eq!(&binding[k], &t.text[1..]);
            } else {
                prop_assert_eq!(o, &OutTok::Verbatim(t.clone()));
            }
        }
        prop_assert_eq!(bind_back(&out, &binding), Some(ts.clone()));
        if !binding.is_empty() {
            prop_assert_eq!(bind_back(&out, &binding[1..]), None);
        }
        let mut extra = binding.clone();
        extra.push("extra".into());
        prop_assert_eq!(bind_back(&out, &extra), None);

        // Rendered SQL: casts, strings, comments, dollar bodies unchanged.
        let (mysql, names) = rewrite_mysql_sql(&sql);
        prop_assert_eq!(&names, &expected);
        let re = tokenize(&mysql);
        prop_assert!(re.iter().all(|t| t.kind != TokenKind::Param));
        prop_assert_eq!(re.iter().filter(|t| t.text == "?").count(), names.len());
        let keep = |v: &[Token]| -> Vec<(TokenKind, String)> {
            v.iter().filter(|t| t.kind != TokenKind::Param && t.text != "?")
                .map(|t| (t.kind, t.text.clone())).collect()
        };
        prop_assert_eq!(keep(&re), keep(&ts));
    }

    /// The same laws on arbitrary synthetic token streams.
    #[test]
    fn b4_token_level(parts in prop::collection::vec(prop::sample::select(vec![
        (TokenKind::Param, ":a"), (TokenKind::Param, ":b"), (TokenKind::PgCast, "::int"),
        (TokenKind::StringLit, "':a'"), (TokenKind::LineComment, "-- :a"),
        (TokenKind::BlockComment, "/* :b */"), (TokenKind::DollarQuote, "$$:a$$"),
        (TokenKind::Ident, "x"), (TokenKind::Whitespace, " "),
    ]), 0..30)) {
        let ts = mk(&parts);
        let (out, params) = rewrite_mysql_tokens(&ts);
        let expected: Vec<String> = parts.iter().filter(|(k, _)| *k == TokenKind::Param)
            .map(|(_, s)| s[1..].to_string()).collect();
        prop_assert_eq!(&params, &expected);
        prop_assert_eq!(out.iter().filter(|o| matches!(o, OutTok::Placeholder)).count(), params.len());
        prop_assert_eq!(bind_back(&out, &params), Some(ts));
    }
}
