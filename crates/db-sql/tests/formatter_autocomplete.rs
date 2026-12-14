//! Formatter (idempotency, token preservation) and autocomplete tests.

use std::time::Instant;

use db_sql::*;
use proptest::prelude::*;

// ===========================================================================
// Formatter
// ===========================================================================

/// Non-whitespace tokens with keywords case-normalised.
fn sig(sql: &str) -> Vec<(TokenKind, String)> {
    tokenize(sql)
        .into_iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .map(|t| {
            let text = if t.kind == TokenKind::Keyword {
                t.text.to_ascii_uppercase()
            } else {
                t.text
            };
            (t.kind, text)
        })
        .collect()
}

/// Drops empty statements (`;;`), which the formatter removes.
fn sig_no_empty_stmts(sql: &str) -> Vec<(TokenKind, String)> {
    let mut out: Vec<(TokenKind, String)> = Vec::new();
    for t in sig(sql) {
        let empty_stmt =
            t.0 == TokenKind::Semicolon && out.last().is_none_or(|p| p.0 == TokenKind::Semicolon);
        if !empty_stmt {
            out.push(t);
        }
    }
    out
}

fn sql_piece() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "select",
        "SELECT",
        "from",
        "where",
        "and",
        "or",
        "between",
        "join",
        "left join",
        "inner join",
        "on",
        "group by",
        "order by",
        "having",
        "limit",
        "offset",
        "insert into",
        "values",
        "update",
        "set",
        "delete from",
        "returning",
        "union all",
        "with",
        "as",
        "distinct",
        "is distinct from",
        "case",
        "when",
        "then",
        "else",
        "end",
        "not",
        "null",
        "in",
        "exists",
        "cast",
        "for update",
        "users",
        "u",
        "u.id",
        "t.where",
        "public.users",
        "count(*)",
        "(",
        ")",
        "(select",
        ",",
        ";",
        ".",
        "*",
        "=",
        "<>",
        "-",
        "+",
        "- -",
        "-1",
        "1.5",
        ":id",
        ":name::int",
        "x::text",
        "::",
        "${tbl}",
        "'str'",
        "'a;b'",
        "'it''s'",
        "'multi\nline'",
        "-- comment",
        "-- c ;\n",
        "/* block */",
        "/* a\nb */",
        "$$body$$",
        "$q$ x\n y $q$",
        "\"Quoted\"",
        "`tick`",
        "\"unterminated",
        "$",
        "$1",
        ":",
        ":=",
        "a: b",
        "?",
        "->>",
        "1.",
        ".5",
        "\\",
    ])
}

fn ws() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![" ", "  ", "\n", "\t", "\r\n", "", "\n\n  "])
}

