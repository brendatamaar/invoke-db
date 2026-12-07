//! Phase 3 Grid Panel: `Q2` EditQueue wiring, Review SQL modal,
//! grant-aware inline editing, RLS error handling, Value Viewer, and FK navigation.

pub mod edit_bridge;
pub mod fk_nav;
mod result_source;
pub mod value_viewer;

use std::rc::Rc;

use db_core::edit_queue::GridEditState;
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{
    ButtonVariant, Icon, IconName, MemoryStatus, ThemeTokens, VirtualGridState, button_base,
    button_with_icon, status_pill,
};

pub use edit_bridge::{
    EditableTableTarget, GridEditController, GridEditOverlay, ValueInterner,
    format_qualified_table, format_sql_literal, is_permission_denied_error, quote_sql_string,
};
pub use result_source::{
    SEARCH_PATH_NAMES_SQL, SearchPathNames, changes_catalog, changes_name_resolution,
    disguises_a_column, source_table, unqualified_schema,
};
pub use fk_nav::{
    FK_NAVIGATION_LIMIT, FkNavigationQuery, build_fk_navigation_query, extract_fk_column_hints,
};
pub use value_viewer::{
    MAX_HEX_DUMP_BYTES, ValueFormat, ValueViewerState, format_hex_dump, render_value_viewer_panel,
};

/// Unified state for a result grid panel combining `Q2` inline editing,
/// Value Viewer inspection, Review SQL modal visibility, and RLS diagnostics.
#[derive(Debug, Default)]
pub struct GridPanelState {
    pub edit: Option<GridEditController>,
    pub value_viewer: Option<ValueViewerState>,
    pub review_sql_open: bool,
    pub rls_banner: Option<String>,
}

impl GridPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a new `Q2` [`GridEditController`] for the current editable table result.
    pub fn attach_editable_table(&mut self, controller: GridEditController) {
        self.edit = Some(controller);
        self.review_sql_open = false;
        self.rls_banner = None;
    }

    /// Detach the current edit controller (e.g. for non-editable ad-hoc JOIN queries).
    pub fn clear_edit_controller(&mut self) {
        self.edit = None;
        self.review_sql_open = false;
        self.rls_banner = None;
    }

    /// Open the Review SQL modal (`Q2::OpenReview`), freezing the draft and returning
    /// the exact deterministic SQL batch shown to the user.
    pub fn open_review_sql(&mut self) -> Result<String, String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        let sql = ctrl.open_review()?;
        self.review_sql_open = true;
        self.rls_banner = None;
        Ok(sql)
    }

    /// Close the Review SQL modal (`Q2::CloseReview`) and return to editable draft mode.
    pub fn close_review_sql(&mut self) -> Result<(), String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.close_review()?;
        self.review_sql_open = false;
        Ok(())
    }

    /// Confirm commit from the Review SQL modal (`Q2::ConfirmCommit`), returning the exact
    /// transactional SQL batch (verified against `InvReviewedEqualsExecuted`).
    pub fn confirm_commit(&mut self) -> Result<String, String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.confirm_commit()
    }

    /// Handle successful server commit (`Q2::CommitSucceeded`).
    pub fn on_commit_succeeded(&mut self) -> Result<(), String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.on_commit_succeeded()?;
        self.review_sql_open = false;
        self.rls_banner = None;
        Ok(())
    }

    /// Handle server permission/RLS/trigger rejection (`Q2::CommitPermissionDenied`),
    /// preserving all pending edits and displaying the RLS diagnostic banner.
    pub fn on_commit_permission_denied(&mut self, server_message: String) -> Result<(), String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.on_commit_permission_denied(server_message)?;
        self.review_sql_open = false;
        self.rls_banner = ctrl.rls_error_detail().map(ToOwned::to_owned);
        Ok(())
    }

    /// Handle non-permission commit failure (`Q2::CommitOtherError`), preserving pending edits.
    pub fn on_commit_other_error(&mut self, server_message: String) -> Result<(), String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.on_commit_other_error(server_message)?;
        self.review_sql_open = false;
        self.rls_banner = None;
        Ok(())
    }

    /// Roll back all local pending edits (`Q2::RollbackLocal`), restoring exact server state.
    pub fn rollback_local(&mut self) -> Result<(), String> {
        let ctrl = self
            .edit
            .as_mut()
            .ok_or_else(|| "Grid is not bound to an editable table".to_string())?;
        ctrl.rollback_local()?;
        self.review_sql_open = false;
        self.rls_banner = None;
        Ok(())
    }

    /// Dismiss the RLS banner without discarding preserved draft edits.
    pub fn dismiss_rls_banner(&mut self) {
        self.rls_banner = None;
    }

    /// Open or replace the Value Viewer with an inspected cell.
    pub fn open_value_viewer(&mut self, viewer: ValueViewerState) {
        self.value_viewer = Some(viewer);
    }

    /// Close the Value Viewer panel.
    pub fn close_value_viewer(&mut self) {
        self.value_viewer = None;
    }

    /// Synchronize this panel's `Q2` edit overlay and inline-edit capability into `grid`.
    pub fn sync_overlay_to_grid(&self, grid: &mut VirtualGridState) {
        if let Some(ref ctrl) = self.edit {
            ctrl.sync_to_grid(grid);
        } else {
            grid.set_can_inline_edit(false);
        }
    }
}

