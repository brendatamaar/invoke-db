//! Pure EXPLAIN viewer state: request building, result consumption,
//! expand/collapse, selection and display formatting. No GPUI.

use std::collections::BTreeSet;

use db_core::driver::{DbEngine, TextQueryOptions, TextResult};
use db_core::explain::{
    ExplainMode, ExplainRequest, MISESTIMATE_FLAG_FACTOR, PlanFormat, PlanMetrics, QueryPlan,
    WeightBasis, build_explain, misestimate_factor, parse_plan, raw_plan_text, supports_analyze,
};

use crate::runtime::{RuntimeCommand, RuntimeEvent};

/// Mouse actions emitted by [`super::render_explain_view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainViewAction {
    /// Switch Estimate / Analyze (never runs anything by itself).
    SetMode(ExplainMode),
    /// Run EXPLAIN for the editor's current statement.
    Run,
    /// Expand / collapse a node's children.
    ToggleNode(usize),
    /// Show a node in the detail panel.
    SelectNode(usize),
    /// Plan tree ⇄ raw server output.
    ToggleRaw,
    ExpandAll,
    CollapseAll,
    Close,
}

/// What the host must do after [`ExplainViewState::apply_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainActionOutcome {
    /// Purely local change; just re-render.
    None,
    /// Call [`ExplainViewState::begin_command`] with the editor's statement
    /// (or [`ExplainViewState::rerun_command`]) and send the command.
    RunRequested,
    /// Close the panel.
    CloseRequested,
}

/// `RunToolQuery` payload (`sql` + `opts`) for one EXPLAIN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolQueryPayload {
    pub sql: String,
    pub opts: TextQueryOptions,
}

/// Turns the editor's statement + engine + mode into the tool query to send.
/// The `Err` is a user-facing refusal message (multiple statements, DDL under
/// Analyze, SQLite Analyze, unbound parameters, …).
pub fn explain_tool_query(
    engine: DbEngine,
    mode: ExplainMode,
    statement: &str,
) -> Result<(ToolQueryPayload, ExplainRequest), String> {
    let request = build_explain(engine, mode, statement).map_err(|e| e.to_string())?;
    let payload = ToolQueryPayload {
        sql: request.sql.clone(),
        opts: request.query_options(),
    };
    Ok((payload, request))
}

/// An EXPLAIN in flight.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingExplain {
    pub request_id: u64,
    pub profile_id: Option<String>,
    pub request: ExplainRequest,
}

/// EXPLAIN viewer state for one editor tab / profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainViewState {
    pub engine: DbEngine,
    /// Mode for the next run.
    pub mode: ExplainMode,
    /// Statement of the plan shown (or in flight).
    pub statement: Option<String>,
    pub plan: Option<QueryPlan>,
    pub metrics: PlanMetrics,
    /// Mode / format the displayed plan was produced with.
    pub plan_mode: Option<ExplainMode>,
    pub plan_format: Option<PlanFormat>,
    pub raw: Option<String>,
    pub collapsed: BTreeSet<usize>,
    pub selected: Option<usize>,
    pub show_raw: bool,
    pub pending: Option<PendingExplain>,
    pub error: Option<String>,
    /// Caveats from the request (sequences, MyISAM, …).
    pub warnings: Vec<String>,
    /// Round-trip time of the last tool query.
    pub elapsed_ms: Option<f64>,
}

