//! ER diagram view: SchemaCache -> ER graph + canvas host (Phase 7, child 4).
//!
//! Wiring (coordinator, `app_view.rs`):
//! 1. `let canvas = cx.new(|_| ErCanvasState::new());` and `ErViewState::new(schema)`.
//! 2. If `!rt.loaded_schemas.contains(schema)` send `RuntimeCommand::LoadSchemaTables`;
//!    after tables arrive (and on open) call `view.rebuild(&rt.schema_cache, loaded, canvas_state)`
//!    inside `canvas.update(cx, ..)`.
//! 3. Render with [`render_er_view`]; route every [`ErViewAction`] through
//!    [`apply_er_view_action`] and act on the returned [`ErViewEffect`].

mod graph_build;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::rc::Rc;

use db_core::schema::SchemaCache;
use gpui::{
    AnyElement, App, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use ui_kit::er_canvas::{ErCanvasAction, ErCanvasElement, ErCanvasState};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, empty_state};

pub use graph_build::{
    ErBuildOptions, ErBuildOutput, ErGraphStats, ErTableRef, build_er_graph, er_node_id,
};

/// Informational notice shown instead of / above the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErNotice {
    /// `RuntimeCommand::LoadSchemaTables` has not completed for this schema.
    TablesNotLoaded,
    /// Schema loaded but contains no tables.
    EmptySchema,
    /// Filter matches nothing.
    NoFilterMatches,
    /// "Only related" is on but no table is selected yet.
    SelectTableToFocus,
}

impl ErNotice {
    pub fn title(self) -> &'static str {
        match self {
            ErNotice::TablesNotLoaded => "Tables not loaded yet",
            ErNotice::EmptySchema => "No tables in this schema",
            ErNotice::NoFilterMatches => "No tables match the filter",
            ErNotice::SelectTableToFocus => "Select a table to show only its relations",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ErNotice::TablesNotLoaded => "Load the schema's tables to draw foreign-key relations.",
            ErNotice::EmptySchema => "Create a table or pick another schema.",
            ErNotice::NoFilterMatches => "Clear or change the filter.",
            ErNotice::SelectTableToFocus => "Click a table on the canvas.",
        }
    }

    /// Whether the canvas is hidden behind the notice.
    pub fn blocks_canvas(self) -> bool {
        !matches!(self, ErNotice::SelectTableToFocus)
    }
}

/// Pure UI state of the ER view (toolbar + what to build).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErViewState {
    pub schema: String,
    pub table_filter: String,
    pub only_related: bool,
    /// Table the "only related" view is centered on (captured from the selection).
    pub focus_table: Option<String>,
    pub include_views: bool,
    pub tables_loaded: bool,
    pub zoom_percent: u32,
    /// Selected node id (`schema.table`).
    pub selected: Option<SharedString>,
    pub stats: ErGraphStats,
    refs: HashMap<SharedString, ErTableRef>,
}

