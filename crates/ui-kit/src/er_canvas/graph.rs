//! Generic ER graph model (tables = nodes, FK relations = edges).
//!
//! Deliberately independent from `db_core::schema::SchemaCache`: the app layer
//! maps its catalog into this model, the canvas only knows boxes, rows and links.

use gpui::SharedString;

use super::geometry::{ErPoint, ErRect};

/// Minimum node width in world units.
pub const NODE_MIN_WIDTH: f32 = 180.0;
/// Maximum node width in world units (longer names are clipped when painted).
pub const NODE_MAX_WIDTH: f32 = 340.0;
/// Header (title band) height in world units.
pub const NODE_HEADER_HEIGHT: f32 = 32.0;
/// Column row height in world units.
pub const NODE_ROW_HEIGHT: f32 = 20.0;
/// Bottom padding below the last row.
pub const NODE_PAD_BOTTOM: f32 = 6.0;
/// Maximum column rows painted per node; the rest collapse into a "+N more" row.
pub const NODE_MAX_COLUMN_ROWS: usize = 24;

/// Approximate glyph advance used to size nodes deterministically (no font access).
const TITLE_CHAR_W: f32 = 7.6;
const ROW_CHAR_W: f32 = 6.6;
/// Header horizontal chrome (padding + subtitle allowance).
const TITLE_CHROME_W: f32 = 40.0;
/// Row chrome: key badge column + paddings + gap between name and type.
const ROW_CHROME_W: f32 = 64.0;

/// Kind of a node, drives styling (ghost nodes are dashed/muted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErNodeKind {
    Table,
    View,
    /// Table living outside the diagrammed scope (e.g. another schema).
    External,
    /// Referenced table whose metadata is not available (dropped / not loaded).
    Missing,
}

impl ErNodeKind {
    pub fn is_ghost(self) -> bool {
        matches!(self, ErNodeKind::External | ErNodeKind::Missing)
    }
}

/// A column row painted inside a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErColumn {
    pub name: SharedString,
    pub data_type: SharedString,
    pub is_primary_key: bool,
    pub is_foreign_key: bool,
    pub nullable: bool,
}

impl ErColumn {
    pub fn new(name: impl Into<SharedString>, data_type: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            data_type: data_type.into(),
            is_primary_key: false,
            is_foreign_key: false,
            nullable: true,
        }
    }
}

/// A table box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErNode {
    /// Stable unique id (e.g. `schema.table`), echoed back in canvas actions.
    pub id: SharedString,
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    pub kind: ErNodeKind,
    pub columns: Vec<ErColumn>,
}

