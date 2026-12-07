//! Multi-statement execution planning, per-statement result tab state (`Q1`),
//! and the `B2` unsafe-DML confirmation guard (`UPDATE`/`DELETE` without a
//! top-level `WHERE`).

use db_core::driver::NamedParam;
use db_core::session::{
    QueryId, SessionCore, SessionInput, SessionMode, SessionState, step as step_session,
};
use db_core::storage::{ColumnMeta, ResultPage, ResultTable};
use db_sql::{StatementSpan, executable_statements, statement_at_offset};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::{ButtonVariant, SqlEditorState, ThemeTokens, button_base};

use crate::param_ui::HistoryParamValues;

/// Statements ready to send to the runtime, plus their `:name` bindings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecutionDispatch {
    /// `(result_tab_id, sql)` per statement; `${name}` already substituted.
    pub statements: Vec<(u64, String)>,
    /// `:name` bindings (empty for parameter-free SQL).
    pub params: Vec<NamedParam>,
}

/// Which portion of the SQL editor buffer to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunScope {
    /// Execute only the statement containing the current cursor position.
    AtCursor,
    /// Execute the currently selected text (returns `Empty` if nothing is selected).
    Selection,
    /// Execute every non-blank statement in the document, one result tab per statement.
    All,
}

/// One executable SQL statement prepared for dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStatement {
    pub index: usize,
    pub sql: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub is_unsafe_dml: bool,
}

/// Output of [`plan_execution`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionPlan {
    /// No executable SQL statements were found for the requested scope.
    Empty,
    /// Safe to execute immediately (one result tab per planned statement).
    Ready(Vec<PlannedStatement>),
    /// At least one statement is an `UPDATE`/`DELETE` without a top-level `WHERE` (`B2`).
    ///
    /// Per PRD, this ALWAYS requires explicit user confirmation even when the user
    /// holds full database grants.
    NeedsUnsafeDmlConfirmation {
        statements: Vec<PlannedStatement>,
        unsafe_indices: Vec<usize>,
    },
}

/// Plan SQL execution for `scope` against the current `editor` buffer.
///
/// Uses `db_sql` (`B2`) so semicolons and `WHERE` keywords inside string literals,
/// comments, dollar-quoted bodies, or parenthesized subqueries are handled safely.
pub fn plan_execution(editor: &SqlEditorState, scope: RunScope) -> ExecutionPlan {
    let statements = match scope {
        RunScope::Selection => {
            let Some(selected) = editor.selected_text() else {
                return ExecutionPlan::Empty;
            };
            let base_offset = editor.selection_range().start;
            spans_to_planned(executable_statements(&selected), &selected, base_offset)
        }
        RunScope::AtCursor => {
            let full_sql = editor.text();
            let Some(span) = statement_at_offset(&full_sql, editor.cursor_byte()) else {
                return ExecutionPlan::Empty;
            };
            spans_to_planned(vec![span], &full_sql, 0)
        }
        RunScope::All => {
            let full_sql = editor.text();
            spans_to_planned(executable_statements(&full_sql), &full_sql, 0)
        }
    };

    if statements.is_empty() {
        return ExecutionPlan::Empty;
    }

    let unsafe_indices: Vec<usize> = statements
        .iter()
        .enumerate()
        .filter(|(_, stmt)| stmt.is_unsafe_dml)
        .map(|(idx, _)| idx)
        .collect();

    if unsafe_indices.is_empty() {
        ExecutionPlan::Ready(statements)
    } else {
        ExecutionPlan::NeedsUnsafeDmlConfirmation {
            statements,
            unsafe_indices,
        }
    }
}

fn spans_to_planned(
    spans: Vec<StatementSpan>,
    source: &str,
    base_offset: usize,
) -> Vec<PlannedStatement> {
    spans
        .into_iter()
        .filter_map(|span| {
            let trimmed = span.trimmed_text(source);
            if trimmed.is_empty() {
                return None;
            }
            Some((span, trimmed.to_string()))
        })
        .enumerate()
        .map(|(index, (span, sql))| PlannedStatement {
            index,
            sql,
            start_byte: base_offset + span.start_byte,
            end_byte: base_offset + span.end_byte,
            is_unsafe_dml: span.is_unsafe_dml(),
        })
        .collect()
}

/// Lifecycle status of a single statement's result tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResultTabStatus {
    Pending,
    Running,
    Streaming,
    Finished,
    Cancelled,
    Error,
}

impl ResultTabStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Streaming => "Streaming",
            Self::Finished => "Done",
            Self::Cancelled => "Cancelled",
            Self::Error => "Error",
        }
    }
}

