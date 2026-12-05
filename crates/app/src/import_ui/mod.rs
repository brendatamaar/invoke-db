//! Import Data dialog (Phase 8): pick a CSV / JSON file, preview it, map
//! source columns onto the target table, set options, run, and show the
//! report.
//!
//! The state is pure. The coordinator wires it as follows:
//!
//! 1. Open: [`ImportDialogState::new`] with the target table (from the schema
//!    cache) and a profile label.
//! 2. Clicks: `render_import_modal(.., on_action)` → [`ImportDialogState::apply`]
//!    returns an [`ImportEffect`] for the coordinator to perform.
//! 3. Typing: while [`ImportDialogState::focused`] is `Some`, feed keystrokes
//!    through [`ImportDialogState::type_text`] / [`ImportDialogState::backspace`]
//!    (or [`ImportDialogState::field_text_mut`]).
//! 4. [`ImportEffect::LoadPreview`]: run [`PreviewRequest::run`] (blocking
//!    file read of the first rows, fine on a background executor) and hand
//!    the result to [`ImportDialogState::apply_preview`].
//! 5. [`ImportEffect::Start`]: run the [`ImportJob`] on a dedicated session
//!    (see `db_core::import::run_import_file`), forwarding
//!    [`ImportEvent`]s into [`ImportDialogState::apply_event`].
//! 6. [`ImportEffect::Cancel`]: the job's cancel flag is already set; the
//!    coordinator may also fire the session's cancel handle.

mod view;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use db_core::driver::DbEngine;
use db_core::import::{
    ColumnMapping, DEFAULT_ERROR_CAP, DateOrder, ErrorPolicy, FormatChoice, ImportOptions,
    ImportPlan, ImportPreview, ImportProgress, ImportReport, ImportTarget, IssueLevel,
    MappingIssue, ResolvedFormat, SourceOptions, TargetType, TextEncoding, ValueSource, auto_map,
    preview_file,
};
use db_core::schema::TableInfo;

pub use view::render_import_modal;

/// Rows read for the preview grid.
pub const PREVIEW_ROWS: usize = 50;

/// Batch size presets offered as chips (`None` = engine default).
pub const BATCH_PRESETS: [Option<usize>; 5] = [None, Some(100), Some(500), Some(1000), Some(5000)];

/// Delimiter chips (`None` = auto-detect).
pub const DELIMITER_CHOICES: [Option<u8>; 5] =
    [None, Some(b','), Some(b';'), Some(b'\t'), Some(b'|')];

/// Address of a text input in the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportField {
    Path,
    NullMarker,
    /// Constant value of mapping row `n`.
    Constant(usize),
}

/// Source of one target column as chosen in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceChoice {
    /// Source column index (preview column order).
    Column(usize),
    /// Omit the column; the server default applies.
    Default,
    Null,
    /// The row's constant text.
    Constant,
}

/// Error policy kind for the chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PolicyKind {
    Abort,
    Skip,
}

/// One editable mapping row (one per target column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingRow {
    pub target: String,
    pub data_type: String,
    pub type_label: String,
    pub nullable: bool,
    pub has_default: bool,
    pub is_primary_key: bool,
    pub choice: SourceChoice,
    pub constant: String,
}

impl MappingRow {
    /// NOT NULL without default.
    pub fn required(&self) -> bool {
        !self.nullable && !self.has_default
    }
}

/// Run lifecycle.
#[derive(Debug, Clone)]
pub enum RunState {
    Idle,
    Running {
        progress: Option<ImportProgress>,
        cancel: Arc<AtomicBool>,
        cancel_requested: bool,
    },
    Finished(Box<ImportReport>),
}

/// Mouse-first actions emitted by [`render_import_modal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportDialogAction {
    Focus(ImportField),
    LoadPreview,
    SetFormat(FormatChoice),
    SetDelimiter(Option<u8>),
    ToggleHeader,
    ToggleEncoding,
    AutoMap,
    /// Open / close the source picker of mapping row `n`.
    TogglePicker(usize),
    ChooseSource {
        row: usize,
        choice: SourceChoice,
    },
    ToggleEmptyAsNull,
    SetDateOrder(DateOrder),
    SetErrorPolicy(PolicyKind),
    SetBatchRows(Option<usize>),
    ToggleDeleteExisting,
    Start,
    CancelRun,
    Close,
}

