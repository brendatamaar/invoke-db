//! Schema diff / compare UI (Phase 7, child 3).
//!
//! Pure [`DiffViewState`] (source / target selection, per-side load status, the
//! computed [`SchemaDiff`], expanded groups, selection, "include destructive
//! statements" toggle — default OFF) driven by [`DiffViewState::apply`], which
//! returns a [`DiffEffect`] for the host to execute (load schema tables, open
//! the SQL in an editor tab, close). [`render_diff_view`] is the GPUI view.
//!
//! Wiring (coordinator):
//! * `DiffEffect::Load(reqs)` → `RuntimeCommand::LoadSchemaTables { profile_id, schema }` per request;
//! * `RuntimeEvent::TablesLoaded { profile_id, schema, tables, elapsed_ms }` →
//!   [`DiffViewState::on_tables_loaded`];
//! * `RuntimeEvent::MetadataError { profile_id, error }` → [`DiffViewState::on_load_error`];
//! * `DiffEffect::OpenInEditor { .. }` → open a new editor tab bound to `profile_id`.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use db_core::diff::{
    DiffOptions, DiffStatement, DiffStatementKind, DiffSummary, RenderOptions, SchemaDiff,
    default_key, diff_schemas, normalize_type, parse_default, render_diff_sql, render_script,
};
use db_core::driver::DbEngine;
use db_core::schema::{ColumnInfo, ForeignKeyInfo, SchemaCache, TableInfo};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    ButtonVariant, ICON_SIZE_SM, Icon, IconName, PillTone, TextStyleExt, ThemeTokens, button_base,
    button_compact, empty_state, icon_button, pill, status_pill, tooltip,
};

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Which side of the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiffSideId {
    /// The desired shape ("make target look like this").
    Source,
    /// The database the migration SQL is generated for.
    Target,
}

/// A connection profile + schema chosen for one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEndpoint {
    pub profile_id: String,
    pub profile_name: String,
    pub engine: DbEngine,
    pub schema: String,
}

impl DiffEndpoint {
    pub fn label(&self) -> String {
        format!("{} · {}", self.profile_name, self.schema)
    }
}

/// Metadata load status of one side.
#[derive(Debug, Clone, PartialEq)]
pub enum SideStatus {
    Idle,
    Loading,
    Loaded { tables: usize, elapsed_ms: f64 },
    Failed(String),
}

/// One side of the comparison.
#[derive(Debug, Clone, Default)]
pub struct DiffSideState {
    pub endpoint: Option<DiffEndpoint>,
    pub status: Option<SideStatus>,
    cache: Option<SchemaCache>,
}

impl DiffSideState {
    pub fn status(&self) -> SideStatus {
        self.status.clone().unwrap_or(SideStatus::Idle)
    }

    pub fn is_loaded(&self) -> bool {
        matches!(self.status, Some(SideStatus::Loaded { .. })) && self.cache.is_some()
    }

    fn matches(&self, profile_id: &str, schema: &str) -> bool {
        self.endpoint
            .as_ref()
            .is_some_and(|e| e.profile_id == profile_id && e.schema == schema)
    }
}

/// Result-tree group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiffGroup {
    TablesChanged,
    TablesAdded,
    TablesRemoved,
    ViewsChanged,
    ViewsAdded,
    ViewsRemoved,
}

impl DiffGroup {
    pub const ALL: [DiffGroup; 6] = [
        DiffGroup::TablesChanged,
        DiffGroup::TablesAdded,
        DiffGroup::TablesRemoved,
        DiffGroup::ViewsChanged,
        DiffGroup::ViewsAdded,
        DiffGroup::ViewsRemoved,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TablesChanged => "Changed tables",
            Self::TablesAdded => "Tables only in source",
            Self::TablesRemoved => "Tables only in target",
            Self::ViewsChanged => "Changed views",
            Self::ViewsAdded => "Views only in source",
            Self::ViewsRemoved => "Views only in target",
        }
    }

    pub fn badge(self) -> ChangeBadge {
        match self {
            Self::TablesChanged | Self::ViewsChanged => ChangeBadge::Changed,
            Self::TablesAdded | Self::ViewsAdded => ChangeBadge::Added,
            Self::TablesRemoved | Self::ViewsRemoved => ChangeBadge::Removed,
        }
    }
}

/// Change marker shown next to tree items and column rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeBadge {
    Added,
    Removed,
    Changed,
    Same,
}

impl ChangeBadge {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Removed => "−",
            Self::Changed => "~",
            Self::Same => "=",
        }
    }

    fn ink(self, tokens: &ThemeTokens) -> Hsla {
        match self {
            Self::Added => tokens.add_ink,
            Self::Removed => tokens.remove_ink,
            Self::Changed => tokens.warning,
            Self::Same => tokens.ink_faint,
        }
    }

    fn row_bg(self, tokens: &ThemeTokens) -> Hsla {
        match self {
            Self::Added => tokens.add_bg,
            Self::Removed => tokens.remove_bg,
            Self::Changed => tokens.warning_soft,
            Self::Same => tokens.bg_panel,
        }
    }

    fn chip_bg(self, tokens: &ThemeTokens) -> Hsla {
        match self {
            Self::Added => tokens.add_bg,
            Self::Removed => tokens.remove_bg,
            Self::Changed => tokens.warning_soft,
            Self::Same => tokens.bg_raised,
        }
    }
}

/// Selected tree item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSelection {
    pub group: DiffGroup,
    pub name: String,
}

/// Flattened result-tree row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTreeRow {
    Group {
        group: DiffGroup,
        count: usize,
        expanded: bool,
    },
    Item {
        group: DiffGroup,
        name: String,
        badge: ChangeBadge,
        detail: String,
        selected: bool,
    },
}

/// One side of a column comparison row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnCell {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_expr: Option<String>,
    pub is_primary_key: bool,
}

impl From<&ColumnInfo> for ColumnCell {
    fn from(c: &ColumnInfo) -> Self {
        Self {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
            nullable: c.nullable,
            default_expr: c.default_expr.clone(),
            is_primary_key: c.is_primary_key,
        }
    }
}

/// Side-by-side column comparison row for the selected table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnCompareRow {
    pub source: Option<ColumnCell>,
    pub target: Option<ColumnCell>,
    pub badge: ChangeBadge,
    pub type_changed: bool,
    pub nullability_changed: bool,
    pub default_changed: bool,
    pub pk_changed: bool,
}

/// Foreign-key line for the selected table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyRow {
    pub badge: ChangeBadge,
    pub text: String,
}

/// Schema request the host must load (`RuntimeCommand::LoadSchemaTables`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLoadRequest {
    pub profile_id: String,
    pub schema: String,
}

/// Mouse-first actions emitted by [`render_diff_view`].
#[derive(Debug, Clone, PartialEq)]
pub enum DiffViewAction {
    SetEndpoint {
        side: DiffSideId,
        endpoint: DiffEndpoint,
    },
    SwapSides,
    /// (Re)load both sides and recompute.
    Compare,
    ToggleGroup(DiffGroup),
    Select(DiffSelection),
    ToggleDestructive,
    ToggleIgnoreColumnOrder,
    ToggleCompareDefaults,
    OpenInEditor,
    Close,
}

