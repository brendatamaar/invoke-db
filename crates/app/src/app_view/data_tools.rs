//! Phase 8 data tools (CSV/JSON import, backup/restore) wired into the shell.

use gpui::{
    AnyElement, Context, IntoElement, KeyDownEvent, ParentElement, Styled, Window, px,
};
use ui_kit::modal_scrim;

use db_core::backup::CancelToken;
use db_core::connection::SessionId;
use db_core::driver::{Credentials, DbEngine};
use db_core::schema::ObjectKind;

use crate::backup_ui::{
    BackupDialogAction, BackupDialogEffect, BackupDialogState, BackupMode, render_backup_modal,
};

use crate::import_ui::{ImportDialogAction, ImportDialogState, ImportEffect, render_import_modal};
use crate::runtime::{RuntimeCommand, RuntimeEvent};

use super::{InvokeDbView, typed_text};

pub(super) struct ImportSession {
    profile_id: String,
    dialog: ImportDialogState,
}

pub(super) struct BackupSession {
    profile_id: String,
    dialog: BackupDialogState,
    /// Present while a job runs.
    cancel: Option<CancelToken>,
}

/// State of the open Phase 8 dialogs.
#[derive(Default)]
pub(super) struct DataTools {
    import: Option<ImportSession>,
    backup: Option<BackupSession>,
    jobs: JobSessions,
}

impl DataTools {
    pub(super) fn dialog_open(&self) -> bool {
        self.import.is_some() || self.backup.is_some()
    }
}

/// Kind of background job that owns a database connection of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    Import,
    Backup,
    Export,
}

/// First `SessionId` handed to a background job; editor tab ids count up from 1.
const JOB_SESSION_BASE: u64 = 1 << 48;

/// `Q3` bookkeeping for jobs. An import, a backup/restore and a table export
/// each open their own connection, so each is an *active session* of its
/// profile: `RequestDisconnectProfile` is rejected (and the SSH tunnel stays
/// open) until the job reports completion. Registered the moment the command
/// is sent, so there is no window in which a disconnect is accepted.
#[derive(Default)]
pub(super) struct JobSessions {
    next: u64,
    active: Vec<(JobKind, String, SessionId)>,
}

impl JobSessions {
    pub(super) fn begin(&mut self, kind: JobKind, profile_id: &str) -> SessionId {
        let sid = SessionId(JOB_SESSION_BASE + self.next);
        self.next += 1;
        self.active.push((kind, profile_id.to_string(), sid));
        sid
    }

    /// Oldest running job of `kind` on `profile_id`, if any.
    pub(super) fn end(&mut self, kind: JobKind, profile_id: &str) -> Option<SessionId> {
        let pos = self
            .active
            .iter()
            .position(|(k, p, _)| *k == kind && p == profile_id)?;
        Some(self.active.remove(pos).2)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.active.len()
    }
}

fn modal_backdrop(modal: AnyElement, tokens: &ui_kit::ThemeTokens) -> AnyElement {
    // Clicks and scrolling must not reach the editor or grid behind.
    modal_scrim(tokens)
        .p(px(tokens.spacing_lg))
        .child(modal)
        .into_any_element()
}

impl InvokeDbView {
    // ----------------------------------------------------------------- Import

