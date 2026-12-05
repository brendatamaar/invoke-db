//! Deterministic auto-layout for ER graphs (pure, O(V log V + E)).
//!
//! 1. Split the graph into connected components (FK connectivity, undirected).
//! 2. Each component with ≥2 tables gets a layered layout: BFS layers from the
//!    best-connected table become columns; nodes are ordered by the barycenter
//!    of their neighbours in the previous column; overly tall columns wrap into
//!    sub-columns so hub tables with hundreds of children stay compact.
//! 3. Isolated tables (no FK at all) are grouped in one shelf-packed block.
//! 4. All blocks are shelf-packed into rows (largest component first).
//!
//! The same graph always yields the same rectangles, and rectangles never overlap.

use std::collections::VecDeque;

use super::geometry::ErRect;
use super::graph::ErGraph;

/// Spacing knobs for [`auto_layout_with`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErLayoutConfig {
    /// Horizontal gap between columns of a component.
    pub gap_x: f32,
    /// Vertical gap between stacked nodes.
    pub gap_y: f32,
    /// Gap between packed blocks (components / isolated group).
    pub block_gap: f32,
    /// Minimum column height before a layer wraps into a new sub-column.
    pub min_column_height: f32,
}

impl Default for ErLayoutConfig {
    fn default() -> Self {
        Self {
            gap_x: 96.0,
            gap_y: 28.0,
            block_gap: 160.0,
            min_column_height: 720.0,
        }
    }
}

/// Auto-layout with default spacing. Returns one world rect per node (same order).
pub fn auto_layout(graph: &ErGraph) -> Vec<ErRect> {
    auto_layout_with(graph, &ErLayoutConfig::default())
}

struct Block {
    /// `(node, x, y)` in block-local coordinates.
    placed: Vec<(usize, f32, f32)>,
    w: f32,
    h: f32,
    min_node: usize,
}

/// Auto-layout with custom spacing.
pub fn auto_layout_with(graph: &ErGraph, cfg: &ErLayoutConfig) -> Vec<ErRect> {
    let n = graph.nodes.len();
    if n == 0 {
        return Vec::new();
    }
    let sizes: Vec<(f32, f32)> = graph.nodes.iter().map(|node| node.size()).collect();
    let adj = graph.adjacency();

    // 1. Connected components in index order (deterministic).
    let mut comp_of = vec![usize::MAX; n];
    let mut components: Vec<Vec<usize>> = Vec::new();
    let mut isolated: Vec<usize> = Vec::new();
    let mut queue = VecDeque::new();
    for start in 0..n {
        if comp_of[start] != usize::MAX {
            continue;
        }
        if adj[start].is_empty() {
            comp_of[start] = usize::MAX - 1;
            isolated.push(start);
            continue;
        }
        let cid = components.len();
        let mut members = Vec::new();
        comp_of[start] = cid;
        queue.push_back(start);
        while let Some(v) = queue.pop_front() {
            members.push(v);
            for &w in &adj[v] {
                if comp_of[w] == usize::MAX {
                    comp_of[w] = cid;
                    queue.push_back(w);
                }
            }
        }
        components.push(members);
    }

    // 2. Layered layout per component.
    let mut blocks: Vec<Block> = components
        .iter()
        .map(|members| layout_component(members, &adj, &sizes, cfg))
        .collect();
    blocks.sort_by(|a, b| {
        b.placed
            .len()
            .cmp(&a.placed.len())
            .then(a.min_node.cmp(&b.min_node))
    });

    // 3. Isolated tables share one block, appended last.
    if !isolated.is_empty() {
        blocks.push(shelf_block(&isolated, &sizes, cfg));
    }

    // 4. Shelf-pack blocks into rows.
    let total_area: f32 = blocks
        .iter()
        .map(|b| (b.w + cfg.block_gap) * (b.h + cfg.block_gap))
        .sum();
    let widest = blocks.iter().map(|b| b.w).fold(0.0_f32, f32::max);
    let target_w = widest.max(total_area.sqrt() * 1.4);

    let mut rects = vec![ErRect::default(); n];
    let (mut x, mut y, mut row_h) = (0.0_f32, 0.0_f32, 0.0_f32);
    for block in &blocks {
        if x > 0.0 && x + block.w > target_w {
            x = 0.0;
            y += row_h + cfg.block_gap;
            row_h = 0.0;
        }
        for &(node, nx, ny) in &block.placed {
            let (w, h) = sizes[node];
            rects[node] = ErRect::new(x + nx, y + ny, w, h);
        }
        x += block.w + cfg.block_gap;
        row_h = row_h.max(block.h);
    }
    rects
}