/// State for one statement's result tab inside an editor tab.
#[derive(Debug)]
pub struct QueryResultTab {
    pub id: u64,
    pub statement_index: usize,
    pub title: String,
    pub sql: String,
    pub session: SessionCore,
    pub table: ResultTable,
    pub affected_rows: Option<u64>,
    pub status: ResultTabStatus,
    pub elapsed_ms: Option<f64>,
    pub error: Option<String>,
    /// Parameter values to record in Query History; `Some` only when the
    /// connection's "save parameter values" toggle was on for this run.
    pub history_params: Option<HistoryParamValues>,
}

impl QueryResultTab {
    /// Create a new result tab in the `Running` state, advancing its `Q1` [`SessionCore`]
    /// through `OpenTab(AutoCommit)` -> `ExecuteQuery`.
    pub fn new(id: u64, statement_index: usize, sql: String) -> Self {
        let (opened, _) = step_session(
            &SessionCore::closed(),
            SessionInput::OpenTab(SessionMode::AutoCommit),
        );
        let (running, _) = step_session(&opened, SessionInput::ExecuteQuery);

        Self {
            id,
            statement_index,
            title: format!("Result {}", statement_index + 1),
            sql,
            session: running,
            table: ResultTable::new(),
            affected_rows: None,
            status: ResultTabStatus::Running,
            elapsed_ms: None,
            error: None,
            history_params: None,
        }
    }

    /// Active [`QueryId`] tracked by this result tab's `SessionCore`.
    pub fn active_qid(&self) -> QueryId {
        match self.session.session {
            SessionState::Executing { qid } => qid,
            SessionState::StreamingReadOnly(st) => st.qid,
            SessionState::InTransaction { active: Some(t) } => t.qid,
            SessionState::Cancelling(c) => c.qid,
            SessionState::Idle
            | SessionState::InTransaction { active: None }
            | SessionState::Disconnected => self.session.grid.qid,
        }
    }

    /// Apply column metadata received at the start of a result stream.
    pub fn apply_schema(&mut self, columns: Vec<ColumnMeta>) {
        self.table.set_schema(columns);
        if self.status == ResultTabStatus::Pending {
            self.status = ResultTabStatus::Running;
        }
    }

    /// Apply a streamed [`ResultPage`] and advance the `Q1` [`SessionCore`].
    pub fn apply_page(&mut self, page: ResultPage, eof: bool, elapsed_ms: Option<f64>) {
        let count = page.row_count;
        self.table.push_page(page);

        // If a subsequent page arrives while a portal is idle between fetches,
        // step `RequestFetchNext` so `Q1` accepts the page cleanly.
        if matches!(
            self.session.session,
            SessionState::StreamingReadOnly(st) if !st.fetch_in_flight
        ) {
            let (next, _) = step_session(&self.session, SessionInput::RequestFetchNext);
            self.session = next;
        }

        let qid = self.active_qid();
        let (next, _) = step_session(&self.session, SessionInput::ReceivePage { qid, count, eof });
        self.session = next;

        if let Some(ms) = elapsed_ms {
            self.elapsed_ms = Some(ms);
        }
        self.status = if eof {
            ResultTabStatus::Finished
        } else {
            ResultTabStatus::Streaming
        };
    }

    /// Apply DML completion (`affected_rows`) and settle the `Q1` session.
    pub fn apply_affected_rows(&mut self, affected_rows: u64, elapsed_ms: Option<f64>) {
        self.affected_rows = Some(affected_rows);
        if let Some(ms) = elapsed_ms {
            self.elapsed_ms = Some(ms);
        }
        let qid = self.active_qid();
        if !matches!(self.session.session, SessionState::Idle) {
            let (next, _) = step_session(
                &self.session,
                SessionInput::ReceivePage {
                    qid,
                    count: 0,
                    eof: true,
                },
            );
            self.session = next;
        }
        self.status = ResultTabStatus::Finished;
    }

    /// Apply a query error and settle the `Q1` session.
    pub fn apply_error(&mut self, error: String) {
        let qid = self.active_qid();
        let (next, _) = step_session(&self.session, SessionInput::ReceiveError(qid));
        self.session = next;
        self.error = Some(error);
        self.status = ResultTabStatus::Error;
    }

    /// Apply query cancellation and settle the `Q1` session.
    pub fn apply_cancelled(&mut self) {
        let qid = self.active_qid();
        let (next, _) = step_session(&self.session, SessionInput::ReceiveCancelled(qid));
        self.session = next;
        self.status = ResultTabStatus::Cancelled;
    }