/// Mouse-first toolbar actions emitted by [`render_grid_toolbar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GridPanelToolbarAction {
    InsertRow,
    DeleteSelectedRow,
    OpenReviewSql,
    RollbackLocal,
    OpenValueViewer,
    CancelQuery,
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn format_memory_bytes(bytes: usize) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn disabled_toolbar_button(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    tokens: &ThemeTokens,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::MEDIUM)
        .text_color(tokens.text_disabled)
        .cursor_default()
        .child(Icon::new(icon, tokens.text_disabled).size(12.0))
        .child(label.into())
        .into_any_element()
}

/// Mouse-first grid toolbar with grant-aware edit buttons (`+ Insert Row`, `Delete Row`),
/// `Review SQL (N)`, `Rollback Local`, `Inspect Cell`, `Cancel Query` (when running),
/// and memory warning/cap status pills.
pub fn render_grid_toolbar(
    panel: &GridPanelState,
    selected_cell: Option<(usize, usize)>,
    is_running: bool,
    memory_status: MemoryStatus,
    tokens: &ThemeTokens,
    on_action: impl Fn(GridPanelToolbarAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let make_cb = |action: GridPanelToolbarAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| cb(action, window, cx)
    };

    let (can_insert, can_update, can_delete, pending_count, is_frozen, edit_phase) =
        match panel.edit {
            Some(ref ctrl) => (
                ctrl.can_insert(),
                ctrl.can_update(),
                ctrl.can_delete(),
                ctrl.pending_count(),
                ctrl.is_frozen(),
                Some(ctrl.edit_state()),
            ),
            None => (false, false, false, 0, false, None),
        };

    let insert_enabled = can_insert && !is_frozen;
    let delete_enabled = can_delete && !is_frozen && selected_cell.is_some();
    let review_enabled = pending_count > 0 && !is_frozen;
    let rollback_enabled = pending_count > 0 && !is_frozen;
    let inspect_enabled = selected_cell.is_some();

    let insert_btn = if insert_enabled {
        button_with_icon(
            "grid-btn-insert-row",
            IconName::Plus,
            "Insert Row",
            ButtonVariant::Ghost,
            tokens,
        )
        .h(px(24.0))
        .text_size(px(tokens.text_xs))
        .on_click(make_cb(GridPanelToolbarAction::InsertRow))
        .into_any_element()
    } else {
        disabled_toolbar_button(
            "grid-btn-insert-row-disabled",
            IconName::Plus,
            "Insert Row",
            tokens,
        )
    };

    let delete_btn = if delete_enabled {
        button_with_icon(
            "grid-btn-delete-row",
            IconName::Trash,
            "Delete Row",
            ButtonVariant::Danger,
            tokens,
        )
        .h(px(24.0))
        .text_size(px(tokens.text_xs))
        .on_click(make_cb(GridPanelToolbarAction::DeleteSelectedRow))
        .into_any_element()
    } else {
        disabled_toolbar_button(
            "grid-btn-delete-row-disabled",
            IconName::Trash,
            "Delete Row",
            tokens,
        )
    };

    let review_label = if pending_count > 0 {
        format!("Review SQL ({pending_count})")
    } else {
        "Review SQL".to_string()
    };
    let review_btn = if review_enabled {
        button_with_icon(
            "grid-btn-review-sql",
            IconName::Check,
            review_label,
            ButtonVariant::Primary,
            tokens,
        )
        .h(px(24.0))
        .text_size(px(tokens.text_xs))
        .on_click(make_cb(GridPanelToolbarAction::OpenReviewSql))
        .into_any_element()
    } else {
        disabled_toolbar_button(
            "grid-btn-review-sql-disabled",
            IconName::Check,
            review_label,
            tokens,
        )
    };

    let rollback_btn = if rollback_enabled {
        button_with_icon(
            "grid-btn-rollback-local",
            IconName::Undo,
            "Rollback",
            ButtonVariant::Ghost,
            tokens,
        )
        .h(px(24.0))
        .text_size(px(tokens.text_xs))
        .on_click(make_cb(GridPanelToolbarAction::RollbackLocal))
        .into_any_element()
    } else {
        disabled_toolbar_button(
            "grid-btn-rollback-local-disabled",
            IconName::Undo,
            "Rollback",
            tokens,
        )
    };

    let inspect_btn = if inspect_enabled {
        button_with_icon(
            "grid-btn-inspect-cell",
            IconName::Eye,
            "Inspect Cell",
            ButtonVariant::Ghost,
            tokens,
        )
        .h(px(24.0))
        .text_size(px(tokens.text_xs))
        .on_click(make_cb(GridPanelToolbarAction::OpenValueViewer))
        .into_any_element()
    } else {
        disabled_toolbar_button(
            "grid-btn-inspect-cell-disabled",
            IconName::Eye,
            "Inspect Cell",
            tokens,
        )
    };

    let mut left_group = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .child(insert_btn)
        .child(delete_btn)
        .child(div().w(px(1.0)).h(px(14.0)).mx(px(3.0)).bg(tokens.border_subtle))
        .child(review_btn)
        .child(rollback_btn)
        .child(div().w(px(1.0)).h(px(14.0)).mx(px(3.0)).bg(tokens.border_subtle))
        .child(inspect_btn);

    if is_running {
        left_group = left_group
            .child(div().w(px(1.0)).h(px(14.0)).mx(px(3.0)).bg(tokens.border_subtle))
            .child(
                button_with_icon(
                    "grid-btn-cancel-query",
                    IconName::Stop,
                    "Cancel Query",
                    ButtonVariant::Danger,
                    tokens,
                )
                .h(px(24.0))
                .text_size(px(tokens.text_xs))
                .on_click(make_cb(GridPanelToolbarAction::CancelQuery)),
            );
    }

    let mut right_group = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs));

    match memory_status {
        MemoryStatus::Normal => {}
        MemoryStatus::Warning { bytes } => {
            right_group = right_group.child(status_pill(
                format!("Memory {} (High)", format_memory_bytes(bytes)),
                tokens.warning,
                tokens,
            ));
        }
        MemoryStatus::CapReached { bytes } => {
            right_group = right_group.child(status_pill(
                format!("Memory Cap {} (Streaming Paused)", format_memory_bytes(bytes)),
                tokens.danger,
                tokens,
            ));
        }
    }

    if let Some(phase) = edit_phase {
        if !can_insert && !can_update && !can_delete {
            right_group = right_group.child(status_pill("Read-Only", tokens.text_muted, tokens));
        } else {
            match phase {
                GridEditState::Clean => {}
                GridEditState::Dirty => {
                    right_group = right_group.child(status_pill(
                        format!("{pending_count} Uncommitted"),
                        tokens.warning,
                        tokens,
                    ));
                }
                GridEditState::Reviewing => {
                    right_group =
                        right_group.child(status_pill("Reviewing SQL", tokens.info, tokens));
                }
                GridEditState::Committing => {
                    right_group =
                        right_group.child(status_pill("Committing…", tokens.accent, tokens));
                }
                GridEditState::Failed => {
                    right_group =
                        right_group.child(status_pill("Commit Failed", tokens.danger, tokens));
                }
            }
        }
    }

    div()
        .id("grid-panel-toolbar")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(tokens.header_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_surface)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(left_group)
        .child(right_group)
        .into_any_element()
}