/// What the coordinator must do after [`ImportDialogState::apply`].
#[derive(Debug, Clone)]
pub enum ImportEffect {
    None,
    LoadPreview(PreviewRequest),
    Start(Box<ImportJob>),
    /// The cancel flag is set; optionally also fire the session cancel handle.
    Cancel,
    Close,
}

/// Inputs for `db_core::import::preview_file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRequest {
    pub path: PathBuf,
    pub options: SourceOptions,
    pub max_rows: usize,
}

impl PreviewRequest {
    /// Blocking: reads the first `max_rows` rows.
    pub fn run(&self) -> Result<ImportPreview, String> {
        preview_file(&self.path, &self.options, self.max_rows).map_err(|e| e.to_string())
    }
}

/// A ready import for the runtime.
#[derive(Debug, Clone)]
pub struct ImportJob {
    pub plan: ImportPlan,
    /// Shared with the dialog; `true` requests cancellation (rollback).
    pub cancel: Arc<AtomicBool>,
}

/// Events from the runtime back to the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportEvent {
    Progress(ImportProgress),
    Finished(ImportReport),
}

/// Pure state of the import dialog.
#[derive(Debug, Clone)]
pub struct ImportDialogState {
    pub profile_label: String,
    pub target: ImportTarget,
    pub path: String,
    pub source: SourceOptions,
    pub preview: Option<ImportPreview>,
    pub preview_error: Option<String>,
    pub preview_loading: bool,
    pub rows: Vec<MappingRow>,
    pub options: ImportOptions,
    pub null_marker: String,
    pub focused: Option<ImportField>,
    pub picker_row: Option<usize>,
    /// Start was clicked once with "delete existing rows" on; the next Start
    /// confirms.
    pub confirm_delete: bool,
    pub run: RunState,
    pub error: Option<String>,
}

impl ImportDialogState {
    pub fn new(profile_label: impl Into<String>, target: ImportTarget) -> Self {
        let rows = target
            .columns
            .iter()
            .map(|c| MappingRow {
                target: c.name.clone(),
                data_type: c.data_type.clone(),
                type_label: TargetType::parse(target.engine, &c.data_type).label(),
                nullable: c.nullable,
                has_default: c.default_expr.is_some(),
                is_primary_key: c.is_primary_key,
                choice: SourceChoice::Default,
                constant: String::new(),
            })
            .collect();
        Self {
            profile_label: profile_label.into(),
            target,
            path: String::new(),
            source: SourceOptions::default(),
            preview: None,
            preview_error: None,
            preview_loading: false,
            rows,
            options: ImportOptions::default(),
            null_marker: String::new(),
            focused: Some(ImportField::Path),
            picker_row: None,
            confirm_delete: false,
            run: RunState::Idle,
            error: None,
        }
    }

    /// Convenience for a table from the schema cache.
    pub fn for_table(
        profile_label: impl Into<String>,
        engine: DbEngine,
        table: &TableInfo,
    ) -> Self {
        Self::new(profile_label, ImportTarget::from_table(engine, table))
    }

    pub fn is_running(&self) -> bool {
        matches!(self.run, RunState::Running { .. })
    }

    /// Source columns of the loaded preview.
    pub fn source_columns(&self) -> &[String] {
        self.preview.as_ref().map_or(&[], |p| p.columns.as_slice())
    }

    // ---- text input -----------------------------------------------------

    /// Mutable text of `field` (`None` while running or out of range).
    pub fn field_text_mut(&mut self, field: ImportField) -> Option<&mut String> {
        if self.is_running() {
            return None;
        }
        self.error = None;
        self.confirm_delete = false;
        match field {
            ImportField::Path => {
                // A different file invalidates the preview and column choices.
                self.invalidate_preview();
                Some(&mut self.path)
            }
            ImportField::NullMarker => Some(&mut self.null_marker),
            ImportField::Constant(i) => self.rows.get_mut(i).map(|r| {
                r.choice = SourceChoice::Constant;
                &mut r.constant
            }),
        }
    }

    /// Insert `text` at the end of the focused field.
    pub fn type_text(&mut self, text: &str) {
        if let Some(f) = self.focused
            && let Some(buf) = self.field_text_mut(f)
        {
            buf.push_str(text);
        }
    }

