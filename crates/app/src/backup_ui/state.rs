//! Pure state + reducer for the backup / restore dialog.
//!
//! Flow (coordinator side):
//! 1. `BackupDialogState::new(..)`, then run [`BackupDialogState::initial_effect`].
//! 2. Feed clicks to [`BackupDialogState::handle_action`] and keystrokes to
//!    [`BackupDialogState::type_text`] / [`BackupDialogState::backspace`]; run
//!    the returned [`BackupDialogEffect`]s.
//! 3. `DetectTool` → [`detect_tool_blocking`] on a blocking thread →
//!    [`BackupDialogState::apply_tool_detected`].
//! 4. `Start` → [`BackupDialogState::prepare_run`] (with the profile config,
//!    endpoint already rewritten for SSH, and credentials) → run
//!    `db_core::backup::run_job` on a blocking thread, forwarding each event to
//!    [`BackupDialogState::apply_event`] and the result to
//!    [`BackupDialogState::apply_finished`].
//! 5. `Cancel` → `CancelToken::cancel()` on the running job's token.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use db_core::backup::{
    BackupContent, BackupError, BackupEvent, BackupJob, BackupOptions, BackupOutcome,
    BackupProgress, BackupReport, BackupRequest, ClientFlavor, ConnectionTarget, LogLevel, LogLine,
    LogStream, PgDumpFormat, RestoreOptions, RestoreRequest, TableRef, ToolKind, ToolSource,
    ToolVersion, detect_pg_dump_format, discover_tool, probe_tool_version, version_warning,
};
use db_core::driver::{ConnectionConfig, Credentials, DbEngine};

/// Lines kept in the dialog's scrolling log.
pub const UI_LOG_CAP: usize = 2_000;
/// Log lines visible at once in the modal.
pub const LOG_VISIBLE_LINES: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupMode {
    Backup,
    Restore,
}

/// Text fields the coordinator feeds keystrokes into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupField {
    OutputPath,
    InputPath,
    TargetDatabase,
    IncludeSchemas,
    ExcludeSchemas,
    IncludeTables,
    ExcludeTables,
    /// Override path of the tool required by the current mode / format.
    ToolPath,
}

impl BackupField {
    pub const fn label(self) -> &'static str {
        match self {
            Self::OutputPath => "OUTPUT FILE",
            Self::InputPath => "BACKUP FILE",
            Self::TargetDatabase => "TARGET DATABASE",
            Self::IncludeSchemas => "INCLUDE SCHEMAS",
            Self::ExcludeSchemas => "EXCLUDE SCHEMAS",
            Self::IncludeTables => "INCLUDE TABLES",
            Self::ExcludeTables => "EXCLUDE TABLES",
            Self::ToolPath => "TOOL PATH OVERRIDE",
        }
    }

    pub const fn placeholder(self) -> &'static str {
        match self {
            Self::OutputPath => "backup.sql",
            Self::InputPath => "path to .sql / .dump",
            Self::TargetDatabase => "database name",
            Self::IncludeSchemas | Self::ExcludeSchemas => "comma separated, e.g. public, sales",
            Self::IncludeTables | Self::ExcludeTables => "comma separated, e.g. orders, app.users",
            Self::ToolPath => "auto (settings › IDB_* env › PATH)",
        }
    }
}

/// Boolean options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupToggle {
    PgNoOwner,
    PgNoPrivileges,
    MySqlSingleTransaction,
    MySqlRoutines,
    MySqlTriggers,
    MySqlEvents,
    MySqlNoTablespaces,
    StopOnError,
    SingleTransaction,
    PgClean,
    PgIfExists,
    RestoreNoOwner,
    RestoreNoPrivileges,
}

impl BackupToggle {
    pub const fn label(self) -> &'static str {
        match self {
            Self::PgNoOwner | Self::RestoreNoOwner => "No owner",
            Self::PgNoPrivileges | Self::RestoreNoPrivileges => "No privileges",
            Self::MySqlSingleTransaction => "Single transaction",
            Self::MySqlRoutines => "Routines",
            Self::MySqlTriggers => "Triggers",
            Self::MySqlEvents => "Events",
            Self::MySqlNoTablespaces => "No tablespaces",
            Self::StopOnError => "Stop on first error",
            Self::SingleTransaction => "Single transaction",
            Self::PgClean => "Clean (drop objects first)",
            Self::PgIfExists => "IF EXISTS",
        }
    }
}

/// Dialog stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialogStage {
    Editing,
    /// Restore requested: waiting for the explicit destructive confirmation.
    ConfirmRestore,
    Running,
    Finished,
}

/// A located + probed tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedTool {
    pub kind: ToolKind,
    pub path: PathBuf,
    pub source: ToolSource,
    pub version: Option<ToolVersion>,
    pub warning: Option<String>,
}