impl ExplainViewState {
    pub fn new(engine: DbEngine) -> Self {
        Self {
            engine,
            mode: ExplainMode::Estimate,
            statement: None,
            plan: None,
            metrics: PlanMetrics::default(),
            plan_mode: None,
            plan_format: None,
            raw: None,
            collapsed: BTreeSet::new(),
            selected: None,
            show_raw: false,
            pending: None,
            error: None,
            warnings: Vec::new(),
            elapsed_ms: None,
        }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn analyze_available(&self) -> bool {
        supports_analyze(self.engine)
    }

    /// Switches engine (profile change); clears the shown plan.
    pub fn set_engine(&mut self, engine: DbEngine) {
        if self.engine != engine {
            *self = Self {
                mode: if supports_analyze(engine) {
                    self.mode
                } else {
                    ExplainMode::Estimate
                },
                ..Self::new(engine)
            };
        }
    }

    /// Validates `statement`, marks the request in flight and returns the
    /// payload. On refusal the message is stored in `error` and returned.
    pub fn begin(&mut self, statement: &str, request_id: u64) -> Result<ToolQueryPayload, String> {
        self.begin_inner(statement, request_id, None)
    }

    /// Like [`Self::begin`] but returns the ready `RuntimeCommand::RunToolQuery`.
    pub fn begin_command(
        &mut self,
        statement: &str,
        request_id: u64,
        profile_id: &str,
    ) -> Result<RuntimeCommand, String> {
        let payload = self.begin_inner(statement, request_id, Some(profile_id.to_string()))?;
        Ok(RuntimeCommand::RunToolQuery {
            request_id,
            profile_id: profile_id.to_string(),
            sql: payload.sql,
            opts: payload.opts,
        })
    }

    /// Re-runs the last statement in the current mode (`None` if nothing was
    /// explained yet).
    pub fn rerun_command(
        &mut self,
        request_id: u64,
        profile_id: &str,
    ) -> Option<Result<RuntimeCommand, String>> {
        let stmt = self.statement.clone()?;
        Some(self.begin_command(&stmt, request_id, profile_id))
    }

    fn begin_inner(
        &mut self,
        statement: &str,
        request_id: u64,
        profile_id: Option<String>,
    ) -> Result<ToolQueryPayload, String> {
        match explain_tool_query(self.engine, self.mode, statement) {
            Ok((payload, request)) => {
                self.statement = Some(statement.to_string());
                self.error = None;
                self.warnings = request.warnings.clone();
                self.pending = Some(PendingExplain {
                    request_id,
                    profile_id,
                    request,
                });
                Ok(payload)
            }
            Err(msg) => {
                self.error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Consumes a `ToolQueryResult`. Returns `false` (and changes nothing)
    /// for a stale / foreign `request_id`.
    pub fn apply_tool_result(
        &mut self,
        request_id: u64,
        result: Result<TextResult, String>,
        elapsed_ms: f64,
    ) -> bool {
        let Some(pending) = self.pending.as_ref().filter(|p| p.request_id == request_id) else {
            return false;
        };
        let request = pending.request.clone();
        self.pending = None;
        self.elapsed_ms = Some(elapsed_ms);
        match result {
            Err(e) => {
                self.error = Some(e);
            }
            Ok(text) => {
                let raw = raw_plan_text(request.format, &text);
                match parse_plan(request.format, &text) {
                    Ok(plan) => {
                        self.metrics = plan.metrics();
                        self.selected = self.metrics.hottest.or(plan.roots.first().copied());
                        self.collapsed.clear();
                        self.plan = Some(plan);
                        self.error = None;
                        self.show_raw = false;
                    }
                    Err(e) => {
                        // Keep the raw output visible so nothing is lost.
                        self.plan = None;
                        self.metrics = PlanMetrics::default();
                        self.selected = None;
                        self.error = Some(format!("Could not parse the plan: {e}"));
                        self.show_raw = true;
                    }
                }
                self.raw = Some(raw);
                self.plan_mode = Some(request.mode);
                self.plan_format = Some(request.format);
            }
        }
        true
    }

    /// Convenience: feeds a [`RuntimeEvent`]; only a matching
    /// `ToolQueryResult` is consumed.
    pub fn apply_runtime_event(&mut self, event: &RuntimeEvent) -> bool {
        match event {
            RuntimeEvent::ToolQueryResult {
                request_id,
                profile_id,
                result,
                elapsed_ms,
            } => {
                let ours = self.pending.as_ref().is_some_and(|p| {
                    p.request_id == *request_id
                        && p.profile_id.as_ref().is_none_or(|id| id == profile_id)
                });
                ours && self.apply_tool_result(*request_id, result.clone(), *elapsed_ms)
            }
            _ => false,
        }
    }

    pub fn apply_action(&mut self, action: ExplainViewAction) -> ExplainActionOutcome {
        match action {
            ExplainViewAction::SetMode(mode) => {
                if mode == ExplainMode::Analyze && !self.analyze_available() {
                    self.error = Some(format!(
                        "{} has no EXPLAIN ANALYZE; use Estimate",
                        db_core::explain::engine_label(self.engine)
                    ));
                } else {
                    self.mode = mode;
                }
                ExplainActionOutcome::None
            }
            ExplainViewAction::Run => {
                if self.is_loading() {
                    ExplainActionOutcome::None
                } else {
                    ExplainActionOutcome::RunRequested
                }
            }
            ExplainViewAction::ToggleNode(id) => {
                let has_children = self
                    .plan
                    .as_ref()
                    .and_then(|p| p.node(id))
                    .is_some_and(|n| !n.children.is_empty());
                if has_children && !self.collapsed.remove(&id) {
                    self.collapsed.insert(id);
                    // Keep the selection visible.
                    if let (Some(sel), Some(plan)) = (self.selected, self.plan.as_ref())
                        && is_descendant(plan, sel, id)
                    {
                        self.selected = Some(id);
                    }
                }
                ExplainActionOutcome::None
            }
            ExplainViewAction::SelectNode(id) => {
                if self.plan.as_ref().is_some_and(|p| id < p.nodes.len()) {
                    self.selected = Some(id);
                }
                ExplainActionOutcome::None
            }
            ExplainViewAction::ToggleRaw => {
                if self.raw.is_some() {
                    self.show_raw = !self.show_raw;
                }
                ExplainActionOutcome::None
            }
            ExplainViewAction::ExpandAll => {
                self.collapsed.clear();
                ExplainActionOutcome::None
            }
            ExplainViewAction::CollapseAll => {
                if let Some(plan) = &self.plan {
                    self.collapsed = plan
                        .nodes
                        .iter()
                        .filter(|n| !n.children.is_empty() && n.parent.is_some())
                        .map(|n| n.id)
                        .collect();
                    if let Some(sel) = self.selected
                        && !self.visible_nodes().contains(&sel)
                    {
                        self.selected = plan.roots.first().copied();
                    }
                }
                ExplainActionOutcome::None
            }
            ExplainViewAction::Close => ExplainActionOutcome::CloseRequested,
        }
    }

    /// Node ids in display order honouring collapsed nodes.
    pub fn visible_nodes(&self) -> Vec<usize> {
        self.plan
            .as_ref()
            .map(|p| p.visible(|id| self.collapsed.contains(&id)))
            .unwrap_or_default()
    }

    /// Display rows for the visible nodes.
    pub fn rows(&self) -> Vec<PlanRowView> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        self.visible_nodes()
            .into_iter()
            .map(|id| plan_row_view(plan, &self.metrics, id, self.collapsed.contains(&id)))
            .collect()
    }
}

fn is_descendant(plan: &QueryPlan, node: usize, ancestor: usize) -> bool {
    let mut cur = plan.node(node).and_then(|n| n.parent);
    while let Some(p) = cur {
        if p == ancestor {
            return true;
        }
        cur = plan.node(p).and_then(|n| n.parent);
    }
    false
}

/// Heat level of a node's exclusive share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heat {
    Cool,
    Warm,
    Hot,
}

/// Pre-formatted tree row.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRowView {
    pub id: usize,
    pub depth: usize,
    pub has_children: bool,
    pub collapsed: bool,
    pub operation: String,
    /// `on rel alias using idx`.
    pub target: Option<String>,
    pub cost: Option<String>,
    pub est_rows: Option<String>,
    pub actual_rows: Option<String>,
    pub loops: Option<String>,
    /// Exclusive time (ANALYZE) or exclusive cost.
    pub self_weight: Option<String>,
    /// `[0, 1]` share for the bar.
    pub weight: f64,
    pub heat: Heat,
    pub is_hottest: bool,
    /// `×12 under` / `×50 over` when flagged.
    pub misestimate: Option<String>,
    pub never_executed: bool,
}

pub fn plan_row_view(
    plan: &QueryPlan,
    metrics: &PlanMetrics,
    id: usize,
    collapsed: bool,
) -> PlanRowView {
    let n = &plan.nodes[id];
    let m = metrics.nodes.get(id).copied().unwrap_or_default();
    let mut target = String::new();
    if let Some(rel) = &n.relation {
        target.push_str("on ");
        target.push_str(rel);
        if let Some(a) = &n.alias {
            target.push(' ');
            target.push_str(a);
        }
    }
    if let Some(idx) = &n.index {
        if !target.is_empty() {
            target.push(' ');
        }
        target.push_str("using ");
        target.push_str(idx);
    }
    let is_hottest = metrics.hottest == Some(id);
    let heat = if is_hottest || m.weight >= 0.5 {
        Heat::Hot
    } else if m.weight >= 0.2 {
        Heat::Warm
    } else {
        Heat::Cool
    };
    let self_weight = match metrics.basis {
        WeightBasis::Time => m.exclusive_ms.map(fmt_ms),
        WeightBasis::Cost => m.exclusive_cost.map(fmt_cost),
        WeightBasis::None => None,
    };
    PlanRowView {
        id,
        depth: n.depth,
        has_children: !n.children.is_empty(),
        collapsed,
        operation: n.operation.clone(),
        target: (!target.is_empty()).then_some(target),
        cost: n.total_cost.map(|t| match n.startup_cost {
            Some(s) => format!("{}..{}", fmt_cost(s), fmt_cost(t)),
            None => fmt_cost(t),
        }),
        est_rows: n.est_rows.map(fmt_rows),
        actual_rows: if n.never_executed {
            Some("never".into())
        } else {
            n.actual_rows.map(fmt_rows)
        },
        loops: n.loops.map(fmt_rows),
        self_weight,
        weight: m.weight,
        heat,
        is_hottest,
        misestimate: m.row_ratio.and_then(misestimate_label),
        never_executed: n.never_executed,
    }
}

/// `×12 under` / `×50 over` when the factor reaches
/// [`MISESTIMATE_FLAG_FACTOR`].
pub fn misestimate_label(ratio: f64) -> Option<String> {
    let f = misestimate_factor(ratio);
    (f >= MISESTIMATE_FLAG_FACTOR).then(|| {
        let dir = if ratio > 1.0 { "under" } else { "over" };
        format!("×{} {dir}", fmt_rows(f))
    })
}

/// `0.059 ms`, `12.3 ms`, `1.90 s`.
pub fn fmt_ms(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 100.0 {
        format!("{ms:.0} ms")
    } else if ms >= 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.3} ms")
    }
}