/// What the host must do after [`DiffViewState::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffEffect {
    None,
    Load(Vec<DiffLoadRequest>),
    /// Open `sql` in a new editor tab connected to `profile_id` (the target).
    OpenInEditor {
        profile_id: String,
        engine: DbEngine,
        title: String,
        sql: String,
    },
    Close,
}

/// Pure state of the schema diff view.
#[derive(Debug, Clone)]
pub struct DiffViewState {
    pub source: DiffSideState,
    pub target: DiffSideState,
    pub diff: Option<SchemaDiff>,
    /// All generated statements (destructive ones included; filtered for display).
    pub statements: Vec<DiffStatement>,
    /// Show / export destructive statements (default OFF).
    pub include_destructive: bool,
    pub ignore_column_order: bool,
    pub compare_defaults: bool,
    pub expanded: BTreeSet<DiffGroup>,
    pub selected: Option<DiffSelection>,
}

impl Default for DiffViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl DiffViewState {
    pub fn new() -> Self {
        Self {
            source: DiffSideState::default(),
            target: DiffSideState::default(),
            diff: None,
            statements: Vec::new(),
            include_destructive: false,
            ignore_column_order: true,
            compare_defaults: true,
            expanded: BTreeSet::new(),
            selected: None,
        }
    }

    pub fn side(&self, side: DiffSideId) -> &DiffSideState {
        match side {
            DiffSideId::Source => &self.source,
            DiffSideId::Target => &self.target,
        }
    }

    fn side_mut(&mut self, side: DiffSideId) -> &mut DiffSideState {
        match side {
            DiffSideId::Source => &mut self.source,
            DiffSideId::Target => &mut self.target,
        }
    }

    fn load_request(&mut self, side: DiffSideId) -> Option<DiffLoadRequest> {
        let s = self.side_mut(side);
        let ep = s.endpoint.as_ref()?;
        let req = DiffLoadRequest {
            profile_id: ep.profile_id.clone(),
            schema: ep.schema.clone(),
        };
        s.status = Some(SideStatus::Loading);
        s.cache = None;
        Some(req)
    }

    fn clear_result(&mut self) {
        self.diff = None;
        self.statements.clear();
    }

    /// Apply a UI action; returns the effect the host must run.
    pub fn apply(&mut self, action: DiffViewAction) -> DiffEffect {
        match action {
            DiffViewAction::SetEndpoint { side, endpoint } => {
                if self.side(side).endpoint.as_ref() == Some(&endpoint) {
                    return DiffEffect::None;
                }
                self.side_mut(side).endpoint = Some(endpoint);
                self.clear_result();
                let reqs: Vec<_> = self.load_request(side).into_iter().collect();
                DiffEffect::Load(dedup(reqs))
            }
            DiffViewAction::SwapSides => {
                std::mem::swap(&mut self.source, &mut self.target);
                self.recompute();
                DiffEffect::None
            }
            DiffViewAction::Compare => {
                self.clear_result();
                let mut reqs = Vec::new();
                reqs.extend(self.load_request(DiffSideId::Source));
                reqs.extend(self.load_request(DiffSideId::Target));
                if reqs.is_empty() {
                    DiffEffect::None
                } else {
                    DiffEffect::Load(dedup(reqs))
                }
            }
            DiffViewAction::ToggleGroup(g) => {
                if !self.expanded.remove(&g) {
                    self.expanded.insert(g);
                }
                DiffEffect::None
            }
            DiffViewAction::Select(sel) => {
                self.selected = Some(sel);
                DiffEffect::None
            }
            DiffViewAction::ToggleDestructive => {
                self.include_destructive = !self.include_destructive;
                DiffEffect::None
            }
            DiffViewAction::ToggleIgnoreColumnOrder => {
                self.ignore_column_order = !self.ignore_column_order;
                self.recompute();
                DiffEffect::None
            }
            DiffViewAction::ToggleCompareDefaults => {
                self.compare_defaults = !self.compare_defaults;
                self.recompute();
                DiffEffect::None
            }
            DiffViewAction::OpenInEditor => match (&self.target.endpoint, &self.diff) {
                (Some(t), Some(_)) => {
                    let sql = self.script();
                    if sql.trim().is_empty() {
                        return DiffEffect::None;
                    }
                    DiffEffect::OpenInEditor {
                        profile_id: t.profile_id.clone(),
                        engine: t.engine,
                        title: format!("diff → {}", t.schema),
                        sql,
                    }
                }
                _ => DiffEffect::None,
            },
            DiffViewAction::Close => DiffEffect::Close,
        }
    }

    /// Feed a `RuntimeEvent::TablesLoaded`. Returns whether a side matched.
    pub fn on_tables_loaded(
        &mut self,
        profile_id: &str,
        schema: &str,
        tables: &[TableInfo],
        elapsed_ms: f64,
    ) -> bool {
        let mut hit = false;
        for side in [DiffSideId::Source, DiffSideId::Target] {
            let s = self.side_mut(side);
            if s.matches(profile_id, schema) {
                let mut cache = SchemaCache::new();
                cache.upsert_tables_batch(tables.iter().cloned());
                s.cache = Some(cache);
                s.status = Some(SideStatus::Loaded {
                    tables: tables.len(),
                    elapsed_ms,
                });
                hit = true;
            }
        }
        if hit {
            self.recompute();
        }
        hit
    }

    /// Feed a `RuntimeEvent::MetadataError` (profile-level). Marks loading
    /// sides of that profile as failed.
    pub fn on_load_error(&mut self, profile_id: &str, error: &str) -> bool {
        let mut hit = false;
        for side in [DiffSideId::Source, DiffSideId::Target] {
            let s = self.side_mut(side);
            let loading = matches!(s.status, Some(SideStatus::Loading));
            if loading
                && s.endpoint
                    .as_ref()
                    .is_some_and(|e| e.profile_id == profile_id)
            {
                s.status = Some(SideStatus::Failed(error.to_string()));
                hit = true;
            }
        }
        hit
    }

    /// Diff options derived from the current endpoints + toggles.
    pub fn options(&self) -> Option<DiffOptions> {
        let s = self.source.endpoint.as_ref()?;
        let t = self.target.endpoint.as_ref()?;
        let mut o = DiffOptions::new(s.engine, t.engine);
        o.ignore_column_order = self.ignore_column_order;
        o.compare_defaults = self.compare_defaults;
        Some(o)
    }

    /// Recompute the diff when both sides are loaded.
    pub fn recompute(&mut self) {
        self.clear_result();
        let (Some(opts), Some(sc), Some(tc)) =
            (self.options(), &self.source.cache, &self.target.cache)
        else {
            return;
        };
        if !self.source.is_loaded() || !self.target.is_loaded() {
            return;
        }
        let (Some(se), Some(te)) = (&self.source.endpoint, &self.target.endpoint) else {
            return;
        };
        let diff = diff_schemas(sc, &se.schema, tc, &te.schema, &opts);
        self.statements = render_diff_sql(&diff, te.engine, &RenderOptions::with_destructive(true));
        self.expanded = DiffGroup::ALL
            .into_iter()
            .filter(|g| group_len(&diff, *g) > 0)
            .collect();
        let still_valid = self
            .selected
            .as_ref()
            .is_some_and(|sel| group_names(&diff, sel.group).contains(&sel.name));
        if !still_valid {
            self.selected = DiffGroup::ALL.into_iter().find_map(|g| {
                group_names(&diff, g)
                    .into_iter()
                    .next()
                    .map(|name| DiffSelection { group: g, name })
            });
        }
        self.diff = Some(diff);
    }

