//! Custom GPUI 2D-virtualized Result Grid (`VirtualGridElement`, 90 fps)
//! promoted from `spike/src/grid.rs` with inline cell editing, dirty/insert/delete
//! highlights, clickable foreign-key navigation, and memory warning/cap guards.

mod element;
mod state;

pub use element::VirtualGridElement;
pub use state::{
    GRID_BANNER_HEIGHT, GRID_CELL_PAD_X, GRID_DEFAULT_COL_WIDTH, GRID_FK_BUTTON_WIDTH,
    GRID_MAX_COL_WIDTH, GRID_MAX_PREVIEW_CHARS, GRID_MIN_COL_WIDTH, VirtualGridState,
};

/// Body row height: `row-list` (28px).
pub const GRID_ROW_HEIGHT: f32 = ::tokens::ROW_LIST;
/// Header row: a `row-list` row plus half a `space-1`, so the header band
/// reads as a distinct, slightly taller strip.
pub const GRID_HEADER_HEIGHT: f32 = ::tokens::ROW_LIST + ::tokens::SPACE_1 / 2.0;
/// Row-number gutter width (`space-8` x 2).
pub const GRID_ROW_NUM_WIDTH: f32 = ::tokens::SPACE_8 * 2.0;
/// Scrollbar thickness (`space-3`, as in Invoke Git).
pub const GRID_SCROLLBAR_THICKNESS: f32 = ::tokens::SPACE_3;
pub const GRID_PREFETCH_THRESHOLD_ROWS: usize = 200;
pub const GRID_DEFAULT_MEMORY_WARNING_BYTES: usize = 256 * 1024 * 1024;
pub const GRID_DEFAULT_MEMORY_CAP_BYTES: usize = 512 * 1024 * 1024;

/// Row-level visual status driven by `Q2` (`EditQueueState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowVisualState {
    Clean,
    Updated,
    Inserted,
    Deleted,
}

/// Pending cell display override from the inline edit queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellOverride {
    pub display_text: String,
    pub is_null: bool,
    pub is_dirty: bool,
}

/// Foreign-key metadata attached to a result column for clickable FK navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FkColumnHint {
    pub col_index: usize,
    pub constraint_name: String,
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
}

/// Active inline editor buffer for one cell inside [`VirtualGridState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineEditBuffer {
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub is_null: bool,
}

/// Memory budget status for deep result-set scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryStatus {
    Normal,
    Warning { bytes: usize },
    CapReached { bytes: usize },
}