impl ErViewState {
    pub fn new(schema: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            table_filter: String::new(),
            only_related: false,
            focus_table: None,
            include_views: false,
            tables_loaded: false,
            zoom_percent: 100,
            selected: None,
            stats: ErGraphStats::default(),
            refs: HashMap::new(),
        }
    }

    /// Switch schema (clears filter / focus / selection; caller rebuilds).
    pub fn set_schema(&mut self, schema: impl Into<String>) {
        *self = Self {
            include_views: self.include_views,
            ..Self::new(schema)
        };
    }

    pub fn build_options(&self) -> ErBuildOptions {
        ErBuildOptions {
            include_views: self.include_views,
            table_filter: self.table_filter.clone(),
            focus_table: if self.only_related {
                self.focus_table.clone()
            } else {
                None
            },
        }
    }

    /// Build the graph for the current settings (updates stats and node refs).
    pub fn build_graph(&mut self, cache: &SchemaCache) -> ErBuildOutput {
        let out = build_er_graph(cache, &self.schema, &self.build_options());
        self.stats = out.stats;
        self.refs = out
            .graph
            .nodes
            .iter()
            .zip(&out.refs)
            .map(|(n, r)| (n.id.clone(), r.clone()))
            .collect();
        out
    }

    /// Rebuild the graph and push it into the canvas (auto-layout + fit, selection kept by id).
    pub fn rebuild(
        &mut self,
        cache: &SchemaCache,
        tables_loaded: bool,
        canvas: &mut ErCanvasState,
    ) {
        self.tables_loaded = tables_loaded;
        let out = self.build_graph(cache);
        canvas.set_graph(out.graph);
        if let Some(focus) = self.focused_node_id() {
            canvas.select_by_id(&focus);
        }
        self.selected = canvas.selected_id();
        self.sync_zoom(canvas);
    }

    fn focused_node_id(&self) -> Option<String> {
        let focus = self.focus_table.as_ref().filter(|_| self.only_related)?;
        Some(er_node_id(&self.schema, focus))
    }

    /// Catalog table behind a node id.
    pub fn table_ref(&self, node_id: &str) -> Option<&ErTableRef> {
        self.refs.get(node_id)
    }

    pub fn sync_zoom(&mut self, canvas: &ErCanvasState) {
        self.zoom_percent = canvas.zoom_percent();
    }

    pub fn notice(&self) -> Option<ErNotice> {
        if !self.tables_loaded {
            Some(ErNotice::TablesNotLoaded)
        } else if self.stats.schema_tables == 0 {
            Some(ErNotice::EmptySchema)
        } else if self.stats.shown_tables == 0 && !self.table_filter.trim().is_empty() {
            Some(ErNotice::NoFilterMatches)
        } else if self.only_related && self.focus_table.is_none() {
            Some(ErNotice::SelectTableToFocus)
        } else {
            None
        }
    }

    // Filter text editing (keystrokes routed by the coordinator while focused).

    pub fn set_filter(&mut self, text: impl Into<String>) {
        self.table_filter = text.into();
    }

    pub fn filter_insert(&mut self, text: &str) {
        self.table_filter
            .extend(text.chars().filter(|c| !c.is_control()));
    }

    pub fn filter_backspace(&mut self) -> bool {
        self.table_filter.pop().is_some()
    }

    pub fn clear_filter(&mut self) -> bool {
        let changed = !self.table_filter.is_empty();
        self.table_filter.clear();
        changed
    }
}

/// Mouse-first actions emitted by [`render_er_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErViewAction {
    ZoomIn,
    ZoomOut,
    ZoomReset,
    FitToView,
    /// Discard manual node moves and re-run auto-layout.
    Relayout,
    ToggleOnlyRelated,
    ToggleViews,
    FocusFilter,
    ClearFilter,
    LoadTables,
    Canvas(ErCanvasAction),
}

/// What the coordinator must do after [`apply_er_view_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErViewEffect {
    /// Nothing beyond `cx.notify()`.
    None,
    /// Focus the filter input (route keystrokes to `filter_insert` / `filter_backspace`).
    FocusFilter,
    /// Send `RuntimeCommand::LoadSchemaTables { schema, .. }`, then call `rebuild`.
    LoadTables { schema: String },
    /// Double-click on a table: open its DDL / data tab.
    OpenTable { schema: String, table: String },
}