    pub fn summary(&self) -> Option<DiffSummary> {
        self.diff.as_ref().map(SchemaDiff::summary)
    }

    /// Statements shown in the preview (destructive filtered by the toggle;
    /// orphaned SQLite pragmas dropped).
    pub fn visible_statements(&self) -> Vec<&DiffStatement> {
        let kept: Vec<&DiffStatement> = self
            .statements
            .iter()
            .filter(|s| self.include_destructive || !s.destructive)
            .collect();
        let needs_pragmas = kept.iter().any(|s| {
            matches!(
                s.kind,
                DiffStatementKind::RebuildTable | DiffStatementKind::DropTable
            )
        });
        kept.into_iter()
            .filter(|s| needs_pragmas || s.kind != DiffStatementKind::Pragma)
            .collect()
    }

    /// Destructive statements currently hidden by the toggle.
    pub fn hidden_destructive_count(&self) -> usize {
        if self.include_destructive {
            0
        } else {
            self.statements.iter().filter(|s| s.destructive).count()
        }
    }

    /// Editor-ready script of the visible statements.
    pub fn script(&self) -> String {
        let visible: Vec<DiffStatement> = self.visible_statements().into_iter().cloned().collect();
        let mut out = String::new();
        if let (Some(s), Some(t)) = (&self.source.endpoint, &self.target.endpoint) {
            out.push_str(&format!(
                "-- Schema diff: make {} look like {}\n",
                t.label(),
                s.label()
            ));
            if self.hidden_destructive_count() > 0 {
                out.push_str(&format!(
                    "-- {} destructive statement(s) omitted (enable \"Include destructive\")\n",
                    self.hidden_destructive_count()
                ));
            }
            out.push('\n');
        }
        out.push_str(&render_script(&visible));
        out
    }

    /// Flattened result tree honoring expanded groups.
    pub fn tree_rows(&self) -> Vec<DiffTreeRow> {
        let Some(diff) = &self.diff else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for g in DiffGroup::ALL {
            let count = group_len(diff, g);
            if count == 0 {
                continue;
            }
            let expanded = self.expanded.contains(&g);
            rows.push(DiffTreeRow::Group {
                group: g,
                count,
                expanded,
            });
            if !expanded {
                continue;
            }
            for (name, detail) in group_items(diff, g) {
                let selected = self
                    .selected
                    .as_ref()
                    .is_some_and(|s| s.group == g && s.name == name);
                rows.push(DiffTreeRow::Item {
                    group: g,
                    name,
                    badge: g.badge(),
                    detail,
                    selected,
                });
            }
        }
        rows
    }

    fn selected_pair(&self) -> Option<(Option<&TableInfo>, Option<&TableInfo>)> {
        let diff = self.diff.as_ref()?;
        let sel = self.selected.as_ref()?;
        let by_name =
            |v: &'_ [TableInfo]| -> Option<usize> { v.iter().position(|t| t.name == sel.name) };
        Some(match sel.group {
            DiffGroup::TablesChanged => {
                let td = diff.tables_changed.iter().find(|t| t.name == sel.name)?;
                (Some(&td.source), Some(&td.target))
            }
            DiffGroup::ViewsChanged => {
                let vc = diff.views_changed.iter().find(|t| t.name == sel.name)?;
                (Some(&vc.source), Some(&vc.target))
            }
            DiffGroup::TablesAdded => {
                (Some(&diff.tables_added[by_name(&diff.tables_added)?]), None)
            }
            DiffGroup::ViewsAdded => (Some(&diff.views_added[by_name(&diff.views_added)?]), None),
            DiffGroup::TablesRemoved => (
                None,
                Some(&diff.tables_removed[by_name(&diff.tables_removed)?]),
            ),
            DiffGroup::ViewsRemoved => (
                None,
                Some(&diff.views_removed[by_name(&diff.views_removed)?]),
            ),
        })
    }

    /// Side-by-side column comparison for the selected item.
    pub fn column_rows(&self) -> Vec<ColumnCompareRow> {
        let (Some(opts), Some((src, tgt))) = (self.options(), self.selected_pair()) else {
            return Vec::new();
        };
        let key = |s: &str| {
            if opts.case_sensitive {
                s.to_string()
            } else {
                s.to_ascii_lowercase()
            }
        };
        let sorted = |t: &TableInfo| {
            let mut c: Vec<ColumnInfo> = t.columns.clone();
            c.sort_by_key(|c| c.ordinal);
            c
        };
        let s_cols = src.map(sorted).unwrap_or_default();
        let t_cols = tgt.map(sorted).unwrap_or_default();
        let t_by: BTreeMap<String, &ColumnInfo> =
            t_cols.iter().map(|c| (key(&c.name), c)).collect();
        let s_keys: BTreeSet<String> = s_cols.iter().map(|c| key(&c.name)).collect();
        let mut rows = Vec::new();
        for sc in &s_cols {
            match t_by.get(&key(&sc.name)) {
                Some(tc) => {
                    let type_changed = if opts.is_cross_engine() {
                        db_core::diff::type_family(opts.source_engine, &sc.data_type)
                            != db_core::diff::type_family(opts.target_engine, &tc.data_type)
                    } else {
                        normalize_type(opts.source_engine, &sc.data_type)
                            != normalize_type(opts.target_engine, &tc.data_type)
                    };
                    let nullability_changed = sc.nullable != tc.nullable;
                    let default_changed = opts.compare_defaults
                        && default_key(
                            parse_default(
                                opts.source_engine,
                                sc.default_expr.as_deref(),
                                &sc.data_type,
                            )
                            .as_ref(),
                        ) != default_key(
                            parse_default(
                                opts.target_engine,
                                tc.default_expr.as_deref(),
                                &tc.data_type,
                            )
                            .as_ref(),
                        );
                    let pk_changed = sc.is_primary_key != tc.is_primary_key;
                    let changed =
                        type_changed || nullability_changed || default_changed || pk_changed;
                    rows.push(ColumnCompareRow {
                        source: Some(sc.into()),
                        target: Some((*tc).into()),
                        badge: if changed {
                            ChangeBadge::Changed
                        } else {
                            ChangeBadge::Same
                        },
                        type_changed,
                        nullability_changed,
                        default_changed,
                        pk_changed,
                    });
                }
                None => rows.push(ColumnCompareRow {
                    source: Some(sc.into()),
                    target: None,
                    badge: ChangeBadge::Added,
                    type_changed: false,
                    nullability_changed: false,
                    default_changed: false,
                    pk_changed: false,
                }),
            }
        }
        for tc in &t_cols {
            if !s_keys.contains(&key(&tc.name)) {
                rows.push(ColumnCompareRow {
                    source: None,
                    target: Some(tc.into()),
                    badge: ChangeBadge::Removed,
                    type_changed: false,
                    nullability_changed: false,
                    default_changed: false,
                    pk_changed: false,
                });
            }
        }
        rows
    }