impl DetectedTool {
    pub fn flavor(&self) -> ClientFlavor {
        self.version
            .as_ref()
            .map(|v| v.flavor)
            .unwrap_or(match self.kind.engine() {
                DbEngine::Postgres => ClientFlavor::Postgres,
                _ => ClientFlavor::MySql,
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolStatus {
    #[default]
    Unknown,
    Detecting,
    Found(DetectedTool),
    Missing(String),
}

/// Finished-job summary shown in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupResultSummary {
    pub outcome: BackupOutcome,
    pub exit_code: Option<i32>,
    pub duration: Duration,
    pub bytes: u64,
    pub objects_done: u64,
    pub output_path: Option<PathBuf>,
    pub errors: Vec<String>,
}

/// Effects the coordinator executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupDialogEffect {
    /// Run [`detect_tool_blocking`] off the UI thread, then `apply_tool_detected`.
    DetectTool {
        kind: ToolKind,
        explicit: Option<PathBuf>,
        server_version: Option<String>,
    },
    /// Call [`BackupDialogState::prepare_run`] and spawn the runner.
    Start,
    /// Cancel the running job's `CancelToken`.
    Cancel,
    /// Close the modal.
    Close,
}

/// Mouse actions emitted by `render_backup_modal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackupDialogAction {
    SetMode(BackupMode),
    SetContent(BackupContent),
    SetBackupFormat(PgDumpFormat),
    SetRestoreFormat(PgDumpFormat),
    Toggle(BackupToggle),
    Focus(BackupField),
    DetectTool,
    /// Backup: start. Restore: go to the confirmation step.
    Start,
    /// Destructive restore confirmed.
    ConfirmRestore,
    /// Leave confirmation / result and edit again.
    BackToEdit,
    /// Running: cancel the job. Otherwise: close.
    Cancel,
    Close,
    /// Scroll the log by N lines (positive = older lines).
    ScrollLog(i32),
}

/// Everything the coordinator needs to spawn the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRunSpec {
    pub job: BackupJob,
    pub program: PathBuf,
    pub flavor: ClientFlavor,
}

/// Backup / restore dialog state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDialogState {
    pub engine: DbEngine,
    pub profile_name: String,
    pub profile_database: String,
    pub mode: BackupMode,
    pub stage: DialogStage,
    pub focused: Option<BackupField>,

    pub backup: BackupOptions,
    pub output_path: String,
    pub include_schemas: String,
    pub exclude_schemas: String,
    pub include_tables: String,
    pub exclude_tables: String,

    pub restore: RestoreOptions,
    pub input_path: String,
    pub target_database: String,

    pub tool_overrides: BTreeMap<ToolKind, String>,
    pub tools: BTreeMap<ToolKind, ToolStatus>,
    pub server_version: Option<String>,

    pub progress: Option<BackupProgress>,
    pub log: VecDeque<LogLine>,
    /// Lines scrolled up from the tail (0 = follow the newest line).
    pub log_scroll: usize,
    pub result: Option<BackupResultSummary>,
    pub error: Option<String>,
    pub cancel_requested: bool,
}

/// `YYYYMMDD_HHMMSS` (UTC) for default file names.
pub fn utc_stamp(now: std::time::SystemTime) -> String {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}_{:02}{:02}{:02}",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

fn sanitize_stem(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('_');
    if s.is_empty() {
        "backup".into()
    } else {
        s.to_string()
    }
}

fn split_list(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn swap_extension(path: &mut String, from: &str, to: &str) {
    let lower = path.to_ascii_lowercase();
    let from = format!(".{from}");
    if lower.ends_with(&from) {
        path.truncate(path.len() - from.len());
        path.push('.');
        path.push_str(to);
    }
}

/// Discover + probe a tool (blocking; run off the UI thread).
pub fn detect_tool_blocking(
    kind: ToolKind,
    explicit: Option<&Path>,
    server_version: Option<&str>,
) -> Result<DetectedTool, String> {
    let found = discover_tool(kind, explicit).map_err(|e| e.to_string())?;
    let (version, mut warning) = match probe_tool_version(&found.path) {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(format!("version check failed: {e}"))),
    };
    if let (Some(v), Some(server)) = (&version, server_version) {
        warning = warning.or_else(|| version_warning(kind, v, server));
    }
    Ok(DetectedTool {
        kind,
        path: found.path,
        source: found.source,
        version,
        warning,
    })
}

impl BackupDialogState {
    /// Open the dialog for a profile. `now` only names the default file.
    pub fn new(
        profile_name: impl Into<String>,
        config: &ConnectionConfig,
        mode: BackupMode,
        now: std::time::SystemTime,
    ) -> Self {
        let backup = BackupOptions::default();
        let ext = match config.engine {
            DbEngine::Postgres => backup.pg_format.extension(),
            _ => "sql",
        };
        let output_path = format!(
            "{}_{}.{ext}",
            sanitize_stem(&config.database),
            utc_stamp(now)
        );
        Self {
            engine: config.engine,
            profile_name: profile_name.into(),
            profile_database: config.database.clone(),
            mode,
            stage: DialogStage::Editing,
            focused: None,
            backup,
            output_path,
            include_schemas: String::new(),
            exclude_schemas: String::new(),
            include_tables: String::new(),
            exclude_tables: String::new(),
            restore: RestoreOptions::default(),
            input_path: String::new(),
            target_database: config.database.clone(),
            tool_overrides: BTreeMap::new(),
            tools: BTreeMap::new(),
            server_version: None,
            progress: None,
            log: VecDeque::new(),
            log_scroll: 0,
            result: None,
            error: None,
            cancel_requested: false,
        }
    }

    /// Effect to run right after opening (detect the required tool).
    pub fn initial_effect(&mut self) -> Option<BackupDialogEffect> {
        self.detect_effect_if_unknown()
    }

    pub fn is_running(&self) -> bool {
        self.stage == DialogStage::Running
    }

    fn editable(&self) -> bool {
        self.stage == DialogStage::Editing
    }

    /// Tool required by the current mode / format.
    pub fn required_tool(&self) -> Option<ToolKind> {
        match self.mode {
            BackupMode::Backup => ToolKind::for_backup(self.engine).ok(),
            BackupMode::Restore => ToolKind::for_restore(self.engine, self.restore.pg_format).ok(),
        }
    }