fn sql_doc() -> impl Strategy<Value = String> {
    prop::collection::vec((sql_piece(), ws()), 0..25).prop_map(|v| {
        let mut s = String::new();
        for (p, w) in v {
            s.push_str(p);
            s.push_str(w);
        }
        s
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    #[test]
    fn format_is_idempotent(sql in sql_doc()) {
        let once = format_sql(&sql);
        let twice = format_sql(&once);
        prop_assert_eq!(&twice, &once, "input: {:?}", sql);
    }

    #[test]
    fn format_preserves_tokens(sql in sql_doc()) {
        let out = format_sql(&sql);
        prop_assert_eq!(sig(&out), sig_no_empty_stmts(&sql), "input: {:?}\noutput: {:?}", sql, out);
    }

    #[test]
    fn format_preserves_safety_and_params(sql in sql_doc()) {
        let out = format_sql(&sql);
        let before: Vec<bool> = executable_statements(&sql).iter().map(StatementSpan::is_unsafe_dml).collect();
        let after: Vec<bool> = executable_statements(&out).iter().map(StatementSpan::is_unsafe_dml).collect();
        prop_assert_eq!(before, after);
        prop_assert_eq!(rewrite_mysql_sql(&sql).1, rewrite_mysql_sql(&out).1);
    }
}

#[test]
fn format_examples() {
    let cases = [
        (
            "select id,name from users where active=true order by name",
            "SELECT id, name\nFROM users\nWHERE active = TRUE\nORDER BY name",
        ),
        (
            "insert into t (a, b) values (1, 'x'), (:p, $$y$$) returning id",
            "INSERT INTO t (a, b)\nVALUES (1, 'x'), (:p, $$y$$)\nRETURNING id",
        ),
        (
            "select cast(a as int), b::text from t inner join u on u.id=t.uid or u.k is null",
            "SELECT CAST(a AS int), b::text\nFROM t\nINNER JOIN u ON u.id = t.uid\n  OR u.k IS NULL",
        ),
        (
            "with x as (select 1) select * from x union all select 2",
            "WITH x AS (\n  SELECT 1\n)\nSELECT *\nFROM x\nUNION ALL\nSELECT 2",
        ),
        (
            "select extract(year from d), a is distinct from b from t for update",
            "SELECT extract(year FROM d), a IS DISTINCT FROM b\nFROM t FOR UPDATE",
        ),
        ("select 1;;select 2;", "SELECT 1;\n\nSELECT 2;"),
        ("", ""),
    ];
    for (input, expected) in cases {
        let out = format_sql(input);
        assert_eq!(out, expected, "input: {input}");
        assert_eq!(format_sql(&out), out);
    }
}

#[test]
fn format_keeps_identifier_case_and_options() {
    let out = format_sql("select MyCol from MyTable");
    assert_eq!(out, "SELECT MyCol\nFROM MyTable");
    let opts = FormatOptions {
        indent: 4,
        uppercase_keywords: false,
    };
    assert_eq!(
        format_sql_with("select a from t where x in (select y from u)", &opts),
        "select a\nfrom t\nwhere x in (\n    select y\n    from u\n)"
    );
}

// ===========================================================================
// Autocomplete
// ===========================================================================

fn col(name: &str, ty: &str) -> CompletionColumn {
    CompletionColumn {
        name: name.into(),
        data_type: ty.into(),
    }
}

fn catalog() -> InMemoryCatalog {
    InMemoryCatalog::new(vec![
        CompletionTable {
            schema: Some("public".into()),
            name: "users".into(),
            columns: vec![
                col("id", "integer"),
                col("name", "text"),
                col("email", "text"),
            ],
        },
        CompletionTable {
            schema: Some("public".into()),
            name: "orders".into(),
            columns: vec![
                col("id", "integer"),
                col("user_id", "integer"),
                col("total", "numeric"),
            ],
        },
        CompletionTable {
            schema: Some("billing".into()),
            name: "invoices".into(),
            columns: vec![col("invoice_no", "text"), col("amount", "numeric")],
        },
    ])
}

fn labels(items: &[CompletionItem], kind: CompletionKind) -> Vec<String> {
    items
        .iter()
        .filter(|i| i.kind == kind)
        .map(|i| i.label.clone())
        .collect()
}

/// Completes at the `|` marker.
fn at(sql_with_cursor: &str) -> Vec<CompletionItem> {
    let cursor = sql_with_cursor.find('|').expect("cursor marker");
    let sql = sql_with_cursor.replace('|', "");
    complete(&sql, cursor, &catalog())
}

#[test]
fn tables_after_from_and_join() {
    let items = at("SELECT * FROM |");
    // Bare names reach `public` tables only; `billing.` leads to `invoices`.
    assert_eq!(labels(&items, CompletionKind::Table), vec!["users", "orders"]);
    assert_eq!(
        labels(&items, CompletionKind::Schema),
        vec!["billing", "public"]
    );
    assert_eq!(items[0].kind, CompletionKind::Schema, "schemas come first");

    let items = at("SELECT * FROM users u JOIN or|");
    assert_eq!(labels(&items, CompletionKind::Table), vec!["orders"]);
    assert!(labels(&items, CompletionKind::Schema).is_empty());

    assert_eq!(
        labels(&at("update U|"), CompletionKind::Table),
        vec!["users"]
    );
    assert_eq!(labels(&at("insert into |"), CompletionKind::Table).len(), 2);
    assert_eq!(
        labels(&at("select * from billing.inv|"), CompletionKind::Table),
        vec!["invoices"]
    );
    assert_eq!(
        labels(&at("select * from users, o|"), CompletionKind::Table),
        vec!["orders"]
    );
}

#[test]
fn columns_after_alias_dot() {
    let items = at("SELECT o.| FROM users u JOIN orders AS o ON o.user_id = u.id");
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["id", "user_id", "total"]
    );
    assert!(labels(&items, CompletionKind::Keyword).is_empty());

    let items = at("SELECT u.na| FROM users u");
    assert_eq!(labels(&items, CompletionKind::Column), vec!["name"]);
    assert_eq!(items[0].detail.as_deref(), Some("text"));

    // Table name as qualifier, and quoted alias.
    assert_eq!(
        labels(&at("SELECT users.e| FROM users"), CompletionKind::Column),
        vec!["email"]
    );
    assert_eq!(
        labels(
            &at("SELECT \"X\".| FROM orders \"X\""),
            CompletionKind::Column
        ),
        vec!["id", "user_id", "total"]
    );
}

#[test]
fn tables_after_schema_dot_and_columns_after_schema_table() {
    let items = at("SELECT * FROM billing.|");
    assert_eq!(labels(&items, CompletionKind::Table), vec!["invoices"]);
    let items = at("SELECT * FROM public.o|");
    assert_eq!(labels(&items, CompletionKind::Table), vec!["orders"]);
    let items = at("SELECT billing.invoices.| FROM billing.invoices");
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["invoice_no", "amount"]
    );
}