    /// Foreign-key differences of the selected changed table.
    pub fn foreign_key_rows(&self) -> Vec<ForeignKeyRow> {
        let (Some(diff), Some(sel)) = (&self.diff, &self.selected) else {
            return Vec::new();
        };
        if sel.group != DiffGroup::TablesChanged {
            return Vec::new();
        }
        let Some(td) = diff.tables_changed.iter().find(|t| t.name == sel.name) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        if let Some(pk) = &td.primary_key {
            rows.push(ForeignKeyRow {
                badge: ChangeBadge::Changed,
                text: format!(
                    "PRIMARY KEY ({}) → ({})",
                    pk.target_columns.join(", "),
                    pk.source_columns.join(", ")
                ),
            });
        }
        for fk in &td.foreign_keys_added {
            rows.push(ForeignKeyRow {
                badge: ChangeBadge::Added,
                text: fk_text(fk),
            });
        }
        for fk in &td.foreign_keys_removed {
            rows.push(ForeignKeyRow {
                badge: ChangeBadge::Removed,
                text: fk_text(fk),
            });
        }
        for ch in &td.foreign_keys_changed {
            rows.push(ForeignKeyRow {
                badge: ChangeBadge::Changed,
                text: format!("{}  ⇒  {}", fk_text(&ch.target), fk_text(&ch.source)),
            });
        }
        rows
    }
}

fn dedup(reqs: Vec<DiffLoadRequest>) -> Vec<DiffLoadRequest> {
    let mut out: Vec<DiffLoadRequest> = Vec::with_capacity(reqs.len());
    for r in reqs {
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

fn fk_text(fk: &ForeignKeyInfo) -> String {
    format!(
        "{}: ({}) → {}({})",
        if fk.name.is_empty() { "fk" } else { &fk.name },
        fk.source_columns.join(", "),
        fk.target_table,
        fk.target_columns.join(", ")
    )
}

fn group_len(diff: &SchemaDiff, g: DiffGroup) -> usize {
    match g {
        DiffGroup::TablesChanged => diff.tables_changed.len(),
        DiffGroup::TablesAdded => diff.tables_added.len(),
        DiffGroup::TablesRemoved => diff.tables_removed.len(),
        DiffGroup::ViewsChanged => diff.views_changed.len(),
        DiffGroup::ViewsAdded => diff.views_added.len(),
        DiffGroup::ViewsRemoved => diff.views_removed.len(),
    }
}

fn group_names(diff: &SchemaDiff, g: DiffGroup) -> Vec<String> {
    group_items(diff, g).into_iter().map(|(n, _)| n).collect()
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

fn group_items(diff: &SchemaDiff, g: DiffGroup) -> Vec<(String, String)> {
    let cols = |t: &TableInfo| plural(t.columns.len(), "column");
    match g {
        DiffGroup::TablesChanged => diff
            .tables_changed
            .iter()
            .map(|td| {
                let mut parts = Vec::new();
                if !td.columns_added.is_empty() {
                    parts.push(format!("+{} col", td.columns_added.len()));
                }
                if !td.columns_removed.is_empty() {
                    parts.push(format!("−{} col", td.columns_removed.len()));
                }
                if !td.columns_changed.is_empty() {
                    parts.push(format!("~{} col", td.columns_changed.len()));
                }
                if td.primary_key.is_some() {
                    parts.push("PK".into());
                }
                let fks = td.foreign_keys_added.len()
                    + td.foreign_keys_removed.len()
                    + td.foreign_keys_changed.len();
                if fks > 0 {
                    parts.push(plural(fks, "FK"));
                }
                if td.column_order_changed {
                    parts.push("order".into());
                }
                (td.name.clone(), parts.join(" · "))
            })
            .collect(),
        DiffGroup::TablesAdded => diff
            .tables_added
            .iter()
            .map(|t| (t.name.clone(), cols(t)))
            .collect(),
        DiffGroup::TablesRemoved => diff
            .tables_removed
            .iter()
            .map(|t| (t.name.clone(), cols(t)))
            .collect(),
        DiffGroup::ViewsChanged => diff
            .views_changed
            .iter()
            .map(|v| (v.name.clone(), "columns differ".into()))
            .collect(),
        DiffGroup::ViewsAdded => diff
            .views_added
            .iter()
            .map(|t| (t.name.clone(), cols(t)))
            .collect(),
        DiffGroup::ViewsRemoved => diff
            .views_removed
            .iter()
            .map(|t| (t.name.clone(), cols(t)))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// A profile + its known schemas offered in the selector bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEndpointChoice {
    pub profile_id: String,
    pub profile_name: String,
    pub engine: DbEngine,
    pub schemas: Vec<String>,
}

fn small_label(text: impl Into<SharedString>, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
        .child(text.into())
}

fn badge_chip(badge: ChangeBadge, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .rounded(px(tokens.radius_sm))
        .bg(badge.chip_bg(tokens))
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(badge.ink(tokens))
        .child(badge.symbol())
}

fn status_view(side: &DiffSideState, tokens: &ThemeTokens) -> AnyElement {
    match side.status() {
        SideStatus::Idle => pill("not loaded", PillTone::Neutral, tokens).into_any_element(),
        SideStatus::Loading => status_pill("loading…", tokens.accent, tokens).into_any_element(),
        SideStatus::Loaded { tables, elapsed_ms } => status_pill(
            format!("{tables} objects · {elapsed_ms:.0} ms"),
            tokens.add_ink,
            tokens,
        )
        .into_any_element(),
        SideStatus::Failed(e) => {
            status_pill(format!("failed: {e}"), tokens.danger, tokens).into_any_element()
        }
    }
}

fn checkbox_row(
    id: &'static str,
    checked: bool,
    label: &'static str,
    tokens: &ThemeTokens,
    danger: bool,
) -> gpui::Stateful<gpui::Div> {
    let on_bg = if danger { tokens.danger } else { tokens.accent };
    let on_fg = if danger {
        tokens.on_danger
    } else {
        tokens.on_accent
    };
    let hover = tokens.bg_hover;
    let mut box_el = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .bg(if checked { on_bg } else { tokens.bg_input })
        .border_color(if checked {
            on_bg
        } else {
            tokens.line_control
        });
    if checked {
        box_el = box_el.child(Icon::new(IconName::Check, on_fg).size(12.0));
    }
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(tokens.spacing_xs + 2.0))
        .px(px(tokens.spacing_sm))
        .h(px(tokens.control_height_compact))
        .rounded(px(tokens.radius_sm))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .child(box_el)
        .child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(if danger && checked {
                    tokens.danger
                } else {
                    tokens.ink_muted
                })
                .child(label),
        )
}

type ActionCb = Rc<dyn Fn(DiffViewAction, &mut Window, &mut App)>;

fn click(
    cb: &ActionCb,
    action: DiffViewAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action.clone(), window, cx)
}

fn render_side_selector(
    state: &DiffViewState,
    side: DiffSideId,
    choices: &[DiffEndpointChoice],
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let s = state.side(side);
    let (title, id_base) = match side {
        DiffSideId::Source => ("SOURCE  (DESIRED SHAPE)", "diff-src-choice"),
        DiffSideId::Target => ("TARGET  (GETS THE MIGRATION)", "diff-tgt-choice"),
    };
    let current = s
        .endpoint
        .as_ref()
        .map(DiffEndpoint::label)
        .unwrap_or_else(|| "Choose a connection and schema".into());

    let hover_bg = tokens.bg_hover;
    let hover_ink = tokens.ink;
    let mut chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(tokens.spacing_xs));
    let mut idx = 0usize;
    for choice in choices {
        for schema in &choice.schemas {
            let endpoint = DiffEndpoint {
                profile_id: choice.profile_id.clone(),
                profile_name: choice.profile_name.clone(),
                engine: choice.engine,
                schema: schema.clone(),
            };
            let selected = s.endpoint.as_ref() == Some(&endpoint);
            let mut chip = div()
                .id((id_base, idx))
                .flex()
                .flex_none()
                .items_center()
                .h(px(tokens.control_height_compact))
                .px(px(tokens.spacing_sm))
                .rounded(px(tokens.radius_sm))
                .border_1()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .child(endpoint.label())
                .on_click(click(cb, DiffViewAction::SetEndpoint { side, endpoint }));
            chip = if selected {
                chip.bg(tokens.accent_soft)
                    .border_color(tokens.accent)
                    .text_color(tokens.accent)
            } else {
                chip.bg(tokens.bg_raised)
                    .border_color(tokens.line)
                    .text_color(tokens.ink_muted)
                    .hover(move |st| st.bg(hover_bg).text_color(hover_ink))
            };
            chips = chips.child(chip);
            idx += 1;
        }
    }
    if idx == 0 {
        chips = chips.child(
            div()
                .text_style(&::tokens::TEXT_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child("No connected profiles with loaded schemas"),
        );
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(tokens.spacing_xs))
        .p(px(tokens.spacing_md))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens.spacing_sm))
                .child(small_label(title, tokens))
                .child(status_view(s, tokens)),
        )
        .child(
            div()
                .text_style(&::tokens::TEXT_CODE, tokens)
                .font_weight(FontWeight::MEDIUM)
                .text_color(if s.endpoint.is_some() {
                    tokens.ink
                } else {
                    tokens.ink_faint
                })
                .truncate()
                .child(current),
        )
        .child(chips)
        .into_any_element()
}