impl ErNode {
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            kind: ErNodeKind::Table,
            columns: Vec::new(),
        }
    }

    /// Number of painted column rows (capped) excluding the overflow row.
    pub fn column_row_count(&self) -> usize {
        self.columns.len().min(NODE_MAX_COLUMN_ROWS)
    }

    /// Columns hidden behind the "+N more" row.
    pub fn hidden_column_count(&self) -> usize {
        self.columns.len().saturating_sub(NODE_MAX_COLUMN_ROWS)
    }

    /// Total painted rows including the overflow row.
    pub fn total_row_count(&self) -> usize {
        self.column_row_count() + usize::from(self.hidden_column_count() > 0)
    }

    /// Display row index of `column` (hidden columns map to the overflow row).
    pub fn row_for_column(&self, column: usize) -> usize {
        column.min(NODE_MAX_COLUMN_ROWS)
    }

    /// Deterministic world-space size derived from text lengths & column count.
    pub fn size(&self) -> (f32, f32) {
        let title_chars = self.title.chars().count()
            + self
                .subtitle
                .as_ref()
                .map_or(0, |s| s.chars().count().min(24) + 2);
        let mut width = title_chars as f32 * TITLE_CHAR_W + TITLE_CHROME_W;
        for col in self.columns.iter().take(NODE_MAX_COLUMN_ROWS) {
            let chars = col.name.chars().count() + col.data_type.chars().count().min(28);
            width = width.max(chars as f32 * ROW_CHAR_W + ROW_CHROME_W);
        }
        let width = width.clamp(NODE_MIN_WIDTH, NODE_MAX_WIDTH);
        let rows = self.total_row_count() as f32;
        let height = NODE_HEADER_HEIGHT
            + rows * NODE_ROW_HEIGHT
            + if rows > 0.0 { NODE_PAD_BOTTOM } else { 0.0 };
        (width.round(), height)
    }

    /// World-space y of the center of display `row` for a node placed at `rect`.
    pub fn row_center_y(rect: &ErRect, row: usize) -> f32 {
        rect.y + NODE_HEADER_HEIGHT + (row as f32 + 0.5) * NODE_ROW_HEIGHT
    }

    /// Display row under a world point inside `rect` (`None` = header / padding).
    pub fn row_at(&self, rect: &ErRect, world: ErPoint) -> Option<usize> {
        let local_y = world.y - rect.y - NODE_HEADER_HEIGHT;
        if local_y < 0.0 {
            return None;
        }
        let row = (local_y / NODE_ROW_HEIGHT).floor() as usize;
        (row < self.total_row_count()).then_some(row)
    }
}

/// Relationship cardinality hint (source = FK holder, target = referenced table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErCardinality {
    /// Many source rows reference one target row (regular FK).
    ManyToOne,
    /// FK columns are also the source's whole primary key (1:1 / inheritance).
    OneToOne,
}

/// A foreign-key relation drawn from `source` columns to `target` columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErEdge {
    pub name: SharedString,
    pub source: usize,
    /// Indexes into `nodes[source].columns` (resolvable columns only).
    pub source_columns: Vec<usize>,
    pub target: usize,
    /// Indexes into `nodes[target].columns` (resolvable columns only).
    pub target_columns: Vec<usize>,
    pub cardinality: ErCardinality,
    /// Any FK column nullable: the reference is optional (0..1 on the target side).
    pub optional: bool,
}

impl ErEdge {
    pub fn is_self_loop(&self) -> bool {
        self.source == self.target
    }
}

/// Graph of nodes and FK edges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErGraph {
    pub nodes: Vec<ErNode>,
    pub edges: Vec<ErEdge>,
}

impl ErGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.id.as_ref() == id)
    }

    /// Drops edges with out-of-range endpoints or columns (defensive after manual edits).
    pub fn sanitize(&mut self) {
        let n = self.nodes.len();
        self.edges.retain(|e| e.source < n && e.target < n);
        for e in &mut self.edges {
            let sc = self.nodes[e.source].columns.len();
            let tc = self.nodes[e.target].columns.len();
            e.source_columns.retain(|&c| c < sc);
            e.target_columns.retain(|&c| c < tc);
        }
    }

    /// Undirected, deduplicated adjacency lists (self loops excluded), sorted ascending.
    pub fn adjacency(&self) -> Vec<Vec<usize>> {
        let mut adj = vec![Vec::new(); self.nodes.len()];
        for e in &self.edges {
            if e.source == e.target || e.source >= adj.len() || e.target >= adj.len() {
                continue;
            }
            adj[e.source].push(e.target);
            adj[e.target].push(e.source);
        }
        for list in &mut adj {
            list.sort_unstable();
            list.dedup();
        }
        adj
    }

    /// Edge indexes per node (both directions, self loops once).
    pub fn incident_edges(&self) -> Vec<Vec<usize>> {
        let mut out = vec![Vec::new(); self.nodes.len()];
        for (i, e) in self.edges.iter().enumerate() {
            if e.source < out.len() {
                out[e.source].push(i);
            }
            if e.target != e.source && e.target < out.len() {
                out[e.target].push(i);
            }
        }
        out
    }
}