/// `0.75`, `1,234`, `1.2M`.
pub fn fmt_cost(c: f64) -> String {
    if c >= 1_000_000.0 {
        format!("{:.1}M", c / 1_000_000.0)
    } else if c >= 10_000.0 {
        format!("{:.0}k", c / 1000.0)
    } else if c >= 100.0 {
        group_thousands(c.round() as u64)
    } else {
        format!("{c:.2}")
    }
}

/// Integers verbatim (`1,234`), fractions with ≤2 decimals, big values
/// abbreviated (`3.4M`).
pub fn fmt_rows(r: f64) -> String {
    if r >= 10_000_000.0 {
        format!("{:.1}M", r / 1_000_000.0)
    } else if r.fract() == 0.0 || r >= 100.0 {
        group_thousands(r.round() as u64)
    } else {
        let s = format!("{r:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn group_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Key / value lines for the detail panel of node `id`.
pub fn node_detail_fields(
    plan: &QueryPlan,
    metrics: &PlanMetrics,
    id: usize,
) -> Vec<(String, String)> {
    let Some(n) = plan.node(id) else {
        return Vec::new();
    };
    let m = metrics.nodes.get(id).copied().unwrap_or_default();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            out.push((k.to_string(), v));
        }
    };
    push("Operation", Some(n.operation.clone()));
    push("Relation", n.relation.clone());
    push("Alias", n.alias.clone());
    push("Index", n.index.clone());
    push("Startup cost", n.startup_cost.map(fmt_cost));
    push("Total cost", n.total_cost.map(fmt_cost));
    push("Estimated rows", n.est_rows.map(fmt_rows));
    if n.never_executed {
        push("Actual", Some("never executed".into()));
    }
    push(
        "Actual rows",
        n.actual_rows.filter(|_| !n.never_executed).map(fmt_rows),
    );
    push("Loops", n.loops.map(fmt_rows));
    push(
        "Actual time / loop",
        match (n.actual_startup_ms, n.actual_total_ms) {
            (Some(s), Some(t)) => Some(format!("{} → {}", fmt_ms(s), fmt_ms(t))),
            (None, Some(t)) => Some(fmt_ms(t)),
            _ => None,
        },
    );
    push("Inclusive time", m.inclusive_ms.map(fmt_ms));
    push("Exclusive time", m.exclusive_ms.map(fmt_ms));
    if metrics.basis == WeightBasis::Cost {
        push("Exclusive cost", m.exclusive_cost.map(fmt_cost));
    }
    if metrics.basis != WeightBasis::None {
        push("Share of plan", Some(format!("{:.1}%", m.weight * 100.0)));
    }
    push(
        "Row estimate",
        m.row_ratio.map(|r| {
            let f = misestimate_factor(r);
            if f < 1.05 {
                "accurate".to_string()
            } else {
                format!(
                    "×{} {}",
                    fmt_rows((f * 10.0).round() / 10.0),
                    if r > 1.0 {
                        "underestimated"
                    } else {
                        "overestimated"
                    }
                )
            }
        }),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG_PLAN: &str = r#"[{"Plan": {"Node Type": "Nested Loop", "Join Type": "Inner",
      "Startup Cost": 0.3, "Total Cost": 10, "Plan Rows": 1,
      "Actual Startup Time": 0.1, "Actual Total Time": 5.0, "Actual Rows": 100, "Actual Loops": 1,
      "Plans": [
        {"Node Type": "Seq Scan", "Relation Name": "explain_a", "Alias": "a", "Total Cost": 1, "Plan Rows": 10,
         "Actual Total Time": 1.0, "Actual Rows": 10, "Actual Loops": 1, "Filter": "(x > 1)"},
        {"Node Type": "Index Scan", "Relation Name": "explain_b", "Index Name": "explain_b_pk",
         "Total Cost": 0.3, "Plan Rows": 1, "Actual Total Time": 0.3, "Actual Rows": 10, "Actual Loops": 10,
         "Plans": [{"Node Type": "Result", "Total Cost": 0.01, "Plan Rows": 1,
           "Actual Total Time": 0.001, "Actual Rows": 1, "Actual Loops": 10}]}
      ]}, "Planning Time": 0.2, "Execution Time": 5.1}]"#;

    fn pg_result() -> TextResult {
        TextResult {
            columns: vec!["QUERY PLAN".into()],
            rows: vec![vec![Some(PG_PLAN.into())]],
        }
    }

    #[test]
    fn begin_builds_payload_and_command() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.apply_action(ExplainViewAction::SetMode(ExplainMode::Analyze));
        let p = s.begin("DELETE FROM explain_t WHERE id = 1;", 7).unwrap();
        assert_eq!(
            p.sql,
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) DELETE FROM explain_t WHERE id = 1"
        );
        assert!(p.opts.rollback_after);
        assert!(s.is_loading());

        let mut s = ExplainViewState::new(DbEngine::MySql);
        let cmd = s.begin_command("SELECT 1", 9, "prof-1").unwrap();
        match cmd {
            RuntimeCommand::RunToolQuery {
                request_id,
                profile_id,
                sql,
                opts,
            } => {
                assert_eq!(request_id, 9);
                assert_eq!(profile_id, "prof-1");
                assert_eq!(sql, "EXPLAIN FORMAT=JSON SELECT 1");
                assert!(!opts.rollback_after);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn refusals_set_error_without_pending() {
        let mut s = ExplainViewState::new(DbEngine::MySql);
        s.mode = ExplainMode::Analyze;
        let err = s.begin("DROP TABLE explain_t", 1).unwrap_err();
        assert!(err.contains("implicit COMMIT"), "{err}");
        assert_eq!(s.error.as_deref(), Some(err.as_str()));
        assert!(!s.is_loading());
        assert!(s.begin("SELECT 1; SELECT 2", 2).is_err());
    }

    #[test]
    fn sqlite_cannot_switch_to_analyze() {
        let mut s = ExplainViewState::new(DbEngine::Sqlite);
        assert!(!s.analyze_available());
        s.apply_action(ExplainViewAction::SetMode(ExplainMode::Analyze));
        assert_eq!(s.mode, ExplainMode::Estimate);
        assert!(s.error.is_some());
    }

    #[test]
    fn consumes_result_ignoring_stale_ids() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.mode = ExplainMode::Analyze;
        s.begin("SELECT * FROM explain_a", 3).unwrap();
        assert!(!s.apply_tool_result(2, Ok(pg_result()), 1.0));
        assert!(s.is_loading());
        assert!(s.apply_tool_result(3, Ok(pg_result()), 12.5));
        assert!(!s.is_loading());
        let plan = s.plan.as_ref().unwrap();
        assert_eq!(plan.nodes.len(), 4);
        assert_eq!(s.plan_mode, Some(ExplainMode::Analyze));
        assert_eq!(s.elapsed_ms, Some(12.5));
        // Hottest = index scan (3 ms incl - 0.01 child) is selected.
        assert_eq!(s.metrics.hottest, Some(2));
        assert_eq!(s.selected, Some(2));
        assert!(s.raw.as_deref().unwrap().contains("Nested Loop"));

        let rows = s.rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].target.as_deref(), Some("on explain_a a"));
        assert_eq!(
            rows[2].target.as_deref(),
            Some("on explain_b using explain_b_pk")
        );
        assert_eq!(rows[2].heat, Heat::Hot);
        assert!(rows[2].is_hottest);
        assert_eq!(rows[2].misestimate.as_deref(), Some("×10 under"));
        assert_eq!(rows[0].misestimate.as_deref(), Some("×100 under"));
        assert_eq!(rows[0].cost.as_deref(), Some("0.30..10.00"));
        assert_eq!(rows[2].loops.as_deref(), Some("10"));
        assert_eq!(rows[1].misestimate, None);
    }

    #[test]
    fn runtime_event_and_errors() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.begin_command("SELECT 1", 5, "p").unwrap();
        let foreign = RuntimeEvent::ToolQueryResult {
            request_id: 5,
            profile_id: "other".into(),
            result: Ok(pg_result()),
            elapsed_ms: 1.0,
        };
        assert!(!s.apply_runtime_event(&foreign));
        let ev = RuntimeEvent::ToolQueryResult {
            request_id: 5,
            profile_id: "p".into(),
            result: Err("syntax error".into()),
            elapsed_ms: 1.0,
        };
        assert!(s.apply_runtime_event(&ev));
        assert_eq!(s.error.as_deref(), Some("syntax error"));
        assert!(!s.is_loading());

        // Unparseable output keeps the raw text and switches to raw view.
        s.begin("SELECT 1", 6).unwrap();
        let bad = TextResult {
            columns: vec!["QUERY PLAN".into()],
            rows: vec![vec![Some("Seq Scan on t".into())]],
        };
        assert!(s.apply_tool_result(6, Ok(bad), 1.0));
        assert!(s.plan.is_none());
        assert!(s.show_raw);
        assert_eq!(s.raw.as_deref(), Some("Seq Scan on t"));
        assert!(s.error.as_deref().unwrap().starts_with("Could not parse"));
    }

    #[test]
    fn expand_collapse_select_and_raw_toggle() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.begin("SELECT 1", 1).unwrap();
        s.apply_tool_result(1, Ok(pg_result()), 1.0);
        assert_eq!(s.visible_nodes(), vec![0, 1, 2, 3]);
        // Collapsing the parent of the selected node moves selection up.
        s.apply_action(ExplainViewAction::SelectNode(3));
        s.apply_action(ExplainViewAction::ToggleNode(2));
        assert_eq!(s.visible_nodes(), vec![0, 1, 2]);
        assert_eq!(s.selected, Some(2));
        assert!(s.rows()[2].collapsed);
        // Leaf toggle is a no-op.
        s.apply_action(ExplainViewAction::ToggleNode(1));
        assert_eq!(s.visible_nodes(), vec![0, 1, 2]);
        s.apply_action(ExplainViewAction::ExpandAll);
        assert_eq!(s.visible_nodes(), vec![0, 1, 2, 3]);
        s.apply_action(ExplainViewAction::CollapseAll);
        assert_eq!(s.visible_nodes(), vec![0, 1, 2]);
        s.apply_action(ExplainViewAction::SelectNode(99));
        assert_eq!(s.selected, Some(2));
        s.apply_action(ExplainViewAction::ToggleRaw);
        assert!(s.show_raw);
        assert_eq!(
            s.apply_action(ExplainViewAction::Run),
            ExplainActionOutcome::RunRequested
        );
        assert_eq!(
            s.apply_action(ExplainViewAction::Close),
            ExplainActionOutcome::CloseRequested
        );
        // Rerun reuses the statement.
        let cmd = s.rerun_command(2, "p").unwrap().unwrap();
        assert!(matches!(
            cmd,
            RuntimeCommand::RunToolQuery { request_id: 2, .. }
        ));
        assert_eq!(
            s.apply_action(ExplainViewAction::Run),
            ExplainActionOutcome::None,
            "no double run while loading"
        );
    }

    #[test]
    fn detail_fields_and_formatting() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.begin("SELECT 1", 1).unwrap();
        s.apply_tool_result(1, Ok(pg_result()), 1.0);
        let plan = s.plan.as_ref().unwrap();
        let f = node_detail_fields(plan, &s.metrics, 2);
        let get = |k: &str| f.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str());
        assert_eq!(get("Index"), Some("explain_b_pk"));
        assert_eq!(get("Loops"), Some("10"));
        assert_eq!(get("Inclusive time"), Some("3.000 ms"));
        assert_eq!(get("Row estimate"), Some("×10 underestimated"));
        assert!(get("Share of plan").is_some());

        assert_eq!(fmt_ms(0.0592), "0.059 ms");
        assert_eq!(fmt_ms(12.34), "12.3 ms");
        assert_eq!(fmt_ms(1900.0), "1.90 s");
        assert_eq!(fmt_rows(1.67), "1.67");
        assert_eq!(fmt_rows(1234.0), "1,234");
        assert_eq!(fmt_rows(0.5), "0.5");
        assert_eq!(fmt_rows(25_000_000.0), "25.0M");
        assert_eq!(fmt_cost(0.75), "0.75");
        assert_eq!(fmt_cost(1234.4), "1,234");
        assert_eq!(misestimate_label(0.08).as_deref(), Some("×12.5 over"));
        assert_eq!(misestimate_label(2.0), None);
    }

    #[test]
    fn set_engine_resets() {
        let mut s = ExplainViewState::new(DbEngine::Postgres);
        s.mode = ExplainMode::Analyze;
        s.begin("SELECT 1", 1).unwrap();
        s.set_engine(DbEngine::Sqlite);
        assert_eq!(s.mode, ExplainMode::Estimate);
        assert!(!s.is_loading());
        assert_eq!(s.engine, DbEngine::Sqlite);
    }
}