    /// Delete the last character of the focused field.
    pub fn backspace(&mut self) {
        if let Some(f) = self.focused
            && let Some(buf) = self.field_text_mut(f)
        {
            buf.pop();
        }
    }

    /// Replace the text of `field` (e.g. from a native file picker).
    pub fn set_text(&mut self, field: ImportField, text: impl Into<String>) {
        if let Some(buf) = self.field_text_mut(field) {
            *buf = text.into();
        }
    }

    // ---- actions --------------------------------------------------------

    /// Apply a click. Everything except `CancelRun` is ignored while running.
    pub fn apply(&mut self, action: ImportDialogAction) -> ImportEffect {
        use ImportDialogAction as A;
        if self.is_running() {
            return match action {
                A::CancelRun => self.cancel(),
                _ => ImportEffect::None,
            };
        }
        if !matches!(action, A::Start) {
            self.confirm_delete = false;
        }
        match action {
            A::Focus(f) => {
                self.focused = Some(f);
                if let ImportField::Constant(i) = f
                    && let Some(r) = self.rows.get_mut(i)
                {
                    r.choice = SourceChoice::Constant;
                }
            }
            A::LoadPreview => {
                return self
                    .preview_request()
                    .map_or(ImportEffect::None, ImportEffect::LoadPreview);
            }
            A::SetFormat(f) => {
                self.source.format = f;
                return self.reload();
            }
            A::SetDelimiter(d) => {
                self.source.csv.delimiter = d;
                return self.reload();
            }
            A::ToggleHeader => {
                self.source.csv.has_header = !self.source.csv.has_header;
                return self.reload();
            }
            A::ToggleEncoding => {
                self.source.csv.encoding = match self.source.csv.encoding {
                    TextEncoding::Utf8 => TextEncoding::Windows1252,
                    TextEncoding::Windows1252 => TextEncoding::Utf8,
                };
                return self.reload();
            }
            A::AutoMap => self.auto_map(),
            A::TogglePicker(i) => {
                self.picker_row = if self.picker_row == Some(i) {
                    None
                } else {
                    Some(i)
                };
            }
            A::ChooseSource { row, choice } => {
                if let Some(r) = self.rows.get_mut(row) {
                    r.choice = choice;
                }
                self.picker_row = None;
                self.focused =
                    (choice == SourceChoice::Constant).then_some(ImportField::Constant(row));
            }
            A::ToggleEmptyAsNull => {
                self.options.coerce.empty_as_null = !self.options.coerce.empty_as_null;
            }
            A::SetDateOrder(o) => self.options.coerce.date_order = o,
            A::SetErrorPolicy(PolicyKind::Abort) => self.options.error_policy = ErrorPolicy::Abort,
            A::SetErrorPolicy(PolicyKind::Skip) => {
                self.options.error_policy = ErrorPolicy::SkipInvalid {
                    max_errors_kept: DEFAULT_ERROR_CAP,
                };
            }
            A::SetBatchRows(n) => self.options.batch_rows = n,
            A::ToggleDeleteExisting => self.options.delete_existing = !self.options.delete_existing,
            A::Start => return self.start(),
            A::CancelRun => {}
            A::Close => return ImportEffect::Close,
        }
        ImportEffect::None
    }

    /// Re-read the preview after a reader option changed (when a file is set).
    fn reload(&mut self) -> ImportEffect {
        if self.path.trim().is_empty() {
            return ImportEffect::None;
        }
        self.preview_request()
            .map_or(ImportEffect::None, ImportEffect::LoadPreview)
    }

    /// The preview to read for the current path / reader options.
    pub fn preview_request(&mut self) -> Option<PreviewRequest> {
        let path = self.path.trim();
        if path.is_empty() {
            self.preview_error = Some("Enter a file path".into());
            return None;
        }
        self.preview_loading = true;
        self.preview_error = None;
        Some(PreviewRequest {
            path: PathBuf::from(path),
            options: self.source.clone(),
            max_rows: PREVIEW_ROWS,
        })
    }

