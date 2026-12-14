//! Custom GPUI SQL editor backed by `ropey::Rope`, `db_sql::LineCache` (B1),
//! viewport `ShapedLine` cache, and zero-network `SchemaCache` highlighting.

pub mod buffer;
pub mod element;
pub mod highlight;

pub use buffer::{DEFAULT_LINE_HEIGHT, DEFAULT_SCROLLBAR_WIDTH, SqlEditorState};
pub use element::{SqlEditorElement, SqlEditorPrepaintState};
pub use highlight::{
    HighlightKind, StatementContext, build_text_runs, classify_line, classify_line_with_context,
    highlight_color,
};

/// Semantic actions emitted by [`SqlEditorElement`] to its host view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlEditorAction {
    TextChanged,
    CursorMoved,
    RunAtCursor,
    TriggerAutocomplete,
    FormatDocument,
    SaveFile,
}

/// Keys the editor offers to an open completion popup before using them itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKey {
    Previous,
    Next,
    Enter,
    Tab,
    Escape,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use db_core::schema::{ColumnInfo, ObjectKind, SchemaCache, TableInfo, TablePrivileges};
    use db_sql::{LineState, lex_full, tokenize};
    use gpui::{Bounds, point, px, size};

    use super::*;
    use crate::tokens::ThemeTokens;

    #[test]
    fn a_theme_change_drops_the_shaped_lines() {
        use ::tokens::Theme;
        let mut state = SqlEditorState::new_headless("select 1");
        state.sync_cache_theme(Theme::Dark);
        assert_eq!(state.cache_theme, Some(Theme::Dark));
        state.sync_cache_theme(Theme::Light);
        assert_eq!(state.cache_theme, Some(Theme::Light));
        state.invalidate_theme_cache();
        assert_eq!(state.cache_theme, None);
        assert!(state.shaped_lines.is_empty() && state.gutter_lines.is_empty());
    }

    fn assert_b1_parity(state: &SqlEditorState, context: &str) {
        let text = state.text();
        let expected_lines = lex_full(&text);
        assert_eq!(
            state.line_cache().lines(),
            expected_lines.as_slice(),
            "B1 line_cache mismatch ({context}) for text: {text:?}"
        );
        assert_eq!(
            state.merged_tokens(),
            tokenize(&text),
            "B1 merged_tokens mismatch ({context})"
        );
    }

    fn make_table(schema: &str, name: &str, kind: ObjectKind, cols: &[&str]) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind,
            columns: cols
                .iter()
                .enumerate()
                .map(|(i, c)| ColumnInfo {
                    name: (*c).into(),
                    data_type: "text".into(),
                    nullable: true,
                    default_expr: None,
                    is_primary_key: i == 0,
                    ordinal: (i + 1) as u32,
                    privileges: None,
                })
                .collect(),
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: Some(100),
        }
    }

    #[test]
    fn b1_incremental_lexing_parity_across_multiline_comments_quotes_and_undo_redo() {
        let initial = "SELECT id, email\nFROM public.users\nWHERE active = true;\nSELECT 42;";
        let mut ed = SqlEditorState::new_headless(initial);
        assert_b1_parity(&ed, "initial");

        // 1. Single-line edit in the middle
        let pos = ed.text().find("email").unwrap();
        ed.replace_byte_range(pos..pos + 5, "full_name");
        assert_b1_parity(&ed, "single-line replace");

        // 2. Open a multi-line block comment on line 0 (invalidates downstream lines)
        ed.replace_byte_range(0..0, "/* ");
        assert!(matches!(
            ed.line_cache().lines()[0].end_state,
            LineState::InBlockComment { depth: 1 }
        ));
        assert_b1_parity(&ed, "open block comment");

        // 3. Close block comment on line 2
        let where_pos = ed.text().find("WHERE").unwrap();
        ed.replace_byte_range(where_pos..where_pos, "*/ ");
        assert_eq!(ed.line_cache().lines()[2].end_state, LineState::Normal);
        assert_b1_parity(&ed, "close block comment");

        // 4. Multi-line insert with Postgres dollar quote
        let end = ed.len_bytes();
        ed.replace_byte_range(end..end, "\nCREATE FUNCTION f() RETURNS void AS $fn$\nBEGIN\n  PERFORM 1;\nEND;\n$fn$ LANGUAGE plpgsql;");
        assert_b1_parity(&ed, "insert dollar-quoted function");

        // 5. Break closing dollar tag so it stays open to EOF, then repair it
        let close_tag = ed.text().rfind("$fn$").unwrap();
        ed.replace_byte_range(close_tag + 1..close_tag + 3, "xx");
        assert!(matches!(
            ed.line_cache().lines().last().unwrap().end_state,
            LineState::InDollarQuote { .. }
        ));
        assert_b1_parity(&ed, "broken dollar tag");

        // 6. Multi-line deletion spanning 3 lines
        let from_pos = ed.text().find("FROM").unwrap();
        let semi_pos = ed.text().find("SELECT 42;").unwrap();
        ed.replace_byte_range(from_pos..semi_pos, "-- deleted\n");
        assert_b1_parity(&ed, "multi-line delete");

        // 7. Undo every edit back to initial and assert B1 parity at every step
        let mut undo_steps = 0;
        while ed.undo() {
            undo_steps += 1;
            assert_b1_parity(&ed, &format!("undo step {undo_steps}"));
        }
        assert_eq!(ed.text(), initial);
        assert!(!ed.is_dirty());

        // 8. Redo every edit forward and assert B1 parity at every step
        let mut redo_steps = 0;
        while ed.redo() {
            redo_steps += 1;
            assert_b1_parity(&ed, &format!("redo step {redo_steps}"));
        }
        assert_eq!(undo_steps, redo_steps);
        assert!(ed.is_dirty());
    }

    #[test]
    fn b1_crlf_line_break_splitting_and_merging_parity() {
        let mut ed = SqlEditorState::new_headless("SELECT 1;\r\nSELECT 2;\r\nSELECT 3;");
        assert_b1_parity(&ed, "crlf initial");
        assert_eq!(ed.line_count(), 3);

        // Insert between \r and \n to split CRLF
        let cr_pos = ed.text().find('\r').unwrap();
        ed.replace_byte_range(cr_pos + 1..cr_pos + 1, "x");
        assert_b1_parity(&ed, "split crlf");
        assert_eq!(ed.line_count(), 4);

        // Delete the inserted 'x' so \r and \n merge back into CRLF
        ed.replace_byte_range(cr_pos + 1..cr_pos + 2, "");
        assert_b1_parity(&ed, "merge back crlf");
        assert_eq!(ed.line_count(), 3);

        // Undo & redo CRLF merge/split
        assert!(ed.undo());
        assert_b1_parity(&ed, "undo crlf merge");
        assert!(ed.undo());
        assert_b1_parity(&ed, "undo crlf split");
        assert!(ed.redo());
        assert_b1_parity(&ed, "redo crlf split");
    }

    #[test]
    fn cursor_navigation_utf8_multibyte_emoji_and_utf16_offsets() {
        // Contains ASCII, 2-byte UTF-8 ('é'), 3-byte CJK ('日'), and 4-byte emoji ('😀' = 2 UTF-16 CU).
        let text = "aé日😀b\nhi\nlong_third_line";
        let mut ed = SqlEditorState::new_headless(text);
        assert_b1_parity(&ed, "utf8 initial");

        // Verify exact UTF-16 <-> UTF-8 conversions for every char boundary
        let mut utf16 = 0usize;
        for (byte_idx, ch) in text.char_indices() {
            assert_eq!(ed.byte_to_utf16(byte_idx), utf16);
            assert_eq!(ed.utf16_to_byte(utf16), byte_idx);
            utf16 += ch.len_utf16();
        }
        assert_eq!(ed.byte_to_utf16(text.len()), utf16);
        assert_eq!(ed.utf16_to_byte(utf16), text.len());

        // Mid-surrogate UTF-16 index clamps safely to char boundary (never panics)
        let emoji_byte = text.find('😀').unwrap();
        let emoji_utf16 = ed.byte_to_utf16(emoji_byte);
        let mid_surrogate_byte = ed.utf16_to_byte(emoji_utf16 + 1);
        assert!(text.is_char_boundary(mid_surrogate_byte));

        // Walk right across multibyte chars with selection
        ed.set_cursor_byte(0, false);
        ed.move_right(false); // past 'a'
        assert_eq!(ed.cursor_byte(), 1);
        ed.move_right(true); // select 'é'
        assert_eq!(ed.selected_text().as_deref(), Some("é"));
        ed.move_right(true); // select 'é日'
        assert_eq!(ed.selected_text().as_deref(), Some("é日"));
        ed.move_right(true); // select 'é日😀'
        assert_eq!(ed.selected_text().as_deref(), Some("é日😀"));

        // Move home / end on line 0
        ed.move_home(false);
        assert_eq!(ed.cursor_line_col(), (0, 0));
        ed.move_end(false);
        assert_eq!(ed.cursor_line_col(), (0, 5)); // 5 chars: a, é, 日, 😀, b

        // Preferred column preserved across short middle line ("hi", len 2) to line 2 ("long_third_line")
        ed.move_down(false);
        assert_eq!(ed.cursor_line_col(), (1, 2)); // clamped to "hi"
        ed.move_down(false);
        assert_eq!(ed.cursor_line_col(), (2, 5)); // restored preferred col 5!

        // Move up back to line 0 preserves preferred col 5
        ed.move_up(false);
        assert_eq!(ed.cursor_line_col(), (1, 2));
        ed.move_up(false);
        assert_eq!(ed.cursor_line_col(), (0, 5));

        // Backspace & delete_forward handle multibyte chars cleanly
        ed.move_left(false); // before 'b', after '😀'
        ed.backspace(); // removes '😀'
        assert_eq!(ed.text(), "aé日b\nhi\nlong_third_line");
        assert_b1_parity(&ed, "after emoji backspace");
        ed.delete_forward(); // removes 'b'
        assert_eq!(ed.text(), "aé日\nhi\nlong_third_line");
        assert_b1_parity(&ed, "after delete_forward");
    }

    #[test]
    fn word_line_all_selection_and_replace_all_undo_and_load_text() {
        let mut ed = SqlEditorState::new_headless("SELECT user_id, email FROM users;\nSELECT 1;");

        // Word selection on "user_id"
        let uid_pos = ed.text().find("user_id").unwrap();
        ed.select_word_at(uid_pos + 3);
        assert_eq!(ed.selected_text().as_deref(), Some("user_id"));

        // Line selection on line 0 includes newline
        ed.select_line_at(2);
        assert_eq!(
            ed.selected_text().as_deref(),
            Some("SELECT user_id, email FROM users;\n")
        );

        // Select all
        ed.select_all();
        assert_eq!(ed.selected_text().as_deref(), Some(ed.text().as_str()));

        // replace_all is undoable (e.g., Format SQL)
        let before_format = ed.text();
        ed.replace_all("SELECT\n  user_id,\n  email\nFROM users;\nSELECT 1;");
        assert!(ed.is_dirty());
        assert!(ed.can_undo());
        assert_b1_parity(&ed, "after replace_all");

        assert!(ed.undo());
        assert_eq!(ed.text(), before_format);
        assert!(ed.can_redo());
        assert_b1_parity(&ed, "after undo replace_all");

        // load_text resets undo/redo history and marks clean
        ed.load_text("SELECT 99;");
        assert!(!ed.is_dirty());
        assert!(!ed.can_undo());
        assert!(!ed.can_redo());
        assert_eq!(ed.cursor_byte(), 0);
        assert_b1_parity(&ed, "after load_text");
    }

    #[test]
    fn virtualization_and_ensure_cursor_visible() {
        let doc = (0..200)
            .map(|i| format!("SELECT {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut ed = SqlEditorState::new_headless(&doc);
        ed.viewport_bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(800.0), px(200.0)),
        };

        // At top
        let vis = ed.visible_line_range();
        assert_eq!(vis.start, 0);
        assert!(vis.end >= 10 && vis.end <= 12);
        assert!(ed.scrollbar_track_rect().is_some());
        assert!(ed.thumb_rect().is_some());

        // Jump cursor to line 150 and ensure visible
        let line150_byte = ed.rope.line_to_byte(150);
        ed.set_cursor_byte(line150_byte, false);
        ed.ensure_cursor_visible();
        assert!(ed.visible_line_range().contains(&150));

        // Scroll back to top via cursor move
        ed.set_cursor_byte(0, false);
        ed.ensure_cursor_visible();
        assert!(ed.visible_line_range().contains(&0));
        assert_eq!(ed.scroll_y(), 0.0);
    }

    #[test]
    fn syntax_highlighting_distinguishes_all_sql_tokens_and_schema_objects() {
        let mut cache = SchemaCache::new();
        cache.upsert_table(make_table(
            "public",
            "users",
            ObjectKind::Table,
            &["id", "email", "created_at"],
        ));
        cache.upsert_table(make_table(
            "analytics",
            "active_users_v",
            ObjectKind::View,
            &["user_id", "last_seen"],
        ));

        let line = "SELECT u.email, created_at, :user_id::int, ${tbl_name}, 'ok', 42 -- note";
        let full = format!(
            "{line}\nFROM public.users u\nJOIN analytics.active_users_v v ON v.user_id = u.id"
        );
        let ed = SqlEditorState::new_headless(&full);

        let ctx = StatementContext::from_line_window(ed.line_cache(), 0..3, Some(&cache));
        let line0 = &ed.line_cache().lines()[0];
        let line1 = &ed.line_cache().lines()[1];
        let line2 = &ed.line_cache().lines()[2];

        let spans0 = classify_line_with_context(line0, Some(&cache), &ctx);
        let spans1 = classify_line_with_context(line1, Some(&cache), &ctx);
        let spans2 = classify_line_with_context(line2, Some(&cache), &ctx);

        let find_kind =
            |src: &str, spans: &[(std::ops::Range<usize>, HighlightKind)], needle: &str| {
                let pos = src
                    .find(needle)
                    .unwrap_or_else(|| panic!("missing {needle:?}"));
                spans
                    .iter()
                    .find(|(r, _)| r.start == pos && r.end == pos + needle.len())
                    .map(|(_, k)| *k)
                    .unwrap_or_else(|| panic!("no span for {needle:?}"))
            };

        assert_eq!(find_kind(line, &spans0, "SELECT"), HighlightKind::Keyword);
        assert_eq!(find_kind(line, &spans0, "email"), HighlightKind::Column);
        assert_eq!(
            find_kind(line, &spans0, "created_at"),
            HighlightKind::Column
        );
        assert_eq!(find_kind(line, &spans0, ":user_id"), HighlightKind::Param);
        assert_eq!(find_kind(line, &spans0, "::int"), HighlightKind::PgCast);
        assert_eq!(
            find_kind(line, &spans0, "${tbl_name}"),
            HighlightKind::SubstVar
        );
        assert_eq!(find_kind(line, &spans0, "'ok'"), HighlightKind::StringLit);
        assert_eq!(find_kind(line, &spans0, "42"), HighlightKind::Number);
        assert_eq!(find_kind(line, &spans0, "-- note"), HighlightKind::Comment);

        let l1_src = "FROM public.users u";
        assert_eq!(find_kind(l1_src, &spans1, "public"), HighlightKind::Schema);
        assert_eq!(find_kind(l1_src, &spans1, "users"), HighlightKind::Table);

        let l2_src = "JOIN analytics.active_users_v v ON v.user_id = u.id";
        assert_eq!(
            find_kind(l2_src, &spans2, "analytics"),
            HighlightKind::Schema
        );
        assert_eq!(
            find_kind(l2_src, &spans2, "active_users_v"),
            HighlightKind::View
        );
        assert_eq!(find_kind(l2_src, &spans2, "user_id"), HighlightKind::Column);
        let u_id_pos = l2_src.rfind("id").unwrap();
        assert_eq!(
            spans2
                .iter()
                .find(|(r, _)| r.start == u_id_pos && r.end == u_id_pos + 2)
                .map(|(_, k)| *k),
            Some(HighlightKind::Column)
        );

        // Verify PRD requirement: `:param` and `${subst}` have distinct colors!
        let tokens = ThemeTokens::dark();
        assert_ne!(
            highlight_color(HighlightKind::Param, &tokens),
            highlight_color(HighlightKind::SubstVar, &tokens)
        );
        assert_ne!(
            highlight_color(HighlightKind::Table, &tokens),
            highlight_color(HighlightKind::Column, &tokens)
        );
        assert_ne!(
            highlight_color(HighlightKind::Table, &tokens),
            highlight_color(HighlightKind::StringLit, &tokens)
        );
        assert_ne!(
            highlight_color(HighlightKind::Keyword, &tokens),
            highlight_color(HighlightKind::Plain, &tokens)
        );

        // Verify TextRun contiguity with and without IME marked underline
        let runs = build_text_runs(line, line0, Some(&cache), &ctx, &tokens, None);
        let total_len: usize = runs.iter().map(|r| r.len).sum();
        assert_eq!(total_len, line.len());

        let marked = 7..14; // overlaps `u.email`
        let marked_runs = build_text_runs(line, line0, Some(&cache), &ctx, &tokens, Some(marked));
        let marked_total: usize = marked_runs.iter().map(|r| r.len).sum();
        assert_eq!(marked_total, line.len());
        assert!(marked_runs.iter().any(|r| r.underline.is_some()));
    }

    #[test]
    fn fast_single_line_edit_and_highlight_on_5k_lines_with_10k_table_schema() {
        let mut cache = SchemaCache::new();
        cache.upsert_tables_batch((0..10_000).map(|i| {
            make_table(
                "public",
                &format!("tbl_{i:05}"),
                if i % 10 == 0 {
                    ObjectKind::View
                } else {
                    ObjectKind::Table
                },
                &["id", "tenant_id", "amount", "created_at"],
            )
        }));
        assert_eq!(cache.table_count(), 10_000);
        let schema = Arc::new(cache);

        let doc = (0..5_000)
            .map(|i| {
                format!(
                    "SELECT t.id, t.amount FROM public.tbl_{:05} t WHERE t.tenant_id = :tid_{i};",
                    i % 10_000
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut ed = SqlEditorState::new_headless(&doc);
        ed.set_schema_cache(Some(schema.clone()));
        assert_eq!(ed.line_count(), 5_000);

        // Measure single-line edit + visible viewport highlighting on line 2501 (Table)
        // and verify line 2500 (View) as well.
        let tokens = ThemeTokens::dark();
        let target_line = 2_501;
        let edit_pos = ed.rope.line_to_byte(target_line) + 7; // right before `t.id`

        let t0 = Instant::now();
        ed.replace_byte_range(edit_pos..edit_pos, "t.created_at, ");
        let visible = (target_line - 1)..(target_line + 39);
        let ctx =
            StatementContext::from_line_window(ed.line_cache(), visible.clone(), Some(&schema));
        let mut total_runs = 0usize;
        for line_idx in visible {
            let line_str = ed.line_content_str(line_idx);
            let entry = &ed.line_cache().lines()[line_idx];
            let runs = build_text_runs(&line_str, entry, Some(&schema), &ctx, &tokens, None);
            assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), line_str.len());
            total_runs += runs.len();
        }
        let elapsed = t0.elapsed();

        assert!(total_runs > 0);
        // Verify classification on the edited line spotted schema, table, and newly inserted column
        let edited_entry = &ed.line_cache().lines()[target_line];
        let edited_spans = classify_line_with_context(edited_entry, Some(&schema), &ctx);
        assert!(edited_spans.iter().any(|(_, k)| *k == HighlightKind::Table));
        assert!(
            edited_spans
                .iter()
                .any(|(_, k)| *k == HighlightKind::Column)
        );
        assert!(
            edited_spans
                .iter()
                .any(|(_, k)| *k == HighlightKind::Schema)
        );

        let view_entry = &ed.line_cache().lines()[2_500];
        let view_spans = classify_line_with_context(view_entry, Some(&schema), &ctx);
        assert!(view_spans.iter().any(|(_, k)| *k == HighlightKind::View));

        // Even in unoptimized debug builds, incremental edit + 40-line highlight should be well under 200ms
        // (and sub-millisecond in release, easily meeting the < 8ms p99 target).
        assert!(
            elapsed.as_millis() < 200,
            "5k-line edit + 10k-table highlight took too long: {elapsed:?}"
        );
    }

    #[test]
    fn undo_stack_is_bounded_and_dirty_flag_tracks_mark_clean() {
        let mut ed = SqlEditorState::new_headless("SELECT ");
        ed.set_cursor_byte(ed.len_bytes(), false);
        for i in 0..520 {
            ed.insert_text(&format!("{i}"));
        }
        assert!(ed.is_dirty());
        ed.mark_clean();
        assert!(!ed.is_dirty());

        // One more edit makes it dirty; undoing returns to clean.
        ed.insert_text(";");
        assert!(ed.is_dirty());
        assert!(ed.undo());
        assert!(!ed.is_dirty());
        assert_b1_parity(&ed, "undo back to clean");

        // Undoing further makes it dirty again and stops at the 500-entry cap.
        let mut count = 0;
        while ed.undo() {
            count += 1;
        }
        assert_eq!(count, 499);
        assert!(ed.is_dirty());
        assert_b1_parity(&ed, "undo to history floor");
    }

    #[test]
    fn single_line_classify_line_highlights_table_and_columns_without_context() {
        let mut cache = SchemaCache::new();
        cache.upsert_table(make_table(
            "public",
            "orders",
            ObjectKind::Table,
            &["id", "total_cents"],
        ));
        let ed = SqlEditorState::new_headless("SELECT orders.total_cents FROM orders");
        let spans = classify_line(&ed.line_cache().lines()[0], Some(&cache));
        let src = ed.text();
        let total_pos = src.find("total_cents").unwrap();
        let table_pos = src.rfind("orders").unwrap();
        assert_eq!(
            spans
                .iter()
                .find(|(r, _)| r.start == total_pos && r.end == total_pos + 11)
                .map(|(_, k)| *k),
            Some(HighlightKind::Column)
        );
        assert_eq!(
            spans
                .iter()
                .find(|(r, _)| r.start == table_pos && r.end == table_pos + 6)
                .map(|(_, k)| *k),
            Some(HighlightKind::Table)
        );
    }

    #[test]
    fn params_inside_strings_comments_and_dollar_quotes_are_not_highlighted_as_params() {
        let src = "SELECT ':a ${t}', x::text, :real, ${tbl}\n/* :b\n${c} */ $body$\n:d ${e}\n$body$ -- :f";
        let ed = SqlEditorState::new_headless(src);
        let mut params = Vec::new();
        let mut substs = Vec::new();
        let mut casts = Vec::new();
        for (line_src, entry) in src.split('\n').zip(ed.line_cache().lines()) {
            for (range, kind) in highlight::classify_line(entry, None) {
                let text = line_src[range].to_string();
                match kind {
                    HighlightKind::Param => params.push(text),
                    HighlightKind::SubstVar => substs.push(text),
                    HighlightKind::PgCast => casts.push(text),
                    _ => {}
                }
            }
        }
        assert_eq!(params, vec![":real"]);
        assert_eq!(substs, vec!["${tbl}"]);
        assert_eq!(casts, vec!["::text"]);

        let tokens = ThemeTokens::dark();
        assert_ne!(
            highlight_color(HighlightKind::Param, &tokens),
            highlight_color(HighlightKind::SubstVar, &tokens)
        );
        assert_ne!(
            highlight_color(HighlightKind::Param, &tokens),
            highlight_color(HighlightKind::PgCast, &tokens)
        );
    }
}