    /// Compact summary label for result tab pills (e.g. `42 rows`, `3 affected`, `Error`).
    pub fn summary_badge(&self) -> String {
        match self.status {
            ResultTabStatus::Pending => "Pending".into(),
            ResultTabStatus::Running => "Running…".into(),
            ResultTabStatus::Streaming => format!("{} rows…", self.table.row_count()),
            ResultTabStatus::Cancelled => "Cancelled".into(),
            ResultTabStatus::Error => "Error".into(),
            ResultTabStatus::Finished => {
                if self.table.col_count() > 0 || self.table.row_count() > 0 {
                    format!("{} rows", self.table.row_count())
                } else if let Some(n) = self.affected_rows {
                    format!("{n} affected")
                } else {
                    "OK".into()
                }
            }
        }
    }
}

/// Modal state displayed when `B2` detects one or more `UPDATE`/`DELETE` statements
/// without a top-level `WHERE` clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafeDmlDialog {
    pub statements: Vec<PlannedStatement>,
    pub unsafe_indices: Vec<usize>,
    /// `:name` bindings carried through confirmation (empty without params).
    pub params: Vec<NamedParam>,
    /// Query History parameter values (see [`QueryResultTab::history_params`]).
    pub history_params: Option<HistoryParamValues>,
}