fn render_tree(state: &DiffViewState, tokens: &ThemeTokens, cb: &ActionCb) -> AnyElement {
    let mut list = div()
        .id("diff-result-tree")
        .flex()
        .flex_col()
        .w(px(300.0))
        .min_h_0()
        .h_full()
        .gap(px(1.0))
        .p(px(tokens.spacing_xs))
        .bg(tokens.bg_panel)
        .border_r_1()
        .border_color(tokens.line)
        .overflow_y_scroll();
    let rows = state.tree_rows();
    if rows.is_empty() {
        let msg = if state.diff.as_ref().is_some_and(SchemaDiff::is_empty) {
            "Schemas are identical"
        } else {
            "Load both sides to compare"
        };
        return list
            .child(
                div()
                    .p(px(tokens.spacing_md))
                    .text_style(&::tokens::TEXT_BODY, tokens)
                    .text_color(tokens.ink_muted)
                    .child(msg),
            )
            .into_any_element();
    }
    let hover = tokens.bg_hover;
    for (i, row) in rows.into_iter().enumerate() {
        match row {
            DiffTreeRow::Group {
                group,
                count,
                expanded,
            } => {
                list = list.child(
                    div()
                        .id(("diff-tree-group", i))
                        .flex()
                        .flex_row()
                        .flex_none()
                        .items_center()
                        .gap(px(tokens.spacing_xs))
                        .h(px(tokens.row_height))
                        .px(px(tokens.spacing_sm))
                        .rounded(px(tokens.radius_md))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(click(cb, DiffViewAction::ToggleGroup(group)))
                        .child(
                            Icon::new(
                                if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                tokens.ink_muted,
                            )
                            .size(ICON_SIZE_SM),
                        )
                        .child(badge_chip(group.badge(), tokens))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
                                .text_color(tokens.ink_muted)
                                .child(group.label()),
                        )
                        .child(
                            div()
                                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                                .text_color(group.badge().ink(tokens))
                                .child(count.to_string()),
                        ),
                );
            }
            DiffTreeRow::Item {
                group,
                name,
                badge,
                detail,
                selected,
            } => {
                let sel = DiffSelection {
                    group,
                    name: name.clone(),
                };
                list = list.child(
                    div()
                        .id(("diff-tree-item", i))
                        .flex()
                        .flex_row()
                        .flex_none()
                        .items_center()
                        .gap(px(tokens.spacing_xs))
                        .h(px(tokens.row_height))
                        .pl(px(tokens.spacing_xl))
                        .pr(px(tokens.spacing_sm))
                        .rounded(px(tokens.radius_md))
                        .cursor_pointer()
                        .when_selected(selected, tokens.bg_raised)
                        .hover(move |s| s.bg(hover))
                        .on_click(click(cb, DiffViewAction::Select(sel)))
                        .child(badge_chip(badge, tokens))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                                .text_color(tokens.ink)
                                .child(name),
                        )
                        .child(
                            div()
                                .text_style(&::tokens::TEXT_SMALL, tokens)
                                .text_color(tokens.ink_muted)
                                .whitespace_nowrap()
                                .child(detail),
                        ),
                );
            }
        }
    }
    list.into_any_element()
}

/// Background helper for selected rows.
trait WhenSelected: Styled + Sized {
    fn when_selected(self, selected: bool, color: Hsla) -> Self {
        if selected { self.bg(color) } else { self }
    }
}

impl<T: Styled> WhenSelected for T {}

/// Render one column attribute cell inside a diff row.
///
/// Follows Invoke Git diff rules: code text is ALWAYS `ink` on every diff
/// background (never green/red code text). Word/field-level differences use
/// `add_bg_strong` (source side) or `remove_bg_strong` (target side) while
/// keeping `ink` legible on top.
fn cell_text(
    text: String,
    changed: bool,
    present: bool,
    is_source: bool,
    tokens: &ThemeTokens,
) -> gpui::Div {
    let mut cell = div()
        .flex_1()
        .min_w_0()
        .truncate()
        .px(px(tokens.spacing_xs))
        .rounded(px(tokens.radius_sm))
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
        .text_color(if !present {
            tokens.ink_faint
        } else {
            tokens.ink
        })
        .child(text);
    if present && changed {
        cell = cell.bg(if is_source {
            tokens.add_bg_strong
        } else {
            tokens.remove_bg_strong
        });
    }
    cell
}