    /// Store a preview result. When the source columns changed, the mapping
    /// is re-derived with auto-map.
    pub fn apply_preview(&mut self, result: Result<ImportPreview, String>) {
        self.preview_loading = false;
        match result {
            Ok(p) => {
                let changed = self.source_columns() != p.columns.as_slice();
                self.preview_error = None;
                self.preview = Some(p);
                if changed {
                    self.auto_map();
                }
            }
            Err(e) => {
                self.invalidate_preview();
                self.preview_error = Some(e);
            }
        }
    }

    /// Drop the preview and every source-column choice (constants / NULL stay).
    fn invalidate_preview(&mut self) {
        self.preview = None;
        self.preview_error = None;
        for r in &mut self.rows {
            if matches!(r.choice, SourceChoice::Column(_)) {
                r.choice = SourceChoice::Default;
            }
        }
    }

    /// Re-run auto-map (keeps constants / NULL choices).
    pub fn auto_map(&mut self) {
        let mapped = auto_map(self.source_columns(), &self.target.columns);
        for r in &mut self.rows {
            if matches!(r.choice, SourceChoice::Constant | SourceChoice::Null) {
                continue;
            }
            r.choice = match mapped
                .iter()
                .find(|m| m.target == r.target)
                .map(|m| &m.source)
            {
                Some(ValueSource::Column(i)) => SourceChoice::Column(*i),
                _ => SourceChoice::Default,
            };
        }
    }

    /// Current mapping for the executor.
    pub fn mapping(&self) -> Vec<ColumnMapping> {
        self.rows
            .iter()
            .map(|r| ColumnMapping {
                target: r.target.clone(),
                source: match r.choice {
                    SourceChoice::Column(i) => ValueSource::Column(i),
                    SourceChoice::Default => ValueSource::Default,
                    SourceChoice::Null => ValueSource::Null,
                    SourceChoice::Constant => ValueSource::Constant(r.constant.clone()),
                },
            })
            .collect()
    }

    /// Effective options (NULL marker text folded in).
    pub fn import_options(&self) -> ImportOptions {
        let mut o = self.options.clone();
        o.coerce.null_marker = (!self.null_marker.is_empty()).then(|| self.null_marker.clone());
        o
    }

    /// The plan for the executor (requires a loaded preview).
    pub fn plan(&self) -> Option<ImportPlan> {
        let preview = self.preview.as_ref()?;
        let mut source = self.source.clone();
        // Pin what the preview detected so the run reads the same layout.
        match preview.format {
            ResolvedFormat::Csv { delimiter } => {
                source.format = FormatChoice::Csv;
                source.csv.delimiter = Some(delimiter);
            }
            ResolvedFormat::JsonArray | ResolvedFormat::JsonLines => {
                source.format = FormatChoice::Json
            }
        }
        Some(ImportPlan {
            path: PathBuf::from(self.path.trim()),
            source,
            source_columns: preview.columns.clone(),
            target: self.target.clone(),
            mapping: self.mapping(),
            options: self.import_options(),
        })
    }

    /// Mapping issues of the current plan (empty without a preview).
    pub fn issues(&self) -> Vec<MappingIssue> {
        self.plan().map(|p| p.validate()).unwrap_or_default()
    }

    /// Issues for mapping row `n`'s target column.
    pub fn row_issues(&self, issues: &[MappingIssue], row: usize) -> Vec<MappingIssue> {
        let Some(r) = self.rows.get(row) else {
            return Vec::new();
        };
        issues
            .iter()
            .filter(|i| i.column.as_deref() == Some(r.target.as_str()))
            .cloned()
            .collect()
    }

    /// Whether Start is clickable.
    pub fn can_start(&self) -> bool {
        !self.is_running()
            && self.preview.is_some()
            && !self.preview_loading
            && !self.issues().iter().any(|i| i.level == IssueLevel::Error)
    }

    fn start(&mut self) -> ImportEffect {
        let Some(plan) = self.plan() else {
            self.error = Some("Load a preview first".into());
            return ImportEffect::None;
        };
        let issues = plan.validate();
        if let Some(first) = issues.iter().find(|i| i.level == IssueLevel::Error) {
            self.error = Some(match &first.column {
                Some(c) => format!("{c}: {}", first.message),
                None => first.message.clone(),
            });
            return ImportEffect::None;
        }
        if plan.options.delete_existing && !self.confirm_delete {
            self.confirm_delete = true;
            return ImportEffect::None;
        }
        self.confirm_delete = false;
        self.error = None;
        self.focused = None;
        self.picker_row = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.run = RunState::Running {
            progress: None,
            cancel: Arc::clone(&cancel),
            cancel_requested: false,
        };
        ImportEffect::Start(Box::new(ImportJob { plan, cancel }))
    }