impl UnsafeDmlDialog {
    /// Return references to all flagged unsafe DML statements in execution order.
    pub fn flagged_statements(&self) -> Vec<&PlannedStatement> {
        self.unsafe_indices
            .iter()
            .filter_map(|&idx| self.statements.get(idx))
            .collect()
    }
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

/// Mouse-first GPUI modal dialog for confirming unsafe `UPDATE`/`DELETE` statements
/// without a top-level `WHERE` clause (`B2` guard).
pub fn render_unsafe_dml_dialog(
    dialog: &UnsafeDmlDialog,
    tokens: &ThemeTokens,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let flagged = dialog.flagged_statements();
    let count = flagged.len();
    let subtitle = if count == 1 {
        "1 statement modifies or deletes rows without a top-level WHERE clause. This will affect every row in the target table."
            .to_string()
    } else {
        format!(
            "{count} statements modify or delete rows without a top-level WHERE clause. Each will affect every row in its target table."
        )
    };

    let mut sql_list = div()
        .id("unsafe-dml-sql-list")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_xs))
        .max_h(px(220.0))
        .overflow_y_scroll();

    for stmt in flagged {
        sql_list = sql_list.child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .p(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_input)
                .border_1()
                .border_color(tokens.border_subtle)
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.warning)
                        .child(format!("Statement #{}", stmt.index + 1)),
                )
                .child(
                    div()
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(tokens.text_sm))
                        .text_color(tokens.text_primary)
                        .child(SharedString::from(stmt.sql.clone())),
                ),
        );
    }

    div()
        .id("unsafe-dml-modal-backdrop")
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
                .id("unsafe-dml-modal-card")
                .flex()
                .flex_col()
                .gap(px(tokens.spacing_md))
                .w(px(520.0))
                .p(px(tokens.spacing_lg))
                .rounded(px(tokens.radius_md))
                .bg(tokens.bg_surface_elevated)
                .border_1()
                .border_color(with_alpha(tokens.danger, 0.55))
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
                                .bg(with_alpha(tokens.danger, 0.16))
                                .border_1()
                                .border_color(with_alpha(tokens.danger, 0.40))
                                .font_family(tokens.font_mono.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.danger)
                                .child("NO WHERE"),
                        )
                        .child(
                            div()
                                .font_family(tokens.font_sans.clone())
                                .text_size(px(tokens.text_md))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child("Confirm Unsafe Write Statement"),
                        ),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_sm))
                        .text_color(tokens.text_secondary)
                        .child(subtitle),
                )
                .child(sql_list)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(tokens.spacing_sm))
                        .child(
                            button_base(
                                "btn-unsafe-dml-cancel",
                                "Cancel",
                                ButtonVariant::Secondary,
                                tokens,
                            )
                            .on_click(move |_ev, window, cx| on_cancel(window, cx)),
                        )
                        .child(
                            button_base(
                                "btn-unsafe-dml-confirm",
                                "Run Anyway",
                                ButtonVariant::Danger,
                                tokens,
                            )
                            .on_click(move |_ev, window, cx| on_confirm(window, cx)),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ui_kit::theme;

    use super::*;

    #[test]
    fn plan_execution_supports_at_cursor_selection_and_all_scopes() {
        let sql = "SELECT 1;\nSELECT 2;\nSELECT 3;";
        let mut editor = SqlEditorState::new_headless(sql);

        // AtCursor on second statement.
        let pos_second = sql.find("SELECT 2").unwrap() + 3;
        editor.set_cursor_byte(pos_second, false);
        match plan_execution(&editor, RunScope::AtCursor) {
            ExecutionPlan::Ready(stmts) => {
                assert_eq!(stmts.len(), 1);
                assert_eq!(stmts[0].sql, "SELECT 2");
                assert!(!stmts[0].is_unsafe_dml);
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // Selection with empty selection returns Empty.
        assert_eq!(plan_execution(&editor, RunScope::Selection), ExecutionPlan::Empty);

        // Selection spanning first two statements produces 2 separate statements.
        let sel_start = 0;
        let sel_end = sql.find("SELECT 3").unwrap();
        editor.set_cursor_byte(sel_start, false);
        editor.set_cursor_byte(sel_end, true);
        match plan_execution(&editor, RunScope::Selection) {
            ExecutionPlan::Ready(stmts) => {
                assert_eq!(stmts.len(), 2);
                assert_eq!(stmts[0].sql, "SELECT 1");
                assert_eq!(stmts[1].sql, "SELECT 2");
            }
            other => panic!("expected Ready with 2 statements, got {other:?}"),
        }

        // All produces 3 separate statements -> 3 separate result tabs.
        match plan_execution(&editor, RunScope::All) {
            ExecutionPlan::Ready(stmts) => {
                assert_eq!(stmts.len(), 3);
                assert_eq!(stmts[0].index, 0);
                assert_eq!(stmts[1].index, 1);
                assert_eq!(stmts[2].index, 2);
                assert_eq!(stmts[2].sql, "SELECT 3");
            }
            other => panic!("expected Ready with 3 statements, got {other:?}"),
        }
    }

    #[test]
    fn b2_unsafe_dml_guard_flags_missing_top_level_where_and_ignores_fake_where() {
        let unsafe_cases = [
            "DELETE FROM users",
            "UPDATE users SET active = false",
            "DELETE FROM users -- WHERE id = 1",
            "DELETE FROM users /* WHERE id = 1 */",
            "UPDATE users SET bio = 'WHERE id = 1'",
            "UPDATE users SET bio = $$ WHERE id = 1 $$",
            "UPDATE users SET role_id = (SELECT id FROM roles WHERE name = 'guest')",
        ];

        for sql in unsafe_cases {
            let editor = SqlEditorState::new_headless(sql);
            match plan_execution(&editor, RunScope::All) {
                ExecutionPlan::NeedsUnsafeDmlConfirmation {
                    statements,
                    unsafe_indices,
                } => {
                    assert_eq!(statements.len(), 1, "case: {sql}");
                    assert_eq!(unsafe_indices, vec![0], "case: {sql}");
                    assert!(statements[0].is_unsafe_dml, "case: {sql}");
                }
                other => panic!("expected NeedsUnsafeDmlConfirmation for `{sql}`, got {other:?}"),
            }
        }

        let safe_cases = [
            "DELETE FROM users WHERE id = 42",
            "UPDATE users SET active = false WHERE id = 42",
            "SELECT * FROM users",
            "INSERT INTO users (name) VALUES ('ada')",
        ];

        for sql in safe_cases {
            let editor = SqlEditorState::new_headless(sql);
            match plan_execution(&editor, RunScope::All) {
                ExecutionPlan::Ready(statements) => {
                    assert_eq!(statements.len(), 1, "case: {sql}");
                    assert!(!statements[0].is_unsafe_dml, "case: {sql}");
                }
                other => panic!("expected Ready for `{sql}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn multi_statement_batch_flags_exact_unsafe_indices_and_renders_dialog() {
        let sql = "SELECT 1; DELETE FROM temp_rows; UPDATE users SET a = 1 WHERE id = 1; UPDATE logs SET archived = true";
        let editor = SqlEditorState::new_headless(sql);

        let plan = plan_execution(&editor, RunScope::All);
        let ExecutionPlan::NeedsUnsafeDmlConfirmation {
            statements,
            unsafe_indices,
        } = plan
        else {
            panic!("expected NeedsUnsafeDmlConfirmation");
        };

        assert_eq!(statements.len(), 4);
        assert_eq!(unsafe_indices, vec![1, 3]);

        let dialog = UnsafeDmlDialog {
            statements,
            unsafe_indices,
            params: Vec::new(),
            history_params: None,
        };
        assert_eq!(dialog.flagged_statements().len(), 2);
        assert_eq!(dialog.flagged_statements()[0].sql, "DELETE FROM temp_rows");
        assert_eq!(
            dialog.flagged_statements()[1].sql,
            "UPDATE logs SET archived = true"
        );

        // Headless GPUI modal construction works cleanly.
        let tokens = theme();
        let _modal = render_unsafe_dml_dialog(&dialog, &tokens, |_, _| {}, |_, _| {});
    }
}