fn column_side(
    cell: Option<&ColumnCell>,
    row: &ColumnCompareRow,
    is_source: bool,
    tokens: &ThemeTokens,
) -> gpui::Div {
    let mut side = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(tokens.spacing_xs));
    match cell {
        Some(c) => {
            let name = if c.is_primary_key {
                format!("{} [PK]", c.name)
            } else {
                c.name.clone()
            };
            side = side
                .child(cell_text(name, row.pk_changed, true, is_source, tokens))
                .child(cell_text(
                    c.data_type.clone(),
                    row.type_changed,
                    true,
                    is_source,
                    tokens,
                ))
                .child(cell_text(
                    if c.nullable { "NULL" } else { "NOT NULL" }.into(),
                    row.nullability_changed,
                    true,
                    is_source,
                    tokens,
                ))
                .child(cell_text(
                    c.default_expr.clone().unwrap_or_else(|| "—".into()),
                    row.default_changed,
                    true,
                    is_source,
                    tokens,
                ));
        }
        None => {
            side = side.child(cell_text("(absent)".into(), false, false, is_source, tokens));
        }
    }
    side
}

fn render_columns(state: &DiffViewState, tokens: &ThemeTokens) -> AnyElement {
    let Some(sel) = &state.selected else {
        return empty_state(
            "No selection",
            "Pick a table or view in the result tree.",
            tokens,
        )
        .into_any_element();
    };
    let rows = state.column_rows();
    let fk_rows = state.foreign_key_rows();
    let mut body = div()
        .id("diff-column-compare")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .bg(tokens.bg_panel)
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .h(px(tokens.toolbar_height))
                .px(px(tokens.spacing_md))
                .border_b_1()
                .border_color(tokens.line)
                .child(badge_chip(sel.group.badge(), tokens))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_CODE, tokens)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.ink)
                        .child(sel.name.clone()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .h(px(tokens.row_height))
                .gap(px(tokens.spacing_md))
                .pl(px(44.0))
                .pr(px(tokens.spacing_md))
                .bg(tokens.bg_raised)
                .border_b_1()
                .border_color(tokens.line)
                .child(div().flex_1().child(small_label("SOURCE", tokens)))
                .child(div().flex_1().child(small_label("TARGET", tokens))),
        );
    for (idx, row) in rows.iter().enumerate() {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .h(px(tokens.row_height))
                .px(px(tokens.spacing_sm))
                .bg(row.badge.row_bg(tokens))
                .border_b_1()
                .border_color(tokens.line)
                .child(
                    div()
                        .flex_none()
                        .w(px(20.0))
                        .flex()
                        .justify_end()
                        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                        .text_color(tokens.ink_faint)
                        .child((idx + 1).to_string()),
                )
                .child(badge_chip(row.badge, tokens))
                .child(column_side(row.source.as_ref(), row, true, tokens))
                .child(column_side(row.target.as_ref(), row, false, tokens)),
        );
    }
    if !fk_rows.is_empty() {
        body = body.child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .h(px(tokens.row_height))
                .px(px(tokens.spacing_md))
                .bg(tokens.bg_raised)
                .border_b_1()
                .border_color(tokens.line)
                .child(small_label("KEYS", tokens)),
        );
        for fk in fk_rows {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(px(tokens.spacing_sm))
                    .h(px(tokens.row_height))
                    .px(px(tokens.spacing_md))
                    .bg(fk.badge.row_bg(tokens))
                    .border_b_1()
                    .border_color(tokens.line)
                    .child(badge_chip(fk.badge, tokens))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                            .text_color(tokens.ink)
                            .truncate()
                            .child(fk.text),
                    ),
            );
        }
    }
    body.into_any_element()
}

fn statement_style(st: &DiffStatement, tokens: &ThemeTokens) -> (Hsla, Hsla, &'static str) {
    if st.destructive
        || matches!(
            st.kind,
            DiffStatementKind::DropForeignKey
                | DiffStatementKind::DropPrimaryKey
                | DiffStatementKind::DropView
                | DiffStatementKind::DropColumn
                | DiffStatementKind::DropTable
        )
    {
        (tokens.remove_bg, tokens.remove_ink, "−")
    } else if matches!(
        st.kind,
        DiffStatementKind::CreateTable
            | DiffStatementKind::AddColumn
            | DiffStatementKind::AddPrimaryKey
            | DiffStatementKind::AddForeignKey
    ) {
        (tokens.add_bg, tokens.add_ink, "+")
    } else if matches!(
        st.kind,
        DiffStatementKind::AlterColumn | DiffStatementKind::RebuildTable
    ) {
        (tokens.warning_soft, tokens.warning, "~")
    } else {
        (tokens.bg_panel, tokens.ink_faint, " ")
    }
}