    pub fn tool_status(&self) -> ToolStatus {
        self.required_tool()
            .and_then(|k| self.tools.get(&k).cloned())
            .unwrap_or_default()
    }

    fn tool_override(&self, kind: ToolKind) -> Option<PathBuf> {
        self.tool_overrides
            .get(&kind)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn detect_effect(&mut self) -> Option<BackupDialogEffect> {
        let kind = self.required_tool()?;
        self.tools.insert(kind, ToolStatus::Detecting);
        Some(BackupDialogEffect::DetectTool {
            kind,
            explicit: self.tool_override(kind),
            server_version: self.server_version.clone(),
        })
    }

    fn detect_effect_if_unknown(&mut self) -> Option<BackupDialogEffect> {
        let kind = self.required_tool()?;
        match self.tools.get(&kind) {
            None | Some(ToolStatus::Unknown) => self.detect_effect(),
            _ => None,
        }
    }

    /// Text fields shown for the current mode / engine (in display order).
    pub fn visible_fields(&self) -> Vec<BackupField> {
        let mut fields = Vec::new();
        match self.mode {
            BackupMode::Backup => {
                if self.engine == DbEngine::Postgres {
                    fields.push(BackupField::IncludeSchemas);
                    fields.push(BackupField::ExcludeSchemas);
                }
                fields.push(BackupField::IncludeTables);
                fields.push(BackupField::ExcludeTables);
                fields.push(BackupField::OutputPath);
            }
            BackupMode::Restore => {
                fields.push(BackupField::InputPath);
                fields.push(BackupField::TargetDatabase);
            }
        }
        fields.push(BackupField::ToolPath);
        fields
    }

    /// Toggles shown for the current mode / engine / format.
    pub fn visible_toggles(&self) -> Vec<BackupToggle> {
        use BackupToggle::*;
        match (self.mode, self.engine) {
            (BackupMode::Backup, DbEngine::Postgres) => vec![PgNoOwner, PgNoPrivileges],
            (BackupMode::Backup, _) => vec![
                MySqlSingleTransaction,
                MySqlRoutines,
                MySqlTriggers,
                MySqlEvents,
                MySqlNoTablespaces,
            ],
            (BackupMode::Restore, DbEngine::Postgres) => match self.restore.pg_format {
                PgDumpFormat::Plain => vec![StopOnError, SingleTransaction],
                PgDumpFormat::Custom => vec![
                    StopOnError,
                    SingleTransaction,
                    PgClean,
                    PgIfExists,
                    RestoreNoOwner,
                    RestoreNoPrivileges,
                ],
            },
            (BackupMode::Restore, _) => vec![StopOnError],
        }
    }

    pub fn toggle_value(&self, t: BackupToggle) -> bool {
        use BackupToggle::*;
        match t {
            PgNoOwner => self.backup.pg_no_owner,
            PgNoPrivileges => self.backup.pg_no_privileges,
            MySqlSingleTransaction => self.backup.mysql_single_transaction,
            MySqlRoutines => self.backup.mysql_routines,
            MySqlTriggers => self.backup.mysql_triggers,
            MySqlEvents => self.backup.mysql_events,
            MySqlNoTablespaces => self.backup.mysql_no_tablespaces,
            StopOnError => self.restore.stop_on_error,
            SingleTransaction => self.restore.single_transaction,
            PgClean => self.restore.pg_clean,
            PgIfExists => self.restore.pg_if_exists,
            RestoreNoOwner => self.restore.pg_no_owner,
            RestoreNoPrivileges => self.restore.pg_no_privileges,
        }
    }

    /// `IF EXISTS` only makes sense together with `Clean`.
    pub fn toggle_enabled(&self, t: BackupToggle) -> bool {
        self.editable() && (t != BackupToggle::PgIfExists || self.restore.pg_clean)
    }

    fn toggle_mut(&mut self, t: BackupToggle) -> &mut bool {
        use BackupToggle::*;
        match t {
            PgNoOwner => &mut self.backup.pg_no_owner,
            PgNoPrivileges => &mut self.backup.pg_no_privileges,
            MySqlSingleTransaction => &mut self.backup.mysql_single_transaction,
            MySqlRoutines => &mut self.backup.mysql_routines,
            MySqlTriggers => &mut self.backup.mysql_triggers,
            MySqlEvents => &mut self.backup.mysql_events,
            MySqlNoTablespaces => &mut self.backup.mysql_no_tablespaces,
            StopOnError => &mut self.restore.stop_on_error,
            SingleTransaction => &mut self.restore.single_transaction,
            PgClean => &mut self.restore.pg_clean,
            PgIfExists => &mut self.restore.pg_if_exists,
            RestoreNoOwner => &mut self.restore.pg_no_owner,
            RestoreNoPrivileges => &mut self.restore.pg_no_privileges,
        }
    }

    pub fn field_text(&self, field: BackupField) -> &str {
        match field {
            BackupField::OutputPath => &self.output_path,
            BackupField::InputPath => &self.input_path,
            BackupField::TargetDatabase => &self.target_database,
            BackupField::IncludeSchemas => &self.include_schemas,
            BackupField::ExcludeSchemas => &self.exclude_schemas,
            BackupField::IncludeTables => &self.include_tables,
            BackupField::ExcludeTables => &self.exclude_tables,
            BackupField::ToolPath => self
                .required_tool()
                .and_then(|k| self.tool_overrides.get(&k))
                .map_or("", String::as_str),
        }
    }

    fn field_text_mut(&mut self, field: BackupField) -> Option<&mut String> {
        Some(match field {
            BackupField::OutputPath => &mut self.output_path,
            BackupField::InputPath => &mut self.input_path,
            BackupField::TargetDatabase => &mut self.target_database,
            BackupField::IncludeSchemas => &mut self.include_schemas,
            BackupField::ExcludeSchemas => &mut self.exclude_schemas,
            BackupField::IncludeTables => &mut self.include_tables,
            BackupField::ExcludeTables => &mut self.exclude_tables,
            BackupField::ToolPath => {
                let kind = self.required_tool()?;
                self.tool_overrides.entry(kind).or_default()
            }
        })
    }

    /// Append typed text to the focused field (ignored while not editing).
    pub fn type_text(&mut self, text: &str) {
        if !self.editable() {
            return;
        }
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if let Some(field) = self.focused
            && let Some(s) = self.field_text_mut(field)
        {
            s.push_str(&clean);
            self.error = None;
        }
    }

    pub fn backspace(&mut self) {
        if !self.editable() {
            return;
        }
        if let Some(field) = self.focused
            && let Some(s) = self.field_text_mut(field)
        {
            s.pop();
        }
    }

    /// Replace a field (e.g. from a native file picker).
    pub fn set_field(&mut self, field: BackupField, value: impl Into<String>) {
        if let Some(s) = self.field_text_mut(field) {
            *s = value.into();
        }
        self.error = None;
    }

    /// Server version (`SHOW server_version` / `SELECT VERSION()`) for the
    /// client-older-than-server warning.
    pub fn set_server_version(&mut self, version: impl Into<String>) {
        let version = version.into();
        for status in self.tools.values_mut() {
            if let ToolStatus::Found(tool) = status
                && let Some(v) = &tool.version
                && tool.warning.is_none()
            {
                tool.warning = version_warning(tool.kind, v, &version);
            }
        }
        self.server_version = Some(version);
    }

    /// Restore: switch to `Custom` when the input file has the `PGDMP` magic
    /// (and back to `Plain` otherwise). Returns the detected format.
    pub fn autodetect_restore_format(&mut self) -> Option<PgDumpFormat> {
        if self.engine != DbEngine::Postgres || self.input_path.trim().is_empty() {
            return None;
        }
        let format = detect_pg_dump_format(Path::new(self.input_path.trim())).ok()?;
        self.restore.pg_format = format;
        Some(format)
    }

    fn validate_for_start(&self) -> Result<(), String> {
        match self.mode {
            BackupMode::Backup => {
                if self.output_path.trim().is_empty() {
                    return Err("Choose an output file".into());
                }
            }
            BackupMode::Restore => {
                let input = self.input_path.trim();
                if input.is_empty() {
                    return Err("Choose the backup file to restore".into());
                }
                if !Path::new(input).is_file() {
                    return Err(format!("File not found: {input}"));
                }
                if self.target_database.trim().is_empty() {
                    return Err("Enter the target database".into());
                }
            }
        }
        match self.tool_status() {
            ToolStatus::Found(_) => Ok(()),
            ToolStatus::Missing(e) => Err(e),
            ToolStatus::Detecting => Err("Still detecting the client tool…".into()),
            ToolStatus::Unknown => Err("Client tool not detected yet".into()),
        }
    }

    /// Mouse action reducer.
    pub fn handle_action(&mut self, action: BackupDialogAction) -> Option<BackupDialogEffect> {
        use BackupDialogAction as A;
        match action {
            A::Cancel if self.is_running() => {
                if self.cancel_requested {
                    return None;
                }
                self.cancel_requested = true;
                return Some(BackupDialogEffect::Cancel);
            }
            A::Cancel | A::Close => {
                if self.is_running() {
                    return None; // cancel first
                }
                return Some(BackupDialogEffect::Close);
            }
            A::ScrollLog(delta) => {
                let max = self.log.len().saturating_sub(LOG_VISIBLE_LINES);
                let next = self.log_scroll as i64 + i64::from(delta);
                self.log_scroll = next.clamp(0, max as i64) as usize;
                return None;
            }
            A::BackToEdit => {
                if matches!(
                    self.stage,
                    DialogStage::ConfirmRestore | DialogStage::Finished
                ) {
                    self.stage = DialogStage::Editing;
                }
                return None;
            }
            A::ConfirmRestore => {
                if self.stage != DialogStage::ConfirmRestore {
                    return None;
                }
                return match self.validate_for_start() {
                    Ok(()) => Some(BackupDialogEffect::Start),
                    Err(e) => {
                        self.error = Some(e);
                        self.stage = DialogStage::Editing;
                        None
                    }
                };
            }
            _ => {}
        }
        if !self.editable() {
            return None;
        }
        match action {
            A::SetMode(mode) => {
                self.mode = mode;
                self.focused = None;
                self.error = None;
                self.detect_effect_if_unknown()
            }
            A::SetContent(content) => {
                self.backup.content = content;
                None
            }
            A::SetBackupFormat(format) => {
                let old = self.backup.pg_format;
                self.backup.pg_format = format;
                swap_extension(&mut self.output_path, old.extension(), format.extension());
                None
            }
            A::SetRestoreFormat(format) => {
                self.restore.pg_format = format;
                self.detect_effect_if_unknown()
            }
            A::Toggle(t) => {
                if self.toggle_enabled(t) {
                    let v = self.toggle_mut(t);
                    *v = !*v;
                }
                None
            }
            A::Focus(field) => {
                let leaving_tool_path =
                    self.focused == Some(BackupField::ToolPath) && field != BackupField::ToolPath;
                let leaving_input =
                    self.focused == Some(BackupField::InputPath) && field != BackupField::InputPath;
                self.focused = Some(field);
                if leaving_input {
                    self.autodetect_restore_format();
                }
                if leaving_tool_path {
                    return self.detect_effect();
                }
                self.detect_effect_if_unknown()
            }
            A::DetectTool => {
                self.focused = None;
                self.detect_effect()
            }
            A::Start => {
                self.focused = None;
                if self.mode == BackupMode::Restore {
                    self.autodetect_restore_format();
                }
                if let Some(effect) = self.detect_effect_if_unknown() {
                    return Some(effect);
                }
                match self.validate_for_start() {
                    Err(e) => {
                        self.error = Some(e);
                        None
                    }
                    Ok(()) => match self.mode {
                        BackupMode::Backup => Some(BackupDialogEffect::Start),
                        BackupMode::Restore => {
                            self.error = None;
                            self.stage = DialogStage::ConfirmRestore;
                            None
                        }
                    },
                }
            }
            A::Cancel | A::Close | A::ScrollLog(_) | A::BackToEdit | A::ConfirmRestore => None,
        }
    }

    /// Result of a `DetectTool` effect.
    pub fn apply_tool_detected(&mut self, kind: ToolKind, result: Result<DetectedTool, String>) {
        let status = match result {
            Ok(tool) => ToolStatus::Found(tool),
            Err(e) => ToolStatus::Missing(e),
        };
        self.tools.insert(kind, status);
    }

    /// Build the job from the profile (endpoint already rewritten to the SSH
    /// forward when tunnelled) + dialog; on success the dialog is `Running`.
    pub fn prepare_run(
        &mut self,
        config: &ConnectionConfig,
        credentials: &Credentials,
    ) -> Result<BackupRunSpec, String> {
        let result = self.build_run_spec(config, credentials);
        match &result {
            Ok(_) => {
                self.stage = DialogStage::Running;
                self.focused = None;
                self.progress = Some(BackupProgress::default());
                self.log.clear();
                self.log_scroll = 0;
                self.result = None;
                self.error = None;
                self.cancel_requested = false;
            }
            Err(e) => {
                self.stage = DialogStage::Editing;
                self.error = Some(e.clone());
            }
        }
        result
    }

    fn build_run_spec(
        &self,
        config: &ConnectionConfig,
        credentials: &Credentials,
    ) -> Result<BackupRunSpec, String> {
        self.validate_for_start()?;
        let ToolStatus::Found(tool) = self.tool_status() else {
            return Err("Client tool not found".into());
        };
        let job = self.build_job(config, credentials)?;
        Ok(BackupRunSpec {
            job,
            program: tool.path.clone(),
            flavor: tool.flavor(),
        })
    }

    /// Request built from profile + dialog fields (no tool needed).
    pub fn build_job(
        &self,
        config: &ConnectionConfig,
        credentials: &Credentials,
    ) -> Result<BackupJob, String> {
        let target =
            ConnectionTarget::from_config(config, credentials).map_err(|e| e.to_string())?;
        match self.mode {
            BackupMode::Backup => {
                let tables = |raw: &str| -> Vec<TableRef> {
                    split_list(raw)
                        .iter()
                        .filter_map(|s| TableRef::parse(s))
                        .collect()
                };
                let mut options = self.backup.clone();
                options.include_schemas = split_list(&self.include_schemas);
                options.exclude_schemas = split_list(&self.exclude_schemas);
                options.include_tables = tables(&self.include_tables);
                options.exclude_tables = tables(&self.exclude_tables);
                let output = self.output_path.trim();
                if output.is_empty() {
                    return Err("Choose an output file".into());
                }
                let expected_objects = (!options.include_tables.is_empty())
                    .then_some(options.include_tables.len() as u64);
                Ok(BackupJob::Backup(BackupRequest {
                    target,
                    options,
                    output_path: PathBuf::from(output),
                    expected_objects,
                    estimated_bytes: None,
                }))
            }
            BackupMode::Restore => {
                let input = self.input_path.trim();
                let database = self.target_database.trim();
                if input.is_empty() || database.is_empty() {
                    return Err("Backup file and target database are required".into());
                }
                Ok(BackupJob::Restore(RestoreRequest {
                    target: target.with_database(database),
                    input_path: PathBuf::from(input),
                    options: self.restore.clone(),
                    expected_objects: None,
                }))
            }
        }
    }

    /// Streamed runner event.
    pub fn apply_event(&mut self, event: BackupEvent) {
        match event {
            BackupEvent::Progress(p) => self.progress = Some(p),
            BackupEvent::Log(line) => self.push_log(line),
        }
    }

    fn push_log(&mut self, line: LogLine) {
        if self.log.len() >= UI_LOG_CAP {
            self.log.pop_front();
        } else if self.log_scroll > 0 {
            // keep the user's view anchored while new lines arrive
            self.log_scroll += 1;
        }
        self.log.push_back(line);
        let max = self.log.len().saturating_sub(LOG_VISIBLE_LINES);
        self.log_scroll = self.log_scroll.min(max);
    }

    /// Runner finished (`run_job` result).
    pub fn apply_finished(&mut self, result: Result<BackupReport, BackupError>) {
        self.cancel_requested = false;
        match result {
            Ok(report) => {
                if self.log.is_empty() {
                    let skip = report.log.len().saturating_sub(UI_LOG_CAP);
                    self.log.extend(report.log.iter().skip(skip).cloned());
                }
                self.result = Some(BackupResultSummary {
                    outcome: report.outcome,
                    exit_code: report.exit_code,
                    duration: report.duration,
                    bytes: report.bytes,
                    objects_done: report.objects_done,
                    output_path: report.output_path,
                    errors: report.errors,
                });
                self.stage = DialogStage::Finished;
            }
            Err(e) => {
                let msg = e.to_string();
                self.push_log(LogLine {
                    stream: LogStream::Info,
                    level: LogLevel::Error,
                    text: msg.clone(),
                });
                self.error = Some(msg);
                self.stage = DialogStage::Editing;
            }
        }
    }

    /// Visible slice of the log (respecting `log_scroll`).
    pub fn visible_log(&self) -> impl Iterator<Item = &LogLine> {
        let end = self.log.len().saturating_sub(self.log_scroll);
        let start = end.saturating_sub(LOG_VISIBLE_LINES);
        self.log.range(start..end)
    }

    pub fn title(&self) -> &'static str {
        match self.mode {
            BackupMode::Backup => "Backup Database",
            BackupMode::Restore => "Restore Database",
        }
    }