/// Mouse-first Review SQL modal displaying the exact frozen deterministic transaction
/// (`last_reviewed_sql_text`) with explicit **Commit Transaction** and **Back to Draft** buttons.
///
/// Renders empty when `panel.review_sql_open == false` or no reviewed SQL snapshot exists.
pub fn render_review_sql_modal(
    panel: &GridPanelState,
    tokens: &ThemeTokens,
    on_commit: impl Fn(&mut Window, &mut App) + 'static,
    on_back: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    if !panel.review_sql_open {
        return div().into_any_element();
    }
    let Some(ref ctrl) = panel.edit else {
        return div().into_any_element();
    };
    let Some(sql_text) = ctrl.last_reviewed_sql() else {
        return div().into_any_element();
    };

    let target = ctrl.target();
    let table_label = if target.schema.is_empty() {
        target.table.clone()
    } else {
        format!("{}.{}", target.schema, target.table)
    };
    let pending_count = ctrl.pending_count();
    let is_committing = ctrl.edit_state() == GridEditState::Committing;

    let mut sql_lines = div()
        .id("review-sql-code-scroll")
        .flex()
        .flex_col()
        .gap(px(2.0))
        .max_h(px(300.0))
        .p(px(tokens.spacing_md))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle)
        .overflow_y_scroll();

    for line in sql_text.lines() {
        sql_lines = sql_lines.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_primary)
                .child(SharedString::from(line.to_string())),
        );
    }

    let footer = if is_committing {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(tokens.spacing_sm))
            .child(status_pill(
                "Executing transaction…",
                tokens.accent,
                tokens,
            ))
            .child(disabled_toolbar_button(
                "btn-review-sql-back-busy",
                IconName::Undo,
                "Back to Draft",
                tokens,
            ))
            .child(disabled_toolbar_button(
                "btn-review-sql-commit-busy",
                IconName::Check,
                "Commit Transaction",
                tokens,
            ))
    } else {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(tokens.spacing_sm))
            .child(
                button_base(
                    "btn-review-sql-back",
                    "Back to Draft",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(move |_ev, window, cx| on_back(window, cx)),
            )
            .child(
                button_base(
                    "btn-review-sql-commit",
                    "Commit Transaction",
                    ButtonVariant::Primary,
                    tokens,
                )
                .on_click(move |_ev, window, cx| on_commit(window, cx)),
            )
    };

    div()
        .id("review-sql-modal-backdrop")
        .absolute()
        .inset_0()
        // Clicks and scrolling must not reach the editor or grid behind.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0.0, 0.0, 0.0, 0.58))
        .p(px(tokens.spacing_lg))
        .child(
            div()
                .id("review-sql-modal-card")
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_md))
                .w(px(620.0))
                .p(px(tokens.spacing_lg))
                .rounded(px(tokens.radius_md))
                .bg(tokens.bg_surface_elevated)
                .border_1()
                .border_color(tokens.border_strong)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(tokens.spacing_sm))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens.spacing_sm))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(tokens.radius_sm))
                                        .bg(with_alpha(tokens.info, 0.16))
                                        .border_1()
                                        .border_color(with_alpha(tokens.info, 0.40))
                                        .font_family(tokens.font_mono.clone())
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(tokens.info)
                                        .child("REVIEW SQL"),
                                )
                                .child(
                                    div()
                                        .font_family(tokens.font_sans.clone())
                                        .text_size(px(tokens.text_md))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(tokens.text_primary)
                                        .child("Review SQL Before Commit"),
                                ),
                        )
                        .child(status_pill(
                            format!("{table_label} · {pending_count} row(s)"),
                            tokens.accent,
                            tokens,
                        )),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_sm))
                        .text_color(tokens.text_secondary)
                        .child(
                            "Draft edits are frozen while reviewing. Confirming will execute this exact SQL inside one transaction.",
                        ),
                )
                .child(sql_lines)
                .child(footer),
        )
        .into_any_element()
}

