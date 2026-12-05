//! Mouse-first ER diagram canvas: custom GPUI element with pan/zoom (Phase 7, child 4).
//!
//! * [`ErGraph`] — generic graph model (tables + FK edges), independent of `SchemaCache`.
//! * [`auto_layout`] — deterministic layered/packed layout, fast for 2,000+ tables.
//! * [`ErCanvasState`] — pure viewport/zoom/selection/drag/hit-test/culling state.
//! * [`ErCanvasElement`] — GPUI element painting visible nodes/edges with LOD and
//!   emitting [`ErCanvasAction`]s.

mod element;
mod geometry;
mod graph;
mod layout;
mod state;

#[cfg(test)]
mod tests;

pub use element::{ErCanvasAction, ErCanvasElement, ErCanvasPrepaintState};
pub use geometry::{ErPoint, ErRect};
pub use graph::{
    ErCardinality, ErColumn, ErEdge, ErGraph, ErNode, ErNodeKind, NODE_HEADER_HEIGHT,
    NODE_MAX_COLUMN_ROWS, NODE_MAX_WIDTH, NODE_MIN_WIDTH, NODE_PAD_BOTTOM, NODE_ROW_HEIGHT,
};
pub use layout::{ErLayoutConfig, auto_layout, auto_layout_with};
pub use state::{
    ER_CULL_MARGIN, ER_DRAG_THRESHOLD, ER_EDGE_STUB, ER_FIT_MAX_ZOOM, ER_FIT_PADDING, ER_MAX_ZOOM,
    ER_MIN_ZOOM, ER_ZOOM_STEP, ErCanvasState, ErDrag, ErEdgeRoute, ErHit, ErLod, ErSide, anchor_y,
    route_edge,
};