fn render_sql_preview(state: &DiffViewState, tokens: &ThemeTokens, cb: &ActionCb) -> AnyElement {
    let visible = state.visible_statements();
    let hidden = state.hidden_destructive_count();
    let can_open = state.diff.is_some() && !visible.is_empty();

    let mut header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .h(px(tokens.toolbar_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(small_label("MIGRATION SQL (TARGET ← SOURCE)", tokens))
                .child(pill(
                    format!(
                        "{} statements",
                        visible.iter().filter(|s| s.is_executable()).count()
                    ),
                    PillTone::Neutral,
                    tokens,
                ))
                .children((hidden > 0).then(|| {
                    pill(
                        format!("{hidden} destructive hidden"),
                        PillTone::Warning,
                        tokens,
                    )
                })),
        );
    let mut controls = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .child(
            checkbox_row(
                "diff-toggle-destructive",
                state.include_destructive,
                "Include destructive",
                tokens,
                true,
            )
            .on_click(click(cb, DiffViewAction::ToggleDestructive)),
        );
    if can_open {
        controls = controls.child(
            button_compact(
                "diff-open-editor",
                "Open in editor",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(click(cb, DiffViewAction::OpenInEditor)),
        );
    }
    header = header.child(controls);

    let mut list = div()
        .id("diff-sql-preview")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .bg(tokens.bg_panel)
        .overflow_y_scroll();
    if visible.is_empty() {
        let msg = if state.diff.is_none() {
            "No comparison yet."
        } else if hidden > 0 {
            "Only destructive changes remain — enable \"Include destructive\" to see them."
        } else {
            "Nothing to migrate."
        };
        list = list.child(
            div()
                .p(px(tokens.spacing_md))
                .text_style(&::tokens::TEXT_BODY, tokens)
                .text_color(tokens.ink_muted)
                .child(msg),
        );
    }
    let mut line_no = 0usize;
    for st in visible {
        let (line_bg, gutter_ink, sign) = statement_style(st, tokens);
        let mut hunk_meta = div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(px(tokens.spacing_sm))
            .h(px(tokens.row_height))
            .px(px(tokens.spacing_md))
            .bg(tokens.bg_raised)
            .border_b_1()
            .border_color(tokens.line)
            .child(
                div()
                    .text_style(&::tokens::TEXT_LABEL, tokens)
                    .text_color(gutter_ink)
                    .child(st.kind.label().to_ascii_uppercase()),
            );
        if st.destructive {
            hunk_meta = hunk_meta.child(pill("Destructive", PillTone::Danger, tokens));
        }
        if let Some(t) = &st.table {
            hunk_meta = hunk_meta.child(
                div()
                    .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                    .text_color(tokens.ink_muted)
                    .child(t.clone()),
            );
        }
        if let Some(c) = &st.comment {
            hunk_meta = hunk_meta.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_style(&::tokens::TEXT_SMALL, tokens)
                    .text_color(tokens.ink_muted)
                    .child(c.clone()),
            );
        }
        let sql = if st.is_executable() {
            format!("{};", st.sql)
        } else {
            st.sql.clone()
        };
        let mut code = div()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(tokens.line);
        for line in sql.lines() {
            line_no += 1;
            code = code.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .h(px(tokens.code_line_height))
                    .bg(line_bg)
                    .child(
                        div()
                            .flex_none()
                            .w(px(40.0))
                            .pr(px(tokens.spacing_sm))
                            .flex()
                            .justify_end()
                            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                            .text_color(tokens.ink_faint)
                            .child(line_no.to_string()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(18.0))
                            .flex()
                            .justify_center()
                            .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(gutter_ink)
                            .child(sign),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pr(px(tokens.spacing_md))
                            .text_style(&::tokens::TEXT_CODE, tokens)
                            .text_color(if st.kind == DiffStatementKind::Manual {
                                tokens.ink_muted
                            } else {
                                tokens.ink
                            })
                            .whitespace_nowrap()
                            .child(line.to_string()),
                    ),
            );
        }
        list = list.child(div().flex().flex_col().child(hunk_meta).child(code));
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .border_t_1()
        .border_color(tokens.line)
        .child(header)
        .child(list)
        .into_any_element()
}

/// Full schema diff view: selector bar, grouped result tree with change
/// badges, side-by-side column comparison, and SQL preview with destructive
/// statements marked. `choices` lists connected profiles + their schemas.
pub fn render_diff_view(
    state: &DiffViewState,
    choices: &[DiffEndpointChoice],
    tokens: &ThemeTokens,
    on_action: impl Fn(DiffViewAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: ActionCb = Rc::new(on_action);

    let mut summary_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(tokens.spacing_xs));
    if let Some(sum) = state.summary() {
        let pills = [
            (sum.tables_changed, "changed", PillTone::Warning),
            (sum.tables_added, "only in source", PillTone::Success),
            (sum.tables_removed, "only in target", PillTone::Danger),
            (
                sum.views_added + sum.views_removed + sum.views_changed,
                "views",
                PillTone::Accent,
            ),
            (sum.tables_unchanged, "identical", PillTone::Neutral),
        ];
        for (n, label, tone) in pills {
            summary_row = summary_row.child(pill(format!("{n} {label}"), tone, tokens));
        }
    }
    if let Some(diff) = &state.diff {
        for w in &diff.warnings {
            summary_row = summary_row.child(pill(w.clone(), PillTone::Warning, tokens));
        }
    }

    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_md))
        .h(px(tokens.toolbar_height))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(pill("DIFF", PillTone::Accent, tokens))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_TITLE, tokens)
                        .text_color(tokens.ink)
                        .child("Schema Compare"),
                ),
        )
        .child(
            icon_button("diff-close", IconName::Close, ButtonVariant::Ghost, tokens)
                .tooltip(tooltip("Close schema compare"))
                .on_click(click(&cb, DiffViewAction::Close)),
        );

    let selector = div()
        .flex()
        .flex_row()
        .flex_none()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(render_side_selector(
            state,
            DiffSideId::Source,
            choices,
            tokens,
            &cb,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(tokens.spacing_xs))
                .child(
                    button_base("diff-swap", "⇄ Swap", ButtonVariant::Secondary, tokens)
                        .on_click(click(&cb, DiffViewAction::SwapSides)),
                )
                .child(
                    button_base("diff-compare", "Compare", ButtonVariant::Primary, tokens)
                        .on_click(click(&cb, DiffViewAction::Compare)),
                ),
        )
        .child(render_side_selector(
            state,
            DiffSideId::Target,
            choices,
            tokens,
            &cb,
        ));

    let options_row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_xs))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
        .child(summary_row)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_xs))
                .child(
                    checkbox_row(
                        "diff-toggle-order",
                        state.ignore_column_order,
                        "Ignore column order",
                        tokens,
                        false,
                    )
                    .on_click(click(&cb, DiffViewAction::ToggleIgnoreColumnOrder)),
                )
                .child(
                    checkbox_row(
                        "diff-toggle-defaults",
                        state.compare_defaults,
                        "Compare defaults",
                        tokens,
                        false,
                    )
                    .on_click(click(&cb, DiffViewAction::ToggleCompareDefaults)),
                ),
        );

    let body = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .child(render_tree(state, tokens, &cb))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(render_columns(state, tokens))
                .child(render_sql_preview(state, tokens, &cb)),
        );

    div()
        .id("schema-diff-view")
        .flex()
        .flex_col()
        .size_full()
        .bg(tokens.bg_panel)
        .child(header)
        .child(selector)
        .child(options_row)
        .child(body)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::schema::{ObjectKind, TablePrivileges};

    fn col(name: &str, ty: &str, pk: bool, ordinal: u32) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable: !pk,
            default_expr: None,
            is_primary_key: pk,
            ordinal,
            privileges: None,
        }
    }

    fn table(schema: &str, name: &str, columns: Vec<ColumnInfo>) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind: ObjectKind::Table,
            columns,
            foreign_keys: Vec::new(),
            privileges: TablePrivileges::all(),
            estimated_rows: None,
        }
    }

    fn ep(profile: &str, schema: &str) -> DiffEndpoint {
        DiffEndpoint {
            profile_id: profile.into(),
            profile_name: format!("{profile}-name"),
            engine: DbEngine::Postgres,
            schema: schema.into(),
        }
    }

    fn src_tables() -> Vec<TableInfo> {
        vec![
            table(
                "a",
                "users",
                vec![
                    col("id", "integer", true, 1),
                    col("email", "text", false, 2),
                ],
            ),
            table("a", "new_tbl", vec![col("id", "integer", true, 1)]),
        ]
    }

    fn tgt_tables() -> Vec<TableInfo> {
        vec![
            table(
                "b",
                "users",
                vec![
                    col("id", "integer", true, 1),
                    col("legacy", "text", false, 2),
                ],
            ),
            table("b", "old_tbl", vec![col("id", "integer", true, 1)]),
        ]
    }

    fn loaded_state() -> DiffViewState {
        let mut s = DiffViewState::new();
        let e1 = s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Source,
            endpoint: ep("p1", "a"),
        });
        assert_eq!(
            e1,
            DiffEffect::Load(vec![DiffLoadRequest {
                profile_id: "p1".into(),
                schema: "a".into()
            }])
        );
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Target,
            endpoint: ep("p1", "b"),
        });
        assert!(s.on_tables_loaded("p1", "a", &src_tables(), 3.0));
        assert!(s.diff.is_none(), "target not loaded yet");
        assert!(s.on_tables_loaded("p1", "b", &tgt_tables(), 4.0));
        s
    }

    #[test]
    fn diff_ui_defaults() {
        let s = DiffViewState::new();
        assert!(!s.include_destructive);
        assert!(s.ignore_column_order);
        assert!(s.compare_defaults);
        assert_eq!(s.source.status(), SideStatus::Idle);
        assert!(s.tree_rows().is_empty());
    }

    #[test]
    fn diff_ui_load_flow_computes_diff_and_tree() {
        let s = loaded_state();
        let diff = s.diff.as_ref().unwrap();
        assert_eq!(diff.tables_changed.len(), 1);
        let rows = s.tree_rows();
        assert!(matches!(
            rows[0],
            DiffTreeRow::Group {
                group: DiffGroup::TablesChanged,
                count: 1,
                expanded: true
            }
        ));
        // First item auto-selected.
        assert_eq!(
            s.selected,
            Some(DiffSelection {
                group: DiffGroup::TablesChanged,
                name: "users".into()
            })
        );
        match &rows[1] {
            DiffTreeRow::Item {
                name,
                detail,
                selected,
                badge,
                ..
            } => {
                assert_eq!(name, "users");
                assert_eq!(detail, "+1 col · −1 col");
                assert!(*selected);
                assert_eq!(*badge, ChangeBadge::Changed);
            }
            other => panic!("{other:?}"),
        }
        let labels: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                DiffTreeRow::Group { group, .. } => Some(*group),
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            [
                DiffGroup::TablesChanged,
                DiffGroup::TablesAdded,
                DiffGroup::TablesRemoved
            ]
        );
    }

    #[test]
    fn diff_ui_toggle_group_collapses() {
        let mut s = loaded_state();
        s.apply(DiffViewAction::ToggleGroup(DiffGroup::TablesChanged));
        let rows = s.tree_rows();
        assert!(matches!(
            rows[0],
            DiffTreeRow::Group {
                expanded: false,
                ..
            }
        ));
        assert!(matches!(
            rows[1],
            DiffTreeRow::Group {
                group: DiffGroup::TablesAdded,
                ..
            }
        ));
    }

    #[test]
    fn diff_ui_destructive_toggle_filters_preview_and_script() {
        let mut s = loaded_state();
        assert!(s.hidden_destructive_count() >= 2);
        assert!(s.visible_statements().iter().all(|st| !st.destructive));
        assert!(!s.script().contains("DROP TABLE"));
        assert!(s.script().contains("destructive statement(s) omitted"));
        s.apply(DiffViewAction::ToggleDestructive);
        assert_eq!(s.hidden_destructive_count(), 0);
        let script = s.script();
        assert!(script.contains("-- [DESTRUCTIVE]\nDROP TABLE \"b\".\"old_tbl\";"));
        assert!(script.contains("DROP COLUMN \"legacy\""));
    }

    #[test]
    fn diff_ui_open_in_editor_targets_target_profile() {
        let mut s = loaded_state();
        match s.apply(DiffViewAction::OpenInEditor) {
            DiffEffect::OpenInEditor {
                profile_id,
                engine,
                sql,
                title,
            } => {
                assert_eq!(profile_id, "p1");
                assert_eq!(engine, DbEngine::Postgres);
                assert!(sql.contains("CREATE TABLE \"b\".\"new_tbl\""));
                assert!(title.contains('b'));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            DiffViewState::new().apply(DiffViewAction::OpenInEditor),
            DiffEffect::None
        );
        assert_eq!(s.apply(DiffViewAction::Close), DiffEffect::Close);
    }

    #[test]
    fn diff_ui_column_rows_side_by_side() {
        let s = loaded_state();
        let rows = s.column_rows();
        let summary: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.source.as_ref().map(|c| c.name.as_str()),
                    r.target.as_ref().map(|c| c.name.as_str()),
                    r.badge,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (Some("id"), Some("id"), ChangeBadge::Same),
                (Some("email"), None, ChangeBadge::Added),
                (None, Some("legacy"), ChangeBadge::Removed),
            ]
        );
        let mut s = s;
        s.apply(DiffViewAction::Select(DiffSelection {
            group: DiffGroup::TablesRemoved,
            name: "old_tbl".into(),
        }));
        let rows = s.column_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].badge, ChangeBadge::Removed);
    }

    #[test]
    fn diff_ui_swap_and_compare_reload() {
        let mut s = loaded_state();
        s.apply(DiffViewAction::SwapSides);
        let d = s.diff.as_ref().unwrap();
        assert_eq!(d.source_schema, "b");
        assert_eq!(d.tables_added[0].name, "old_tbl");
        match s.apply(DiffViewAction::Compare) {
            DiffEffect::Load(reqs) => assert_eq!(reqs.len(), 2),
            other => panic!("{other:?}"),
        }
        assert!(s.diff.is_none());
        assert_eq!(s.source.status(), SideStatus::Loading);
    }

    #[test]
    fn diff_ui_load_error_marks_loading_side_failed() {
        let mut s = DiffViewState::new();
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Target,
            endpoint: ep("p9", "x"),
        });
        assert!(!s.on_load_error("other", "boom"));
        assert!(s.on_load_error("p9", "boom"));
        assert_eq!(s.target.status(), SideStatus::Failed("boom".into()));
        assert!(
            !s.on_tables_loaded("p9", "y", &[], 1.0),
            "schema must match"
        );
    }

    #[test]
    fn diff_ui_same_endpoint_both_sides_loads_once() {
        let mut s = DiffViewState::new();
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Source,
            endpoint: ep("p", "s"),
        });
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Target,
            endpoint: ep("p", "s"),
        });
        match s.apply(DiffViewAction::Compare) {
            DiffEffect::Load(reqs) => assert_eq!(reqs.len(), 1),
            other => panic!("{other:?}"),
        }
        assert!(s.on_tables_loaded(
            "p",
            "s",
            &[table("s", "t", vec![col("id", "int4", true, 1)])],
            1.0
        ));
        assert!(s.diff.as_ref().unwrap().is_empty());
        assert!(s.visible_statements().is_empty());
    }

    #[test]
    fn diff_ui_option_toggles_recompute() {
        let mut s = DiffViewState::new();
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Source,
            endpoint: ep("p", "a"),
        });
        s.apply(DiffViewAction::SetEndpoint {
            side: DiffSideId::Target,
            endpoint: ep("p", "b"),
        });
        let mut a = table(
            "a",
            "t",
            vec![col("x", "integer", false, 1), col("y", "integer", false, 2)],
        );
        a.columns[0].default_expr = Some("1".into());
        let b = table(
            "b",
            "t",
            vec![col("y", "integer", false, 1), col("x", "integer", false, 2)],
        );
        s.on_tables_loaded("p", "a", &[a], 1.0);
        s.on_tables_loaded("p", "b", &[b], 1.0);
        assert!(!s.diff.as_ref().unwrap().is_empty(), "default differs");
        s.apply(DiffViewAction::ToggleCompareDefaults);
        assert!(s.diff.as_ref().unwrap().is_empty());
        s.apply(DiffViewAction::ToggleIgnoreColumnOrder);
        assert!(s.diff.as_ref().unwrap().tables_changed[0].column_order_changed);
    }
}