/// Diagnostic banner rendered when the database server rejects a commit with
/// `permission denied` (Postgres RLS policy or trigger, `SQLSTATE 42501`).
///
/// Reassures the user that all pending draft edits were preserved so they can
/// inspect, discard individual edits, or roll back locally.
pub fn render_rls_error_banner(
    panel: &GridPanelState,
    tokens: &ThemeTokens,
    on_rollback: impl Fn(&mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let Some(ref message) = panel.rls_banner else {
        return div().into_any_element();
    };

    div()
        .id("grid-rls-error-banner")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_md))
        .w_full()
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .bg(with_alpha(tokens.danger, 0.10))
        .border_b_1()
        .border_color(with_alpha(tokens.danger, 0.35))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens.spacing_sm))
                        .child(status_pill("Permission Denied (RLS / Trigger)", tokens.danger, tokens))
                        .child(
                            div()
                                .font_family(tokens.font_sans.clone())
                                .text_size(px(tokens.text_sm))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child("Draft edits preserved"),
                        ),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_secondary)
                        .child(SharedString::from(message.clone())),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_xs))
                .child(
                    button_base(
                        "btn-rls-banner-rollback",
                        "Rollback Local",
                        ButtonVariant::Danger,
                        tokens,
                    )
                    .on_click(move |_ev, window, cx| on_rollback(window, cx)),
                )
                .child(
                    button_base(
                        "btn-rls-banner-dismiss",
                        "Dismiss",
                        ButtonVariant::Ghost,
                        tokens,
                    )
                    .on_click(move |_ev, window, cx| on_dismiss(window, cx)),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use db_core::schema::{ColumnInfo, ObjectKind, SchemaCache, TableInfo, TablePrivileges};
    use db_core::storage::{ColumnData, ColumnMeta, ResultPage, ResultTable};
    use ui_kit::theme;

    use super::*;

    fn fixture_panel() -> GridPanelState {
        let mut table = ResultTable::new();
        table.set_schema(vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "bigint".into(),
                type_oid: 20,
            },
            ColumnMeta {
                name: "title".into(),
                type_name: "text".into(),
                type_oid: 25,
            },
        ]);

        let mut c_id = ColumnData::new_int64(1);
        c_id.push_i64(Some(1));
        let mut c_title = ColumnData::new_text(1);
        c_title.push_text(Some("Draft"));
        table.push_page(ResultPage {
            row_count: 1,
            columns: vec![c_id, c_title],
        });

        let mut cache = SchemaCache::new();
        cache.upsert_table(TableInfo {
            schema: "public".into(),
            name: "docs".into(),
            kind: ObjectKind::Table,
            columns: vec![
                ColumnInfo {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: true,
                    ordinal: 1,
                    privileges: None,
                },
                ColumnInfo {
                    name: "title".into(),
                    data_type: "text".into(),
                    nullable: false,
                    default_expr: None,
                    is_primary_key: false,
                    ordinal: 2,
                    privileges: None,
                },
            ],
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: Some(1),
        });

        let target = EditableTableTarget::discover(db_core::driver::DbEngine::Postgres, "public", "docs", &table, &cache)
            .unwrap();
        let ctrl = GridEditController::from_table_and_schema(target, &table, &cache);

        let mut panel = GridPanelState::new();
        panel.attach_editable_table(ctrl);
        panel
    }

    #[test]
    fn grid_panel_state_lifecycle_and_headless_ui_builders() {
        let tokens = theme();
        let mut panel = fixture_panel();
        let mut grid = VirtualGridState::new();

        // Clean state renders toolbar, empty modal, and empty RLS banner.
        let _tb_clean = render_grid_toolbar(
            &panel,
            Some((0, 1)),
            false,
            MemoryStatus::Normal,
            &tokens,
            |_, _, _| {},
        );
        let _modal_closed = render_review_sql_modal(&panel, &tokens, |_, _| {}, |_, _| {});
        let _banner_none = render_rls_error_banner(&panel, &tokens, |_, _| {}, |_, _| {});

        // Stage an edit -> sync overlay -> open review modal -> confirm commit -> RLS denied.
        panel
            .edit
            .as_mut()
            .unwrap()
            .stage_update(0, 1, Some("Published".into()))
            .unwrap();
        panel.sync_overlay_to_grid(&mut grid);
        assert!(grid.can_inline_edit);

        let reviewed_sql = panel.open_review_sql().unwrap();
        assert!(panel.review_sql_open);
        panel.sync_overlay_to_grid(&mut grid);
        assert!(!grid.can_inline_edit); // Frozen while reviewing!

        let _tb_review = render_grid_toolbar(
            &panel,
            Some((0, 1)),
            true,
            MemoryStatus::Warning {
                bytes: 300 * 1024 * 1024,
            },
            &tokens,
            |_, _, _| {},
        );
        let _modal_open = render_review_sql_modal(&panel, &tokens, |_, _| {}, |_, _| {});

        let executed_sql = panel.confirm_commit().unwrap();
        assert_eq!(reviewed_sql, executed_sql);
        let _modal_committing = render_review_sql_modal(&panel, &tokens, |_, _| {}, |_, _| {});

        panel
            .on_commit_permission_denied("ERROR: 42501: permission denied for table docs".into())
            .unwrap();
        assert!(!panel.review_sql_open);
        assert!(panel.rls_banner.is_some());
        assert_eq!(panel.edit.as_ref().unwrap().pending_count(), 1);

        let _tb_cap = render_grid_toolbar(
            &panel,
            None,
            false,
            MemoryStatus::CapReached {
                bytes: 512 * 1024 * 1024,
            },
            &tokens,
            |_, _, _| {},
        );
        let _banner_rls = render_rls_error_banner(&panel, &tokens, |_, _| {}, |_, _| {});

        // Rollback clears banner and pending edits.
        panel.rollback_local().unwrap();
        assert!(panel.rls_banner.is_none());
        assert_eq!(panel.edit.as_ref().unwrap().pending_count(), 0);
    }
}