#[test]
fn columns_in_clauses() {
    let items = at("SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE t|");
    assert_eq!(labels(&items, CompletionKind::Column), vec!["total"]);
    assert!(labels(&items, CompletionKind::Keyword).contains(&"TRUE".to_string()));

    // SELECT list written before FROM: tables are still found after cursor.
    let items = at("SELECT | FROM orders");
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["id", "user_id", "total"]
    );

    let items = at("UPDATE users SET em|");
    assert_eq!(labels(&items, CompletionKind::Column), vec!["email"]);

    let items = at("SELECT * FROM users ORDER BY n|");
    assert_eq!(labels(&items, CompletionKind::Column), vec!["name"]);

    let items = at("SELECT * FROM users WHERE id IN (|");
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["id", "name", "email"]
    );
}

#[test]
fn partial_sql_and_active_statement() {
    // Only the active statement's tables are used.
    let items = at("SELECT * FROM orders; SELECT | FROM users; SELECT 1");
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["id", "name", "email"]
    );

    // Statement start: statement keywords.
    let items = at("SELECT 1;\nsel|");
    assert_eq!(labels(&items, CompletionKind::Keyword), vec!["SELECT"]);

    // After a table: clause keywords.
    let items = at("SELECT * FROM users |");
    assert!(labels(&items, CompletionKind::Keyword).contains(&"WHERE".to_string()));

    // Inside strings / comments / params: nothing.
    assert!(at("SELECT 'us|'").is_empty());
    assert!(at("SELECT 1 -- fr|").is_empty());
    assert!(at("SELECT /* fr| */ 1").is_empty());
    assert!(at("SELECT :pa|").is_empty());

    // Unknown alias: nothing, but no panic.
    assert!(at("SELECT zz.| FROM users u").is_empty());
}

#[test]
fn completes_from_cached_tokens() {
    let sql = "SELECT u.| FROM users u";
    let cursor = sql.find('|').unwrap();
    let sql = sql.replace('|', "");
    let cache = LineCache::from_str(&sql);
    let items = complete_tokens(&cache.tokens(), cursor, &catalog());
    assert_eq!(
        labels(&items, CompletionKind::Column),
        vec!["id", "name", "email"]
    );
}

#[test]
fn fast_with_thousands_of_tables() {
    let tables: Vec<CompletionTable> = (0..10_000)
        .map(|i| CompletionTable {
            schema: Some(format!("s{}", i % 10)),
            name: format!("table_{i}"),
            columns: (0..20).map(|c| col(&format!("col_{c}"), "int")).collect(),
        })
        .collect();
    let cat = InMemoryCatalog::new(tables);
    let sql = "SELECT t.col_1 FROM table_9999 t JOIN table_5000 x ON x.col_2 = t.col_3 WHERE t";
    let start = Instant::now();
    let items = complete(sql, sql.len(), &cat);
    let tables_items = complete("SELECT * FROM table_99", 22, &cat);
    let elapsed = start.elapsed();
    eprintln!("autocomplete over 10k tables (2 calls): {elapsed:?}");
    assert!(
        items
            .iter()
            .any(|i| i.kind == CompletionKind::Table && i.label == "t")
    );
    assert_eq!(tables_items.len(), 111);
    // Generous bound for unoptimised debug builds; release is well under 1 ms.
    assert!(elapsed.as_millis() < 200, "took {elapsed:?}");
}