    /// Warning text for the destructive-restore confirmation.
    pub fn restore_confirmation_text(&self) -> String {
        let mut text = format!(
            "Restore “{}” into database “{}” on {}? Statements in the file run against the \
             existing database and may overwrite or drop data.",
            Path::new(self.input_path.trim())
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.input_path.clone()),
            self.target_database.trim(),
            self.profile_name
        );
        if self.engine == DbEngine::Postgres
            && self.restore.pg_format == PgDumpFormat::Custom
            && self.restore.pg_clean
        {
            text.push_str(" Clean is on: existing objects in the archive are DROPPED first.");
        }
        text
    }
}

/// `1.5 MB` style byte count.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::backup::{BackupPhase, ToolVersion};
    use db_core::driver::{Endpoint, SslMode};

    fn config(engine: DbEngine) -> ConnectionConfig {
        ConnectionConfig {
            engine,
            endpoint: Some(Endpoint::new("db.internal", 5432)),
            file_path: None,
            database: "shop main".into(),
            username: "alice".into(),
            ssl_mode: SslMode::Prefer,
            connect_timeout_ms: 10_000,
            read_only: false,
        }
    }

    fn now() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(1_764_936_000) // 2025-12-05 12:00:00 UTC
    }

    fn found(kind: ToolKind) -> DetectedTool {
        DetectedTool {
            kind,
            path: PathBuf::from(format!("/usr/bin/{kind}")),
            source: ToolSource::Path,
            version: Some(ToolVersion {
                flavor: if kind.engine() == DbEngine::Postgres {
                    ClientFlavor::Postgres
                } else {
                    ClientFlavor::MySql
                },
                major: 15,
                minor: 4,
                patch: None,
                raw: "x".into(),
            }),
            warning: None,
        }
    }

    fn opened(engine: DbEngine, mode: BackupMode) -> BackupDialogState {
        let mut d = BackupDialogState::new("Prod", &config(engine), mode, now());
        if let Some(BackupDialogEffect::DetectTool { kind, .. }) = d.initial_effect() {
            d.apply_tool_detected(kind, Ok(found(kind)));
        }
        d
    }

    #[test]
    fn backup_ui_utc_stamp_and_default_output() {
        assert_eq!(utc_stamp(now()), "20251205_120000");
        assert_eq!(utc_stamp(std::time::UNIX_EPOCH), "19700101_000000");
        let d = BackupDialogState::new(
            "Prod",
            &config(DbEngine::Postgres),
            BackupMode::Backup,
            now(),
        );
        assert_eq!(d.output_path, "shop_main_20251205_120000.sql");
        assert_eq!(d.target_database, "shop main");
    }

    #[test]
    fn backup_ui_initial_effect_detects_required_tool_once() {
        let mut d =
            BackupDialogState::new("Prod", &config(DbEngine::MySql), BackupMode::Backup, now());
        assert_eq!(
            d.initial_effect(),
            Some(BackupDialogEffect::DetectTool {
                kind: ToolKind::MySqlDump,
                explicit: None,
                server_version: None
            })
        );
        assert_eq!(d.tool_status(), ToolStatus::Detecting);
        assert_eq!(d.initial_effect(), None);
        d.apply_tool_detected(ToolKind::MySqlDump, Err("mysqldump not found".into()));
        assert_eq!(
            d.tool_status(),
            ToolStatus::Missing("mysqldump not found".into())
        );
        assert_eq!(d.handle_action(BackupDialogAction::Start), None);
        assert_eq!(d.error.as_deref(), Some("mysqldump not found"));

        // Switching to restore needs `mysql` → new detection.
        assert!(matches!(
            d.handle_action(BackupDialogAction::SetMode(BackupMode::Restore)),
            Some(BackupDialogEffect::DetectTool {
                kind: ToolKind::MySql,
                ..
            })
        ));
    }

    #[test]
    fn backup_ui_tool_override_redetects_on_blur_and_detect() {
        let mut d = opened(DbEngine::Postgres, BackupMode::Backup);
        d.handle_action(BackupDialogAction::Focus(BackupField::ToolPath));
        d.type_text("C:\\PG\\bin\\pg_dump.exe");
        assert_eq!(
            d.field_text(BackupField::ToolPath),
            "C:\\PG\\bin\\pg_dump.exe"
        );
        let effect = d.handle_action(BackupDialogAction::Focus(BackupField::OutputPath));
        assert_eq!(
            effect,
            Some(BackupDialogEffect::DetectTool {
                kind: ToolKind::PgDump,
                explicit: Some(PathBuf::from("C:\\PG\\bin\\pg_dump.exe")),
                server_version: None,
            })
        );
        d.apply_tool_detected(ToolKind::PgDump, Ok(found(ToolKind::PgDump)));
        assert!(matches!(
            d.handle_action(BackupDialogAction::DetectTool),
            Some(BackupDialogEffect::DetectTool { .. })
        ));
    }

    #[test]
    fn backup_ui_build_backup_job_from_profile_and_fields() {
        let mut d = opened(DbEngine::Postgres, BackupMode::Backup);
        d.handle_action(BackupDialogAction::SetBackupFormat(PgDumpFormat::Custom));
        assert_eq!(d.output_path, "shop_main_20251205_120000.dump");
        d.handle_action(BackupDialogAction::SetContent(BackupContent::SchemaOnly));
        d.handle_action(BackupDialogAction::Toggle(BackupToggle::PgNoOwner));
        d.include_schemas = "public, sales ,".into();
        d.include_tables = "orders, app.Users".into();
        d.exclude_tables = "logs".into();

        let mut cfg = config(DbEngine::Postgres);
        cfg.endpoint = Some(Endpoint::new("127.0.0.1", 40123)); // SSH forward
        let creds = Credentials::with_password("pw");
        let job = d.build_job(&cfg, &creds).unwrap();
        let BackupJob::Backup(req) = job else {
            panic!("expected backup")
        };
        assert_eq!(req.target.host, "127.0.0.1");
        assert_eq!(req.target.port, 40123);
        assert_eq!(req.target.password.as_deref(), Some("pw"));
        assert_eq!(req.options.pg_format, PgDumpFormat::Custom);
        assert_eq!(req.options.content, BackupContent::SchemaOnly);
        assert!(req.options.pg_no_owner);
        assert_eq!(req.options.include_schemas, vec!["public", "sales"]);
        assert_eq!(
            req.options.include_tables,
            vec![TableRef::new("orders"), TableRef::qualified("app", "Users")]
        );
        assert_eq!(req.options.exclude_tables, vec![TableRef::new("logs")]);
        assert_eq!(req.expected_objects, Some(2));
        assert_eq!(
            req.output_path,
            PathBuf::from("shop_main_20251205_120000.dump")
        );

        assert_eq!(
            d.handle_action(BackupDialogAction::Start),
            Some(BackupDialogEffect::Start)
        );
        let spec = d.prepare_run(&cfg, &creds).unwrap();
        assert_eq!(spec.program, PathBuf::from("/usr/bin/pg_dump"));
        assert_eq!(spec.flavor, ClientFlavor::Postgres);
        assert_eq!(d.stage, DialogStage::Running);
        // inputs frozen while running
        d.handle_action(BackupDialogAction::SetContent(BackupContent::DataOnly));
        assert_eq!(d.backup.content, BackupContent::SchemaOnly);
        assert_eq!(d.handle_action(BackupDialogAction::Close), None);
    }

    #[test]
    fn backup_ui_restore_requires_explicit_confirmation() {
        let dir = std::env::temp_dir().join(format!("idb-backup-ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("prod.dump");
        std::fs::write(&file, b"PGDMP\x01\x0e").unwrap();

        let mut d = opened(DbEngine::Postgres, BackupMode::Restore);
        assert_eq!(d.required_tool(), Some(ToolKind::Psql));
        // missing input
        assert_eq!(d.handle_action(BackupDialogAction::Start), None);
        assert!(d.error.is_some());

        d.handle_action(BackupDialogAction::Focus(BackupField::InputPath));
        d.type_text(&file.display().to_string());
        // leaving the input field autodetects the custom archive → pg_restore
        let effect = d.handle_action(BackupDialogAction::Focus(BackupField::TargetDatabase));
        assert_eq!(d.restore.pg_format, PgDumpFormat::Custom);
        assert_eq!(d.required_tool(), Some(ToolKind::PgRestore));
        assert!(matches!(
            effect,
            Some(BackupDialogEffect::DetectTool {
                kind: ToolKind::PgRestore,
                ..
            })
        ));
        d.apply_tool_detected(ToolKind::PgRestore, Ok(found(ToolKind::PgRestore)));
        d.backspace();
        d.backspace();
        d.type_text("n");
        assert_eq!(d.target_database, "shop man");

        // IF EXISTS disabled until Clean
        assert!(!d.toggle_enabled(BackupToggle::PgIfExists));
        d.handle_action(BackupDialogAction::Toggle(BackupToggle::PgClean));
        assert!(d.toggle_enabled(BackupToggle::PgIfExists));

        // Start → confirmation only, no effect yet
        assert_eq!(d.handle_action(BackupDialogAction::Start), None);
        assert_eq!(d.stage, DialogStage::ConfirmRestore);
        assert!(d.restore_confirmation_text().contains("DROPPED"));
        assert!(d.restore_confirmation_text().contains("“shop man”"));
        d.handle_action(BackupDialogAction::BackToEdit);
        assert_eq!(d.stage, DialogStage::Editing);
        assert_eq!(d.handle_action(BackupDialogAction::ConfirmRestore), None);
        d.handle_action(BackupDialogAction::Start);
        assert_eq!(
            d.handle_action(BackupDialogAction::ConfirmRestore),
            Some(BackupDialogEffect::Start)
        );

        let spec = d
            .prepare_run(&config(DbEngine::Postgres), &Credentials::default())
            .unwrap();
        let BackupJob::Restore(req) = spec.job else {
            panic!("expected restore")
        };
        assert_eq!(req.target.database, "shop man");
        assert_eq!(req.input_path, file);
        assert!(req.options.pg_clean);
        assert_eq!(spec.program, PathBuf::from("/usr/bin/pg_restore"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backup_ui_progress_log_cancel_and_finish() {
        let mut d = opened(DbEngine::MySql, BackupMode::Backup);
        d.prepare_run(&config(DbEngine::MySql), &Credentials::default())
            .unwrap();
        for i in 0..30 {
            d.apply_event(BackupEvent::Log(LogLine {
                stream: LogStream::Stderr,
                level: LogLevel::Info,
                text: format!("line {i}"),
            }));
        }
        d.apply_event(BackupEvent::Progress(BackupProgress {
            phase: BackupPhase::DumpingData,
            current_object: Some("orders".into()),
            objects_done: 1,
            ..BackupProgress::default()
        }));
        assert_eq!(
            d.progress.as_ref().unwrap().current_object.as_deref(),
            Some("orders")
        );
        let tail: Vec<_> = d.visible_log().map(|l| l.text.clone()).collect();
        assert_eq!(tail.len(), LOG_VISIBLE_LINES);
        assert_eq!(tail.last().unwrap(), "line 29");

        d.handle_action(BackupDialogAction::ScrollLog(5));
        assert_eq!(d.visible_log().last().unwrap().text, "line 24");
        d.apply_event(BackupEvent::Log(LogLine {
            stream: LogStream::Stderr,
            level: LogLevel::Info,
            text: "line 30".into(),
        }));
        assert_eq!(
            d.visible_log().last().unwrap().text,
            "line 24",
            "view stays anchored"
        );
        d.handle_action(BackupDialogAction::ScrollLog(-1000));
        assert_eq!(d.log_scroll, 0);
        d.handle_action(BackupDialogAction::ScrollLog(1000));
        assert_eq!(d.log_scroll, 31 - LOG_VISIBLE_LINES);

        assert_eq!(
            d.handle_action(BackupDialogAction::Cancel),
            Some(BackupDialogEffect::Cancel)
        );
        assert_eq!(d.handle_action(BackupDialogAction::Cancel), None);
        assert!(d.cancel_requested);

        d.apply_finished(Ok(BackupReport {
            tool: ToolKind::MySqlDump,
            outcome: BackupOutcome::Cancelled,
            exit_code: None,
            duration: Duration::from_secs(2),
            bytes: 10,
            objects_done: 1,
            output_path: None,
            log: Vec::new(),
            log_truncated: 0,
            errors: Vec::new(),
        }));
        assert_eq!(d.stage, DialogStage::Finished);
        assert_eq!(d.result.as_ref().unwrap().outcome, BackupOutcome::Cancelled);
        assert_eq!(
            d.handle_action(BackupDialogAction::Close),
            Some(BackupDialogEffect::Close)
        );
        d.handle_action(BackupDialogAction::BackToEdit);
        assert_eq!(d.stage, DialogStage::Editing);

        // pre-spawn failure goes back to editing with the error
        d.prepare_run(&config(DbEngine::MySql), &Credentials::default())
            .unwrap();
        d.apply_finished(Err(BackupError::Spawn {
            program: "mysqldump".into(),
            detail: "permission denied".into(),
        }));
        assert_eq!(d.stage, DialogStage::Editing);
        assert!(d.error.as_deref().unwrap().contains("permission denied"));
    }

    #[test]
    fn backup_ui_log_cap_and_server_version_warning() {
        let mut d = opened(DbEngine::Postgres, BackupMode::Backup);
        for i in 0..(UI_LOG_CAP + 10) {
            d.push_log(LogLine {
                stream: LogStream::Stdout,
                level: LogLevel::Info,
                text: i.to_string(),
            });
        }
        assert_eq!(d.log.len(), UI_LOG_CAP);
        assert_eq!(d.log.front().unwrap().text, "10");

        d.set_server_version("16.4 (Debian)");
        let ToolStatus::Found(tool) = d.tool_status() else {
            panic!()
        };
        assert!(tool.warning.unwrap().contains("older"));
    }

    #[test]
    fn backup_ui_visible_fields_and_toggles_per_engine() {
        let d = opened(DbEngine::MySql, BackupMode::Backup);
        assert!(!d.visible_fields().contains(&BackupField::IncludeSchemas));
        assert!(d.visible_toggles().contains(&BackupToggle::MySqlRoutines));
        let d = opened(DbEngine::Postgres, BackupMode::Backup);
        assert!(d.visible_fields().contains(&BackupField::IncludeSchemas));
        let d = opened(DbEngine::Postgres, BackupMode::Restore);
        assert_eq!(
            d.visible_toggles(),
            vec![BackupToggle::StopOnError, BackupToggle::SingleTransaction]
        );
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn backup_ui_control_chars_are_not_typed() {
        let mut d = opened(DbEngine::Postgres, BackupMode::Backup);
        d.output_path.clear();
        d.handle_action(BackupDialogAction::Focus(BackupField::OutputPath));
        d.type_text("a\tb\nc");
        assert_eq!(d.output_path, "abc");
    }
}
