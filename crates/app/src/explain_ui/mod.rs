//! EXPLAIN / query plan viewer UI (Phase 7, child 1).
//!
//! * [`state`]: pure [`ExplainViewState`] (plan, expand/collapse, selection,
//!   Estimate/Analyze mode, loading/error, raw toggle), the
//!   [`explain_tool_query`] payload builder and `ToolQueryResult` consumption.
//! * [`view`]: [`render_explain_view`] — indented plan tree with cost / rows /
//!   actual rows / self time, proportional heat bars, misestimate badges,
//!   a detail panel and the Analyze-executes-the-statement warning.
//!
//! Plan model, SQL builders and parsers live in `db_core::explain`.

pub mod state;
pub mod view;

pub use state::{
    ExplainActionOutcome, ExplainViewAction, ExplainViewState, Heat, PendingExplain, PlanRowView,
    ToolQueryPayload, explain_tool_query, fmt_cost, fmt_ms, fmt_rows, misestimate_label,
    node_detail_fields, plan_row_view,
};
pub use view::{ANALYZE_WARNING, render_explain_view};