/// Apply a toolbar / canvas action to the view and canvas state (pure, no GPUI context).
///
/// Actions that change the graph (filter, toggles) rebuild it immediately from `cache`.
pub fn apply_er_view_action(
    view: &mut ErViewState,
    canvas: &mut ErCanvasState,
    cache: &SchemaCache,
    action: &ErViewAction,
) -> ErViewEffect {
    let loaded = view.tables_loaded;
    match action {
        ErViewAction::ZoomIn => {
            canvas.zoom_in();
        }
        ErViewAction::ZoomOut => {
            canvas.zoom_out();
        }
        ErViewAction::ZoomReset => {
            canvas.reset_zoom();
        }
        ErViewAction::FitToView => {
            canvas.fit_to_view();
        }
        ErViewAction::Relayout => canvas.relayout(),
        ErViewAction::ToggleOnlyRelated => {
            view.only_related = !view.only_related;
            view.focus_table = if view.only_related {
                view.selected
                    .as_ref()
                    .and_then(|id| view.table_ref(id))
                    .filter(|r| r.schema.eq_ignore_ascii_case(&view.schema))
                    .map(|r| r.table.clone())
            } else {
                None
            };
            view.rebuild(cache, loaded, canvas);
        }
        ErViewAction::ToggleViews => {
            view.include_views = !view.include_views;
            view.rebuild(cache, loaded, canvas);
        }
        ErViewAction::FocusFilter => return ErViewEffect::FocusFilter,
        ErViewAction::ClearFilter => {
            if view.clear_filter() {
                view.rebuild(cache, loaded, canvas);
            }
        }
        ErViewAction::LoadTables => {
            return ErViewEffect::LoadTables {
                schema: view.schema.clone(),
            };
        }
        ErViewAction::Canvas(ca) => match ca {
            ErCanvasAction::Select(id) => {
                view.selected = id.clone();
                // "Only related" waiting for a selection: focus it now.
                if view.only_related
                    && view.focus_table.is_none()
                    && let Some(r) = id.as_ref().and_then(|id| view.table_ref(id))
                    && r.schema.eq_ignore_ascii_case(&view.schema)
                {
                    view.focus_table = Some(r.table.clone());
                    view.rebuild(cache, loaded, canvas);
                }
            }
            ErCanvasAction::Activate(id) => {
                if let Some(r) = view.table_ref(id)
                    && r.kind != ui_kit::er_canvas::ErNodeKind::Missing
                {
                    return ErViewEffect::OpenTable {
                        schema: r.schema.clone(),
                        table: r.table.clone(),
                    };
                }
            }
            ErCanvasAction::NodeMoved(_) | ErCanvasAction::ZoomChanged(_) => {}
        },
    }
    view.sync_zoom(canvas);
    ErViewEffect::None
}

/// Call after editing the filter text (keystrokes) to refresh the diagram.
pub fn apply_er_filter_change(
    view: &mut ErViewState,
    canvas: &mut ErCanvasState,
    cache: &SchemaCache,
) {
    let loaded = view.tables_loaded;
    view.rebuild(cache, loaded, canvas);
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn toolbar_label(text: impl Into<SharedString>, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_muted)
        .child(text.into())
}