    fn cancel(&mut self) -> ImportEffect {
        if let RunState::Running {
            cancel,
            cancel_requested,
            ..
        } = &mut self.run
        {
            cancel.store(true, Ordering::SeqCst);
            *cancel_requested = true;
            return ImportEffect::Cancel;
        }
        ImportEffect::None
    }

    /// Apply a runtime event (ignored unless running).
    pub fn apply_event(&mut self, event: ImportEvent) {
        match event {
            ImportEvent::Progress(p) => {
                if let RunState::Running { progress, .. } = &mut self.run {
                    *progress = Some(p);
                }
            }
            ImportEvent::Finished(report) => {
                if self.is_running() {
                    self.run = RunState::Finished(Box::new(report));
                }
            }
        }
    }

    /// The finished report, if any.
    pub fn report(&self) -> Option<&ImportReport> {
        match &self.run {
            RunState::Finished(r) => Some(r),
            _ => None,
        }
    }

    /// Label of a row's current source.
    pub fn choice_label(&self, row: &MappingRow) -> String {
        match row.choice {
            SourceChoice::Column(i) => self
                .source_columns()
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("#{}", i + 1)),
            SourceChoice::Default if row.has_default => "(default)".into(),
            SourceChoice::Default => "(skip)".into(),
            SourceChoice::Null => "NULL".into(),
            SourceChoice::Constant => "constant".into(),
        }
    }

    /// Source columns not mapped to any target (shown as skipped).
    pub fn unmapped_source_columns(&self) -> Vec<String> {
        self.source_columns()
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !self
                    .rows
                    .iter()
                    .any(|r| r.choice == SourceChoice::Column(*i))
            })
            .map(|(_, c)| c.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::import::{ImportFailure, ImportOutcome, ImportPhase, SourceRow};
    use db_core::schema::ColumnInfo;

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>, pk: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: ty.into(),
            nullable,
            default_expr: default.map(str::to_string),
            is_primary_key: pk,
            ordinal: 0,
            privileges: None,
        }
    }

    fn state() -> ImportDialogState {
        ImportDialogState::new(
            "local pg",
            ImportTarget {
                engine: DbEngine::Postgres,
                schema: Some("public".into()),
                table: "people".into(),
                columns: vec![
                    col("id", "integer", false, None, true),
                    col("full_name", "text", false, None, false),
                    col("born", "date", true, None, false),
                    col("status", "text", false, Some("'new'"), false),
                ],
            },
        )
    }

    fn preview(cols: &[&str]) -> ImportPreview {
        ImportPreview {
            format: ResolvedFormat::Csv { delimiter: b';' },
            columns: cols.iter().map(|c| c.to_string()).collect(),
            rows: vec![SourceRow {
                row: 1,
                cells: cols.iter().map(|_| Some("x".into())).collect(),
            }],
            problems: Vec::new(),
            total_bytes: Some(100),
            truncated: false,
        }
    }

    fn progress(rows: u64) -> ImportProgress {
        ImportProgress {
            phase: ImportPhase::Inserting,
            rows_read: rows,
            rows_inserted: rows,
            rows_skipped: 0,
            bytes_read: 10,
            total_bytes: Some(100),
        }
    }

    #[test]
    fn new_state_builds_rows_with_types() {
        let s = state();
        assert_eq!(s.rows.len(), 4);
        assert_eq!(s.rows[0].type_label, "integer");
        assert!(s.rows[1].required());
        assert!(!s.rows[3].required());
        assert_eq!(s.focused, Some(ImportField::Path));
        assert_eq!(s.choice_label(&s.rows[3]), "(default)");
        assert_eq!(s.choice_label(&s.rows[2]), "(skip)");
    }

    #[test]
    fn typing_path_and_preview_request() {
        let mut s = state();
        assert!(matches!(
            s.apply(ImportDialogAction::LoadPreview),
            ImportEffect::None
        ));
        assert!(s.preview_error.is_some());
        s.type_text("/tmp/a.csvx");
        s.backspace();
        assert_eq!(s.path, "/tmp/a.csv");
        match s.apply(ImportDialogAction::LoadPreview) {
            ImportEffect::LoadPreview(req) => {
                assert_eq!(req.path, PathBuf::from("/tmp/a.csv"));
                assert_eq!(req.max_rows, PREVIEW_ROWS);
            }
            other => panic!("{other:?}"),
        }
        assert!(s.preview_loading);
        // Reader option changes re-request the preview.
        assert!(
            matches!(s.apply(ImportDialogAction::SetDelimiter(Some(b';'))), ImportEffect::LoadPreview(r) if r.options.csv.delimiter == Some(b';'))
        );
        assert!(
            matches!(s.apply(ImportDialogAction::ToggleHeader), ImportEffect::LoadPreview(r) if !r.options.csv.has_header)
        );
        assert!(
            matches!(s.apply(ImportDialogAction::ToggleEncoding), ImportEffect::LoadPreview(r) if r.options.csv.encoding == TextEncoding::Windows1252)
        );
    }

    #[test]
    fn preview_auto_maps_and_issues_drive_start() {
        let mut s = state();
        s.path = "/tmp/people.csv".into();
        s.apply_preview(Ok(preview(&["ID", "Full Name", "extra"])));
        assert_eq!(s.rows[0].choice, SourceChoice::Column(0));
        assert_eq!(s.rows[1].choice, SourceChoice::Column(1));
        assert_eq!(s.rows[2].choice, SourceChoice::Default);
        assert_eq!(s.unmapped_source_columns(), ["extra"]);
        assert!(s.can_start());

        // Unmap a required column → error blocks Start.
        s.apply(ImportDialogAction::ChooseSource {
            row: 1,
            choice: SourceChoice::Default,
        });
        assert!(!s.can_start());
        let issues = s.issues();
        assert_eq!(s.row_issues(&issues, 1).len(), 1);
        assert!(matches!(
            s.apply(ImportDialogAction::Start),
            ImportEffect::None
        ));
        assert!(s.error.as_deref().unwrap().contains("full_name"));

        // Constant fixes it; typing goes into the constant.
        s.apply(ImportDialogAction::ChooseSource {
            row: 1,
            choice: SourceChoice::Constant,
        });
        assert_eq!(s.focused, Some(ImportField::Constant(1)));
        s.type_text("anon");
        assert_eq!(s.rows[1].constant, "anon");
        assert!(s.can_start());

        // Re-preview with the same columns keeps manual choices.
        s.apply_preview(Ok(preview(&["ID", "Full Name", "extra"])));
        assert_eq!(s.rows[1].choice, SourceChoice::Constant);

        // Failed preview drops column choices but keeps constants.
        s.apply_preview(Err("boom".into()));
        assert_eq!(s.rows[0].choice, SourceChoice::Default);
        assert_eq!(s.rows[1].choice, SourceChoice::Constant);
        assert!(!s.can_start());
    }

    #[test]
    fn plan_pins_detected_format_and_options() {
        let mut s = state();
        s.path = " /tmp/people.csv ".into();
        s.apply_preview(Ok(preview(&["id", "full_name"])));
        s.null_marker = "\\N".into();
        s.apply(ImportDialogAction::SetErrorPolicy(PolicyKind::Skip));
        s.apply(ImportDialogAction::SetBatchRows(Some(500)));
        s.apply(ImportDialogAction::ToggleEmptyAsNull);
        s.apply(ImportDialogAction::SetDateOrder(DateOrder::DayFirst));
        let plan = s.plan().unwrap();
        assert_eq!(plan.path, PathBuf::from("/tmp/people.csv"));
        assert_eq!(plan.source.format, FormatChoice::Csv);
        assert_eq!(plan.source.csv.delimiter, Some(b';'));
        assert_eq!(plan.options.coerce.null_marker.as_deref(), Some("\\N"));
        assert!(!plan.options.coerce.empty_as_null);
        assert_eq!(plan.options.coerce.date_order, DateOrder::DayFirst);
        assert_eq!(plan.options.batch_rows, Some(500));
        assert!(matches!(
            plan.options.error_policy,
            ErrorPolicy::SkipInvalid { .. }
        ));
        assert_eq!(plan.mapping[0].source, ValueSource::Column(0));
        assert_eq!(plan.mapping[3].source, ValueSource::Default);
    }

    #[test]
    fn start_progress_cancel_finish() {
        let mut s = state();
        s.path = "/tmp/p.csv".into();
        s.apply_preview(Ok(preview(&["id", "full_name"])));
        let job = match s.apply(ImportDialogAction::Start) {
            ImportEffect::Start(job) => job,
            other => panic!("{other:?}"),
        };
        assert!(s.is_running());
        assert_eq!(job.plan.target.table, "people");
        // Everything but cancel is ignored while running.
        assert!(matches!(
            s.apply(ImportDialogAction::Close),
            ImportEffect::None
        ));
        assert!(s.field_text_mut(ImportField::Path).is_none());
        s.apply_event(ImportEvent::Progress(progress(10)));
        assert!(matches!(&s.run, RunState::Running { progress: Some(p), .. } if p.rows_read == 10));
        assert!(matches!(
            s.apply(ImportDialogAction::CancelRun),
            ImportEffect::Cancel
        ));
        assert!(job.cancel.load(Ordering::SeqCst));
        let report = ImportReport {
            outcome: ImportOutcome::Cancelled,
            rows_read: 10,
            rows_inserted: 10,
            rows_skipped: 0,
            batches: 1,
            errors: Vec::new(),
            errors_total: 0,
            deleted_existing: None,
            warnings: Vec::new(),
            rollback_error: None,
            elapsed_ms: 5,
        };
        s.apply_event(ImportEvent::Finished(report.clone()));
        assert_eq!(s.report(), Some(&report));
        // Stale progress after finish is ignored.
        s.apply_event(ImportEvent::Progress(progress(20)));
        assert_eq!(s.report(), Some(&report));
        // A new run can start again.
        assert!(matches!(
            s.apply(ImportDialogAction::Start),
            ImportEffect::Start(_)
        ));
        s.apply_event(ImportEvent::Finished(ImportReport {
            outcome: ImportOutcome::Failed(ImportFailure::Read("x".into())),
            ..report
        }));
        assert!(!s.report().unwrap().committed());
        assert!(matches!(
            s.apply(ImportDialogAction::Close),
            ImportEffect::Close
        ));
    }

    #[test]
    fn delete_existing_needs_second_click() {
        let mut s = state();
        s.path = "/tmp/p.csv".into();
        s.apply_preview(Ok(preview(&["id", "full_name"])));
        s.apply(ImportDialogAction::ToggleDeleteExisting);
        assert!(matches!(
            s.apply(ImportDialogAction::Start),
            ImportEffect::None
        ));
        assert!(s.confirm_delete);
        // Any other action disarms the confirmation.
        s.apply(ImportDialogAction::AutoMap);
        assert!(!s.confirm_delete);
        assert!(matches!(
            s.apply(ImportDialogAction::Start),
            ImportEffect::None
        ));
        match s.apply(ImportDialogAction::Start) {
            ImportEffect::Start(job) => assert!(job.plan.options.delete_existing),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn picker_toggles() {
        let mut s = state();
        s.apply(ImportDialogAction::TogglePicker(2));
        assert_eq!(s.picker_row, Some(2));
        s.apply(ImportDialogAction::TogglePicker(2));
        assert_eq!(s.picker_row, None);
        s.apply(ImportDialogAction::TogglePicker(1));
        s.apply(ImportDialogAction::ChooseSource {
            row: 1,
            choice: SourceChoice::Null,
        });
        assert_eq!(s.picker_row, None);
        assert_eq!(s.rows[1].choice, SourceChoice::Null);
        assert_eq!(s.focused, None);
    }

    #[test]
    fn preview_request_reads_real_file() {
        let path =
            std::env::temp_dir().join(format!("invoke_db_import_ui_{}.csv", std::process::id()));
        std::fs::write(&path, "id,full_name\n1,Ann\n").unwrap();
        let mut s = state();
        s.path = path.display().to_string();
        let req = s.preview_request().unwrap();
        s.apply_preview(req.run());
        let _ = std::fs::remove_file(&path);
        assert_eq!(s.source_columns(), ["id", "full_name"]);
        assert!(s.can_start());
    }
}