    pub(super) fn open_import_for_table(
        &mut self,
        profile_id: &str,
        schema: &str,
        table: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
            return;
        };
        if !rt.is_connected() {
            self.notice = "Connect the profile before importing".into();
            cx.notify();
            return;
        }
        let Some(info) = rt
            .schema_cache
            .get_table(schema, table)
            .filter(|t| t.kind == ObjectKind::Table)
        else {
            self.notice = format!("{schema}.{table} is not a loaded table");
            cx.notify();
            return;
        };
        let dialog =
            ImportDialogState::for_table(rt.profile.name.clone(), rt.profile.config.engine, info);
        self.data_tools.import = Some(ImportSession {
            profile_id: profile_id.to_string(),
            dialog,
        });
        cx.notify();
    }

    fn handle_import_action(&mut self, action: ImportDialogAction, cx: &mut Context<Self>) {
        let Some(session) = self.data_tools.import.as_mut() else {
            return;
        };
        match session.dialog.apply(action) {
            ImportEffect::None | ImportEffect::Cancel => {}
            ImportEffect::LoadPreview(request) => {
                let _ = self
                    .runtime
                    .try_send(RuntimeCommand::PreviewImport { request });
            }
            ImportEffect::Start(job) => {
                let profile_id = session.profile_id.clone();
                let Some(rt) = self.profiles.iter().find(|p| p.profile.id == profile_id) else {
                    return;
                };
                let sent = self.runtime.try_send(RuntimeCommand::RunImport {
                    profile_id: profile_id.clone(),
                    config: rt.profile.config.clone(),
                    // AlwaysAsk: the runtime reuses the password typed at connect.
                    prompt_password: None,
                    policy: rt.profile.password_policy,
                    job: *job,
                });
                if sent {
                    self.begin_job_session(JobKind::Import, &profile_id);
                }
                self.notice = if sent {
                    "Importing...".into()
                } else {
                    "Runtime busy — import not started".into()
                };
            }
            ImportEffect::Close => self.data_tools.import = None,
        }
        cx.notify();
    }

    /// Keystrokes for the backup dialog's text fields. Returns `true` when consumed.
    fn handle_backup_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.data_tools.backup.as_mut() else {
            return false;
        };
        if session.dialog.focused.is_none() {
            return false;
        }
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        match key {
            "escape" | "enter" => session.dialog.focused = None,
            "backspace" => session.dialog.backspace(),
            "v" if mods.control || mods.platform => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    session.dialog.type_text(&clean);
                }
            }
            _ if mods.control || mods.alt || mods.platform => return true,
            _ => {
                if let Some(text) = typed_text(&event.keystroke) {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        session.dialog.type_text(&clean);
                    }
                }
            }
        }
        cx.notify();
        true
    }

    /// Keystrokes for the import / backup dialogs' text fields. Returns `true` when consumed.
    pub(super) fn handle_data_tool_key(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.handle_backup_key(event, cx) {
            return true;
        }
        let Some(session) = self.data_tools.import.as_mut() else {
            return false;
        };
        if session.dialog.focused.is_none() {
            return false;
        }
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        match key {
            "escape" => session.dialog.focused = None,
            "enter" => {
                session.dialog.focused = None;
                self.handle_import_action(ImportDialogAction::LoadPreview, cx);
                return true;
            }
            "backspace" => session.dialog.backspace(),
            "v" if mods.control || mods.platform => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    session.dialog.type_text(&clean);
                }
            }
            _ if mods.control || mods.alt || mods.platform => return true,
            _ => {
                if let Some(text) = typed_text(&event.keystroke) {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        session.dialog.type_text(&clean);
                    }
                }
            }
        }
        cx.notify();
        true
    }

    // ---------------------------------------------------------- Backup/restore

    pub(super) fn open_backup(&mut self, cx: &mut Context<Self>) {
        if self
            .data_tools
            .backup
            .as_ref()
            .is_some_and(|b| b.dialog.is_running())
        {
            cx.notify();
            return;
        }
        let Some(rt) = self.active_profile().filter(|rt| rt.is_connected()) else {
            self.notice = "Connect a Postgres or MySQL profile first".into();
            cx.notify();
            return;
        };
        if rt.profile.config.engine == DbEngine::Sqlite {
            self.notice =
                "SQLite has no pg_dump/mysqldump — copy the database file instead".into();
            cx.notify();
            return;
        }
        let mut dialog = BackupDialogState::new(
            rt.profile.name.clone(),
            &rt.profile.config,
            BackupMode::Backup,
            std::time::SystemTime::now(),
        );
        let profile_id = rt.profile.id.clone();
        let effect = dialog.initial_effect();
        self.data_tools.backup = Some(BackupSession {
            profile_id,
            dialog,
            cancel: None,
        });
        if let Some(effect) = effect {
            self.run_backup_effect(effect);
        }
        cx.notify();
    }

    fn handle_backup_action(&mut self, action: BackupDialogAction, cx: &mut Context<Self>) {
        let Some(session) = self.data_tools.backup.as_mut() else {
            return;
        };
        if let Some(effect) = session.dialog.handle_action(action) {
            self.run_backup_effect(effect);
        }
        cx.notify();
    }

    fn run_backup_effect(&mut self, effect: BackupDialogEffect) {
        let Some(session) = self.data_tools.backup.as_mut() else {
            return;
        };
        match effect {
            BackupDialogEffect::DetectTool {
                kind,
                explicit,
                server_version,
            } => {
                let _ = self.runtime.try_send(RuntimeCommand::BackupDetectTool {
                    kind,
                    explicit,
                    server_version,
                });
            }
            BackupDialogEffect::Start => {
                let Some(rt) = self
                    .profiles
                    .iter()
                    .find(|p| p.profile.id == session.profile_id)
                else {
                    return;
                };
                // The runtime fills in the tunnel endpoint and the password.
                let Ok(spec) = session
                    .dialog
                    .prepare_run(&rt.profile.config, &Credentials::default())
                else {
                    return;
                };
                let cancel = CancelToken::new();
                session.cancel = Some(cancel.clone());
                let profile_id = session.profile_id.clone();
                let sent = self.runtime.try_send(RuntimeCommand::RunBackup {
                    profile_id: profile_id.clone(),
                    config: rt.profile.config.clone(),
                    // AlwaysAsk: the runtime reuses the password typed at connect.
                    prompt_password: None,
                    policy: rt.profile.password_policy,
                    spec,
                    cancel,
                });
                if sent {
                    self.begin_job_session(JobKind::Backup, &profile_id);
                    self.notice = "Backup / restore running...".into();
                } else {
                    self.notice = "Runtime busy — backup not started".into();
                }
            }
            BackupDialogEffect::Cancel => {
                if let Some(cancel) = &session.cancel {
                    cancel.cancel();
                }
            }
            BackupDialogEffect::Close => self.data_tools.backup = None,
        }
    }

    // ------------------------------------------------ Q3 job session bookkeeping

    /// Register a running job as an active session of `profile_id` (Q3
    /// `OpenTabSession`): disconnect is rejected until [`Self::end_job_session`].
    pub(super) fn begin_job_session(&mut self, kind: JobKind, profile_id: &str) {
        let sid = self.data_tools.jobs.begin(kind, profile_id);
        if let Some(rt) = self.profile_mut(profile_id) {
            let _ = rt.open_tab_session(sid);
        }
    }

    /// Release the oldest running job of `kind` (Q3 `CloseTabSession`).
    pub(super) fn end_job_session(&mut self, kind: JobKind, profile_id: &str) {
        if let Some(sid) = self.data_tools.jobs.end(kind, profile_id)
            && let Some(rt) = self.profile_mut(profile_id)
        {
            let _ = rt.close_tab_session(sid);
        }
    }

    // --------------------------------------------------------- Runtime events

    pub(super) fn on_data_tool_event(&mut self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::ImportPreviewLoaded { request, result } => {
                if let Some(session) = self.data_tools.import.as_mut()
                    && session.dialog.path.trim() == request.path.to_string_lossy()
                    && session.dialog.source == request.options
                {
                    session.dialog.apply_preview(result);
                }
            }
            RuntimeEvent::BackupToolDetected { kind, result } => {
                if let Some(session) = self.data_tools.backup.as_mut() {
                    session.dialog.apply_tool_detected(kind, result);
                }
            }
            RuntimeEvent::Backup { profile_id, event } => {
                if let Some(session) = self.data_tools.backup.as_mut()
                    && session.profile_id == profile_id
                {
                    session.dialog.apply_event(event);
                }
            }
            RuntimeEvent::BackupFinished { profile_id, result } => {
                self.end_job_session(JobKind::Backup, &profile_id);
                self.notice = match &result {
                    Ok(report) => format!("Backup / restore finished: {:?}", report.outcome),
                    Err(e) => format!("Backup / restore failed: {e}"),
                };
                if let Some(session) = self.data_tools.backup.as_mut()
                    && session.profile_id == profile_id
                {
                    session.cancel = None;
                    session.dialog.apply_finished(result);
                }
            }
            RuntimeEvent::Import { profile_id, event } => {
                if let crate::import_ui::ImportEvent::Finished(report) = &event {
                    self.end_job_session(JobKind::Import, &profile_id);
                    self.notice = if report.committed() {
                        format!("Import committed: {} row(s)", report.rows_inserted)
                    } else {
                        "Import rolled back".into()
                    };
                }
                if let Some(session) = self.data_tools.import.as_mut()
                    && session.profile_id == profile_id
                {
                    session.dialog.apply_event(event);
                }
            }
            _ => {}
        }
    }

    /// A profile went away: a finished/idle import dialog for it is closed;
    /// a running one stays open to show its rollback result.
    pub(super) fn close_data_tools_for(&mut self, profile_id: &str) {
        if self
            .data_tools
            .import
            .as_ref()
            .is_some_and(|s| s.profile_id == profile_id && !s.dialog.is_running())
        {
            self.data_tools.import = None;
        }
        if self
            .data_tools
            .backup
            .as_ref()
            .is_some_and(|s| s.profile_id == profile_id && !s.dialog.is_running())
        {
            self.data_tools.backup = None;
        }
    }

    // --------------------------------------------------------------- Render

    pub(super) fn render_data_tool_modals(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut modals = Vec::new();
        if let Some(session) = &self.data_tools.import {
            let view = cx.entity().clone();
            modals.push(modal_backdrop(
                render_import_modal(
                    &session.dialog,
                    &self.tokens,
                    move |action, _window: &mut Window, cx| {
                        view.update(cx, |this, cx| this.handle_import_action(action, cx));
                    },
                ),
                &self.tokens,
            ));
        }
        if let Some(session) = &self.data_tools.backup {
            let view = cx.entity().clone();
            modals.push(modal_backdrop(
                render_backup_modal(
                    &session.dialog,
                    &self.tokens,
                    move |action, _window: &mut Window, cx| {
                        view.update(cx, |this, cx| this.handle_backup_action(action, cx));
                    },
                ),
                &self.tokens,
            ));
        }
        modals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_sessions_register_distinct_ids_outside_the_tab_id_range() {
        let mut jobs = JobSessions::default();
        let a = jobs.begin(JobKind::Import, "p1");
        let b = jobs.begin(JobKind::Backup, "p1");
        assert_ne!(a, b);
        assert!(a.0 >= JOB_SESSION_BASE && b.0 >= JOB_SESSION_BASE);
        assert_eq!(jobs.len(), 2);
    }

    #[test]
    fn ending_a_job_releases_only_the_matching_kind_and_profile_oldest_first() {
        let mut jobs = JobSessions::default();
        let first = jobs.begin(JobKind::Export, "p1");
        let second = jobs.begin(JobKind::Export, "p1");
        let other_profile = jobs.begin(JobKind::Export, "p2");
        assert_eq!(jobs.end(JobKind::Import, "p1"), None);
        assert_eq!(jobs.end(JobKind::Export, "p3"), None);
        assert_eq!(jobs.end(JobKind::Export, "p1"), Some(first));
        assert_eq!(jobs.end(JobKind::Export, "p1"), Some(second));
        assert_eq!(jobs.end(JobKind::Export, "p1"), None);
        assert_eq!(jobs.end(JobKind::Export, "p2"), Some(other_profile));
        assert_eq!(jobs.len(), 0);
    }
}