/// Toolbar + ER canvas host (Linear-dark, mouse-first).
///
/// `cx` is only read (live zoom % from the canvas entity).
pub fn render_er_view(
    view: &ErViewState,
    canvas: &Entity<ErCanvasState>,
    filter_focused: bool,
    tokens: &ThemeTokens,
    cx: &App,
    on_action: impl Fn(ErViewAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let make_cb = |action: ErViewAction| {
        let cb = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
            cb(action.clone(), window, cx)
        }
    };
    let zoom_percent = canvas.read(cx).zoom_percent();
    let notice = view.notice();

    // Schema badge.
    let badge = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            div()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(tokens.radius_sm))
                .bg(with_alpha(tokens.badge_schema, 0.16))
                .border_1()
                .border_color(with_alpha(tokens.badge_schema, 0.40))
                .font_family(tokens.font_mono.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.badge_schema)
                .child("ER"),
        )
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_md))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.text_primary)
                .child(SharedString::from(view.schema.clone())),
        );

    // Filter box (click to focus; the coordinator routes keystrokes).
    let filter_text: SharedString = if view.table_filter.is_empty() && !filter_focused {
        "Filter tables…".into()
    } else if filter_focused {
        format!("{}▏", view.table_filter).into()
    } else {
        view.table_filter.clone().into()
    };
    let hover_border = tokens.border_strong;
    let mut filter_box = div()
        .id("er-filter")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .w(px(220.0))
        .h(px(26.0))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(if filter_focused {
            tokens.border_focus
        } else {
            tokens.border_default
        })
        .cursor_text()
        .hover(move |s| s.border_color(hover_border))
        .on_click(make_cb(ErViewAction::FocusFilter))
        .child(
            div()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .text_color(if view.table_filter.is_empty() && !filter_focused {
                    tokens.text_muted
                } else {
                    tokens.text_primary
                })
                .child(filter_text),
        );
    if !view.table_filter.is_empty() {
        let hover_fg = tokens.text_primary;
        filter_box = filter_box.child(
            div()
                .id("er-filter-clear")
                .px(px(4.0))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_muted)
                .cursor_pointer()
                .hover(move |s| s.text_color(hover_fg))
                .on_click(make_cb(ErViewAction::ClearFilter))
                .child("×"),
        );
    }

    let toggle = |id: &'static str, label: &'static str, on: bool, action: ErViewAction| {
        button_base(
            id,
            label,
            if on {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            },
            tokens,
        )
        .on_click(make_cb(action))
    };

    let stats = view.stats;
    let mut counts = format!(
        "{} tables · {} relations",
        stats.shown_tables, stats.relations
    );
    if stats.ghost_tables > 0 {
        counts.push_str(&format!(" · {} external", stats.ghost_tables));
    }

    let toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .h(px(tokens.header_height + 6.0))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_sidebar)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(badge)
        .child(filter_box)
        .child(toggle(
            "er-only-related",
            "Related only",
            view.only_related,
            ErViewAction::ToggleOnlyRelated,
        ))
        .child(toggle(
            "er-views",
            "Views",
            view.include_views,
            ErViewAction::ToggleViews,
        ))
        .child(div().flex_1())
        .child(toolbar_label(counts, tokens))
        .child(
            button_base("er-zoom-out", "−", ButtonVariant::Ghost, tokens)
                .on_click(make_cb(ErViewAction::ZoomOut)),
        )
        .child(
            button_base(
                "er-zoom-reset",
                format!("{zoom_percent}%"),
                ButtonVariant::Ghost,
                tokens,
            )
            .min_w(px(52.0))
            .on_click(make_cb(ErViewAction::ZoomReset)),
        )
        .child(
            button_base("er-zoom-in", "+", ButtonVariant::Ghost, tokens)
                .on_click(make_cb(ErViewAction::ZoomIn)),
        )
        .child(
            button_base("er-fit", "Fit", ButtonVariant::Secondary, tokens)
                .on_click(make_cb(ErViewAction::FitToView)),
        )
        .child(
            button_base(
                "er-relayout",
                "Auto-layout",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(make_cb(ErViewAction::Relayout)),
        );

    let body: AnyElement = match notice {
        Some(n) if n.blocks_canvas() => {
            let mut state = empty_state(n.title(), n.description(), tokens);
            if n == ErNotice::TablesNotLoaded {
                state = state.child(
                    div().pt(px(tokens.spacing_sm)).child(
                        button_base(
                            "er-load-tables",
                            "Load tables",
                            ButtonVariant::Primary,
                            tokens,
                        )
                        .on_click(make_cb(ErViewAction::LoadTables)),
                    ),
                );
            }
            state.into_any_element()
        }
        _ => {
            let cb = Rc::clone(&on_action);
            let element = ErCanvasElement::new("er-canvas", canvas.clone(), move |a, w, cx| {
                cb(ErViewAction::Canvas(a), w, cx)
            })
            .with_tokens(tokens.clone());
            let mut host = div()
                .relative()
                .flex_1()
                .size_full()
                .overflow_hidden()
                .child(element);
            if let Some(n) = notice {
                host = host.child(
                    div()
                        .absolute()
                        .top(px(tokens.spacing_sm))
                        .left(px(tokens.spacing_sm))
                        .px(px(tokens.spacing_sm))
                        .py(px(4.0))
                        .rounded(px(tokens.radius_sm))
                        .bg(with_alpha(tokens.bg_surface_elevated, 0.95))
                        .border_1()
                        .border_color(tokens.border_default)
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_secondary)
                        .child(n.title()),
                );
            }
            host.into_any_element()
        }
    };

    div()
        .id("er-view")
        .flex()
        .flex_col()
        .size_full()
        .bg(tokens.bg_app)
        .child(toolbar)
        .child(div().flex().flex_col().flex_1().min_h_0().child(body))
        .into_any_element()
}