/// Semantic actions emitted by [`VirtualGridElement`] to its host view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridAction {
    SelectCell {
        row: usize,
        col: usize,
    },
    StartInlineEdit {
        row: usize,
        col: usize,
    },
    CommitInlineEdit {
        row: usize,
        col: usize,
        value: Option<String>,
    },
    CancelInlineEdit,
    NavigateForeignKey {
        row: usize,
        col: usize,
        raw_value: String,
        target_schema: String,
        target_table: String,
        target_column: String,
    },
    OpenValueViewer {
        row: usize,
        col: usize,
    },
    PrefetchNextPage,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use db_core::storage::{ColumnData, ColumnMeta, ResultPage};
    use gpui::{Bounds, Pixels, point, px, size};

    use super::*;

    fn viewport(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    fn make_20_col_schema() -> Vec<ColumnMeta> {
        let types = [
            "int8",
            "bool",
            "int2",
            "int4",
            "float8",
            "numeric",
            "timestamp",
            "timestamptz",
            "uuid",
            "json",
            "jsonb",
            "bytea",
            "text",
            "varchar",
            "int4",
            "int8",
            "bool",
            "text",
            "text",
            "text",
        ];
        types
            .iter()
            .enumerate()
            .map(|(i, ty)| ColumnMeta {
                name: format!("col_{i}"),
                type_name: (*ty).to_string(),
                type_oid: 25,
            })
            .collect()
    }

    fn make_int_page(col_count: usize, start_id: i64, rows: usize) -> ResultPage {
        let mut columns = Vec::with_capacity(col_count);
        for c in 0..col_count {
            let mut col = ColumnData::new_int64(rows);
            for r in 0..rows {
                col.push_i64(Some(start_id + r as i64 + (c as i64 * 1_000_000)));
            }
            columns.push(col);
        }
        ResultPage {
            row_count: rows,
            columns,
        }
    }

    #[test]
    fn a_theme_change_drops_the_shaped_caches() {
        use ::tokens::Theme;
        let mut grid = VirtualGridState::new();
        grid.sync_cache_theme(Theme::Dark);
        assert_eq!(grid.cache_theme, Some(Theme::Dark));
        grid.sync_cache_theme(Theme::Light);
        assert_eq!(grid.cache_theme, Some(Theme::Light));
        grid.invalidate_theme_cache();
        assert_eq!(grid.cache_theme, None);
        assert!(grid.fk_glyph_cache.is_none());
        assert_eq!(grid.cache_entry_counts(), (0, 0, 0));
    }

    #[test]
    fn column_width_heuristics_and_resize_math() {
        assert_eq!(VirtualGridState::initial_column_width("bool"), 84.0);
        assert_eq!(VirtualGridState::initial_column_width("int2"), 96.0);
        assert_eq!(VirtualGridState::initial_column_width("int4"), 96.0);
        assert_eq!(VirtualGridState::initial_column_width("int8"), 124.0);
        assert_eq!(VirtualGridState::initial_column_width("float8"), 124.0);
        assert_eq!(VirtualGridState::initial_column_width("numeric"), 124.0);
        assert_eq!(VirtualGridState::initial_column_width("timestamp"), 210.0);
        assert_eq!(VirtualGridState::initial_column_width("timestamptz"), 210.0);
        assert_eq!(VirtualGridState::initial_column_width("uuid"), 280.0);
        assert_eq!(VirtualGridState::initial_column_width("json"), 260.0);
        assert_eq!(VirtualGridState::initial_column_width("jsonb"), 260.0);
        assert_eq!(VirtualGridState::initial_column_width("bytea"), 136.0);
        assert_eq!(VirtualGridState::initial_column_width("text"), 170.0);

        let mut grid = VirtualGridState::new();
        grid.set_schema(make_20_col_schema());
        assert_eq!(grid.col_widths.len(), 20);
        assert_eq!(grid.col_offsets.len(), 21);
        assert_eq!(grid.col_offsets[0], 0.0);
        assert_eq!(grid.col_widths[0], 124.0);
        assert_eq!(grid.col_widths[1], 84.0);
        assert_eq!(grid.col_offsets[2], 124.0 + 84.0);

        let total_before = grid.total_cols_width();
        grid.resize_column(1, 200.0);
        assert_eq!(grid.col_widths[1], 200.0);
        assert_eq!(grid.col_offsets[2], 124.0 + 200.0);
        assert!((grid.total_cols_width() - (total_before + 116.0)).abs() < 0.01);

        // Clamp min and max bounds.
        grid.resize_column(1, 10.0);
        assert_eq!(grid.col_widths[1], GRID_MIN_COL_WIDTH);
        grid.resize_column(1, 5000.0);
        assert_eq!(grid.col_widths[1], GRID_MAX_COL_WIDTH);
    }

    #[test]
    fn virtualization_2d_on_250k_rows_and_20_columns() {
        let mut grid = VirtualGridState::new();
        grid.set_schema(make_20_col_schema());
        // Viewport: body_width = 800 - 64 - 12 = 724; body_height is exactly 20 rows.
        let body_h = 20.0 * GRID_ROW_HEIGHT;
        let view_h = body_h + GRID_HEADER_HEIGHT + GRID_SCROLLBAR_THICKNESS;
        grid.viewport_bounds = viewport(0.0, 0.0, 800.0, view_h);
        assert_eq!(grid.body_width(), 724.0);
        assert_eq!(grid.body_height(), body_h);

        // Push 250,000 rows in 500-row pages (100 + 499*500 + 400).
        grid.push_page(make_int_page(20, 0, 100), false);
        for p in 0..499 {
            grid.push_page(make_int_page(20, 100 + p * 500, 500), false);
        }
        grid.push_page(make_int_page(20, 249_600, 400), true);
        assert_eq!(grid.total_row_count(), 250_000);

        // Top-left viewport.
        assert_eq!(grid.visible_row_range(), (0, 20));
        let (c_start, c_end) = grid.visible_col_range();
        assert_eq!(c_start, 0);
        assert!(
            (4..20).contains(&c_end),
            "expected subset of 20 cols, got {c_start}..{c_end}"
        );

        // Scroll deep into row 125,000 (mid-table).
        grid.scroll_y = 125_000.0 * GRID_ROW_HEIGHT;
        grid.clamp_scroll();
        assert_eq!(grid.visible_row_range(), (125_000, 125_020));

        // Partial vertical offset reveals 21 rows (top + bottom clipped).
        grid.scroll_y = 125_000.0 * GRID_ROW_HEIGHT + 13.0;
        assert_eq!(grid.visible_row_range(), (125_000, 125_021));

        // Scroll past bottom & NaN clamps cleanly.
        grid.scroll_y = 999_999_999.0;
        grid.clamp_scroll();
        assert_eq!(grid.scroll_y, grid.max_scroll_y());
        assert_eq!(grid.visible_row_range(), (249_980, 250_000));

        grid.scroll_y = f32::NAN;
        grid.scroll_x = -400.0;
        grid.clamp_scroll();
        assert_eq!(grid.scroll_y, 0.0);
        assert_eq!(grid.scroll_x, 0.0);

        // Horizontal scroll to far right shows last columns only.
        grid.scroll_x = grid.max_scroll_x();
        let (rc_start, rc_end) = grid.visible_col_range();
        assert!(
            rc_start > 10,
            "expected far-right columns, got {rc_start}..{rc_end}"
        );
        assert_eq!(rc_end, 20);

        // scroll_to_cell brings distant cell into visible ranges.
        grid.scroll_to_cell(180_500, 10);
        let (vr_s, vr_e) = grid.visible_row_range();
        let (vc_s, vc_e) = grid.visible_col_range();
        assert!(vr_s <= 180_500 && 180_500 < vr_e);
        assert!(vc_s <= 10 && 10 < vc_e);
    }

    #[test]
    fn prefetch_trigger_and_memory_warning_cap_guards() {
        let mut grid = VirtualGridState::new();
        grid.set_schema(vec![ColumnMeta {
            name: "id".into(),
            type_name: "int8".into(),
            type_oid: 20,
        }]);
        grid.viewport_bounds = viewport(0.0, 0.0, 600.0, 562.0); // 20 visible rows

        // Initial adaptive page: 100 rows, eof = false.
        // Remaining = 100 - 20 = 80 < 200 -> should prefetch immediately!
        grid.push_page(make_int_page(1, 0, 100), false);
        assert!(grid.should_prefetch(20));
        assert!(grid.maybe_trigger_prefetch());
        assert!(grid.fetch_in_flight);
        // Suppressed while fetch is in flight.
        assert!(!grid.should_prefetch(20));
        assert!(!grid.maybe_trigger_prefetch());

        // Next page arrives: 500 rows (total 600), fetch_in_flight resets.
        grid.push_page(make_int_page(1, 100, 500), false);
        assert!(!grid.fetch_in_flight);
        // At top (visible_end = 20): remaining = 580 >= 200 -> no prefetch yet.
        assert!(!grid.should_prefetch(20));
        // Near threshold: visible_end = 400 -> remaining = 200 (not < 200).
        assert!(!grid.should_prefetch(400));
        // Past threshold: visible_end = 401 -> remaining = 199 < 200 -> prefetch!
        assert!(grid.should_prefetch(401));

        // Memory warning & cap thresholds.
        let mem_bytes = grid.table().memory_bytes();
        assert!(mem_bytes > 0);
        assert_eq!(grid.memory_status(), MemoryStatus::Normal);
        assert_eq!(grid.banner_height(), 0.0);

        // Warning allows prefetching to continue, but enables the warning banner.
        grid.memory_warning_bytes = mem_bytes;
        grid.memory_cap_bytes = mem_bytes * 2 + 1;
        assert_eq!(
            grid.memory_status(),
            MemoryStatus::Warning { bytes: mem_bytes }
        );
        assert_eq!(grid.banner_height(), GRID_BANNER_HEIGHT);
        assert!(grid.should_prefetch(500));

        // CapReached suppresses prefetching to prevent OOM!
        grid.memory_cap_bytes = mem_bytes;
        assert_eq!(
            grid.memory_status(),
            MemoryStatus::CapReached { bytes: mem_bytes }
        );
        assert_eq!(grid.banner_height(), GRID_BANNER_HEIGHT);
        assert!(!grid.should_prefetch(599));
        assert!(!grid.maybe_trigger_prefetch());

        // EOF suppresses prefetching even when memory is Normal.
        grid.memory_warning_bytes = GRID_DEFAULT_MEMORY_WARNING_BYTES;
        grid.memory_cap_bytes = GRID_DEFAULT_MEMORY_CAP_BYTES;
        grid.push_page(make_int_page(1, 600, 50), true);
        assert!(grid.eof);
        assert!(!grid.should_prefetch(650));
    }

    #[test]
    fn inline_edit_buffer_lifecycle_and_permission_gate() {
        let mut grid = VirtualGridState::new();
        grid.set_can_inline_edit(true);
        assert!(grid.editing_cell().is_none());

        // No-op when no cell is being edited.
        assert!(!grid.edit_push_char('a'));
        assert!(!grid.edit_backspace());
        assert!(!grid.edit_toggle_null());
        assert!(grid.commit_inline_edit_buffer().is_none());

        // Start editing a non-NULL cell.
        grid.start_inline_edit(3, 1, "alice".into(), false);
        assert_eq!(
            grid.editing_cell(),
            Some(&InlineEditBuffer {
                row: 3,
                col: 1,
                text: "alice".into(),
                is_null: false,
            })
        );

        // Typing & backspace.
        assert!(grid.edit_push_char('!'));
        assert!(!grid.edit_push_char('\n')); // control chars ignored
        assert_eq!(grid.editing_cell().unwrap().text, "alice!");
        assert!(grid.edit_backspace());
        assert!(grid.edit_backspace());
        assert_eq!(grid.editing_cell().unwrap().text, "alic");
        assert!(grid.edit_push_str("ia\r\n"));
        assert_eq!(grid.editing_cell().unwrap().text, "alicia");

        // Commit produces GridAction::CommitInlineEdit and clears buffer.
        assert_eq!(
            grid.commit_inline_edit_buffer(),
            Some(GridAction::CommitInlineEdit {
                row: 3,
                col: 1,
                value: Some("alicia".into()),
            })
        );
        assert!(grid.editing_cell().is_none());

        // NULL toggle lifecycle.
        grid.start_inline_edit(4, 2, "old".into(), false);
        assert!(grid.edit_toggle_null());
        assert!(grid.editing_cell().unwrap().is_null);
        // Typing while NULL clears NULL flag and replaces with typed char.
        assert!(grid.edit_push_char('9'));
        assert!(!grid.editing_cell().unwrap().is_null);
        assert_eq!(grid.editing_cell().unwrap().text, "9");
        // Toggle back to NULL and commit -> value: None.
        assert!(grid.edit_toggle_null());
        assert_eq!(
            grid.commit_inline_edit_buffer(),
            Some(GridAction::CommitInlineEdit {
                row: 4,
                col: 2,
                value: None,
            })
        );

        // Cancel lifecycle.
        grid.start_inline_edit(1, 0, "tmp".into(), false);
        assert_eq!(
            grid.cancel_inline_edit_buffer(),
            Some(GridAction::CancelInlineEdit)
        );
        assert!(grid.editing_cell().is_none());

        // set_can_inline_edit(false) clears active inline edit immediately.
        grid.start_inline_edit(2, 0, "abc".into(), false);
        assert!(grid.editing_cell().is_some());
        grid.set_can_inline_edit(false);
        assert!(!grid.can_inline_edit);
        assert!(grid.editing_cell().is_none());
    }

    #[test]
    fn edit_overlays_and_cell_value_resolution_across_server_and_draft_rows() {
        let mut grid = VirtualGridState::new();
        grid.set_schema(vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "int4".into(),
                type_oid: 23,
            },
            ColumnMeta {
                name: "name".into(),
                type_name: "text".into(),
                type_oid: 25,
            },
            ColumnMeta {
                name: "raw".into(),
                type_name: "bytea".into(),
                type_oid: 17,
            },
        ]);

        let mut c_id = ColumnData::new_int32(3);
        let mut c_name = ColumnData::new_text(3);
        let mut c_raw = ColumnData::new_bytes(3);
        c_id.push_i32(Some(10));
        c_name.push_text(Some("alpha"));
        c_raw.push_bytes(Some(&[0xde, 0xad]));
        c_id.push_i32(Some(20));
        c_name.push_text(Some("beta"));
        c_raw.push_bytes(None);
        c_id.push_i32(Some(30));
        c_name.push_text(None);
        c_raw.push_bytes(None);

        grid.push_page(
            ResultPage {
                row_count: 3,
                columns: vec![c_id, c_name, c_raw],
            },
            true,
        );

        let mut row_states = HashMap::new();
        row_states.insert(0, RowVisualState::Updated);
        row_states.insert(2, RowVisualState::Deleted);

        let mut overrides = HashMap::new();
        overrides.insert(
            (0, 1),
            CellOverride {
                display_text: "alpha_edited".into(),
                is_null: false,
                is_dirty: true,
            },
        );
        overrides.insert(
            (1, 1),
            CellOverride {
                display_text: String::new(),
                is_null: true,
                is_dirty: true,
            },
        );

        let inserted_rows = vec![vec![Some("40".into()), Some("delta".into()), None]];

        grid.set_edit_overlay(row_states, overrides, inserted_rows);

        assert_eq!(grid.total_row_count(), 4);
        assert_eq!(grid.inserted_row_count(), 1);
        assert_eq!(grid.row_visual_state(0), RowVisualState::Updated);
        assert_eq!(grid.row_visual_state(1), RowVisualState::Clean);
        assert_eq!(grid.row_visual_state(2), RowVisualState::Deleted);
        assert_eq!(grid.row_visual_state(3), RowVisualState::Inserted);

        // Overridden non-NULL cell.
        assert_eq!(grid.cell_full_value(0, 1).as_deref(), Some("alpha_edited"));
        assert!(!grid.cell_is_null(0, 1));
        assert!(grid.cell_override(0, 1).unwrap().is_dirty);

        // Overridden NULL cell.
        assert_eq!(grid.cell_full_value(1, 1), None);
        assert!(grid.cell_is_null(1, 1));

        // Original server raw bytes stay readable; draft rows have no raw bytes.
        assert_eq!(grid.cell_raw_bytes(0, 2), Some(&[0xde, 0xad][..]));
        assert_eq!(grid.cell_raw_bytes(3, 2), None);

        // Draft inserted row resolves values & NULLs.
        assert_eq!(grid.cell_full_value(3, 0).as_deref(), Some("40"));
        assert_eq!(grid.cell_full_value(3, 1).as_deref(), Some("delta"));
        assert_eq!(grid.cell_full_value(3, 2), None);
        assert!(grid.cell_is_null(3, 2));

        // Cache was invalidated cleanly on overlay update.
        assert_eq!(grid.cache_entry_counts(), (0, 0, 0));
    }

    #[test]
    fn fk_hit_testing_distinguishes_cell_vs_badge_and_ignores_nulls() {
        let mut grid = VirtualGridState::new();
        grid.set_schema(vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "int4".into(), // width 96
                type_oid: 23,
            },
            ColumnMeta {
                name: "org_id".into(),
                type_name: "int8".into(), // width 124
                type_oid: 20,
            },
        ]);
        grid.viewport_bounds = viewport(10.0, 20.0, 600.0, 300.0);

        let mut c_id = ColumnData::new_int32(2);
        let mut c_org = ColumnData::new_int64(2);
        c_id.push_i32(Some(1));
        c_org.push_i64(Some(42)); // non-NULL FK
        c_id.push_i32(Some(2));
        c_org.push_i64(None); // NULL FK

        grid.push_page(
            ResultPage {
                row_count: 2,
                columns: vec![c_id, c_org],
            },
            true,
        );

        grid.set_fk_columns(vec![FkColumnHint {
            col_index: 1,
            constraint_name: "users_org_id_fkey".into(),
            target_schema: "public".into(),
            target_table: "organizations".into(),
            target_column: "id".into(),
        }]);
        assert!(grid.fk_column(0).is_none());
        assert_eq!(
            grid.fk_column(1).map(|f| f.target_table.as_str()),
            Some("organizations")
        );

        // Body starts at x = 10 + 64 = 74, y = 20 + 30 = 50.
        // Col 0: x in [74, 170) (not FK)
        // Col 1: x in [170, 294) (FK; badge zone [294 - 22, 294) = [272, 294))
        let row0_y = 50.0 + 10.0;
        let row1_y = 50.0 + GRID_ROW_HEIGHT + 10.0;

        // Col 0 right edge is NOT an FK column -> hit_fk = false.
        assert_eq!(
            grid.hit_test_cell_and_fk(point(px(165.0), px(row0_y))),
            Some((0, 0, false))
        );

        // Col 1 body (left of badge zone) -> regular cell hit (hit_fk = false).
        assert_eq!(
            grid.hit_test_cell_and_fk(point(px(210.0), px(row0_y))),
            Some((0, 1, false))
        );

        // Col 1 inside rightmost 22px on non-NULL row 0 -> FK badge hit!
        assert_eq!(
            grid.hit_test_cell_and_fk(point(px(280.0), px(row0_y))),
            Some((0, 1, true))
        );

        // Col 1 inside rightmost 22px on NULL row 1 -> ignored (hit_fk = false).
        assert_eq!(
            grid.hit_test_cell_and_fk(point(px(280.0), px(row1_y))),
            Some((1, 1, false))
        );

        // Outside body (gutter, header, below last row, scrollbar) -> None.
        assert_eq!(grid.hit_test_cell_and_fk(point(px(40.0), px(row0_y))), None);
        assert_eq!(grid.hit_test_cell_and_fk(point(px(200.0), px(30.0))), None);
        assert_eq!(
            grid.hit_test_cell_and_fk(point(px(200.0), px(50.0 + GRID_ROW_HEIGHT * 3.0))),
            None
        );
    }
}