fn layout_component(
    members: &[usize],
    adj: &[Vec<usize>],
    sizes: &[(f32, f32)],
    cfg: &ErLayoutConfig,
) -> Block {
    // Root = best-connected node (ties: lowest index) so hubs sit in column 0.
    let root = members
        .iter()
        .copied()
        .max_by(|&a, &b| adj[a].len().cmp(&adj[b].len()).then(b.cmp(&a)))
        .unwrap_or(members[0]);

    // BFS layers (undirected distance; cycles are harmless).
    let mut layer_of: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::with_capacity(members.len());
    let mut layers: Vec<Vec<usize>> = Vec::new();
    let mut queue = VecDeque::new();
    layer_of.insert(root, 0);
    queue.push_back(root);
    while let Some(v) = queue.pop_front() {
        let l = layer_of[&v];
        if layers.len() <= l {
            layers.push(Vec::new());
        }
        layers[l].push(v);
        for &w in &adj[v] {
            if let std::collections::hash_map::Entry::Vacant(e) = layer_of.entry(w) {
                e.insert(l + 1);
                queue.push_back(w);
            }
        }
    }

    // Barycenter ordering against the previous layer (one forward sweep).
    let mut order_pos: std::collections::HashMap<usize, f32> =
        std::collections::HashMap::with_capacity(members.len());
    for (i, &v) in layers[0].iter().enumerate() {
        order_pos.insert(v, i as f32);
    }
    for (l, layer) in layers.iter_mut().enumerate().skip(1) {
        let mut keyed: Vec<(f32, usize, usize)> = layer
            .iter()
            .enumerate()
            .map(|(bfs_pos, &v)| {
                let (sum, cnt) = adj[v]
                    .iter()
                    .filter(|w| layer_of.get(w) == Some(&(l - 1)))
                    .filter_map(|w| order_pos.get(w))
                    .fold((0.0_f32, 0usize), |(s, c), p| (s + p, c + 1));
                let bary = if cnt > 0 {
                    sum / cnt as f32
                } else {
                    bfs_pos as f32
                };
                (bary, bfs_pos, v)
            })
            .collect();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        *layer = keyed.into_iter().map(|(_, _, v)| v).collect();
        for (i, &v) in layer.iter().enumerate() {
            order_pos.insert(v, i as f32);
        }
    }

    // Wrap tall layers into sub-columns so the component stays roughly square.
    let area: f32 = members
        .iter()
        .map(|&v| (sizes[v].0 + cfg.gap_x) * (sizes[v].1 + cfg.gap_y))
        .sum();
    let max_col_h = cfg.min_column_height.max(area.sqrt());
    let mut columns: Vec<Vec<usize>> = Vec::new();
    for layer in &layers {
        let mut col: Vec<usize> = Vec::new();
        let mut col_h = 0.0_f32;
        for &v in layer {
            let h = sizes[v].1;
            if !col.is_empty() && col_h + h > max_col_h {
                columns.push(std::mem::take(&mut col));
                col_h = 0.0;
            }
            col_h += h + cfg.gap_y;
            col.push(v);
        }
        if !col.is_empty() {
            columns.push(col);
        }
    }

    let col_heights: Vec<f32> = columns
        .iter()
        .map(|c| {
            c.iter().map(|&v| sizes[v].1).sum::<f32>()
                + cfg.gap_y * (c.len().saturating_sub(1)) as f32
        })
        .collect();
    let block_h = col_heights.iter().copied().fold(0.0_f32, f32::max);

    let mut placed = Vec::with_capacity(members.len());
    let mut x = 0.0_f32;
    for (col, col_h) in columns.iter().zip(&col_heights) {
        let col_w = col.iter().map(|&v| sizes[v].0).fold(0.0_f32, f32::max);
        let mut y = ((block_h - col_h) * 0.5).floor();
        for &v in col {
            placed.push((v, x, y));
            y += sizes[v].1 + cfg.gap_y;
        }
        x += col_w + cfg.gap_x;
    }
    Block {
        placed,
        w: (x - cfg.gap_x).max(0.0),
        h: block_h,
        min_node: members.iter().copied().min().unwrap_or(0),
    }
}

fn shelf_block(nodes: &[usize], sizes: &[(f32, f32)], cfg: &ErLayoutConfig) -> Block {
    let area: f32 = nodes
        .iter()
        .map(|&v| (sizes[v].0 + cfg.gap_x) * (sizes[v].1 + cfg.gap_y))
        .sum();
    let widest = nodes.iter().map(|&v| sizes[v].0).fold(0.0_f32, f32::max);
    let target_w = widest.max(area.sqrt() * 1.3);
    let mut placed = Vec::with_capacity(nodes.len());
    let (mut x, mut y, mut row_h, mut max_w) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    for &v in nodes {
        let (w, h) = sizes[v];
        if x > 0.0 && x + w > target_w {
            x = 0.0;
            y += row_h + cfg.gap_y;
            row_h = 0.0;
        }
        placed.push((v, x, y));
        max_w = max_w.max(x + w);
        x += w + cfg.gap_x;
        row_h = row_h.max(h);
    }
    Block {
        placed,
        w: max_w,
        h: y + row_h,
        min_node: nodes.iter().copied().min().unwrap_or(0),
    }
}
