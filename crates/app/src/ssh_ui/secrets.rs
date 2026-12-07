//! SSH hop passwords / key passphrases: Credential Manager ("save") or a
//! masked prompt ("always ask"), plus the prompt modal state + render.
//!
//! Security invariants (PRD § Keamanan):
//! * Secrets never enter config files, `Debug` output, or logs. Every type that
//!   can hold a secret has a hand-written redacted `Debug`.
//! * Credential ids are derived from `profile + user@host:port + kind`, NOT from
//!   the hop index alone, so reordering / editing hops can never send a saved
//!   password to a different server.

use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use db_core::driver::BoxFuture;
use db_transport::ssh::{
    SshAuthMethod, SshError, SshHop, SshSecretKind, SshSecretRequest, SshSecretSource,
};
use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use ui_kit::{ButtonVariant, ThemeTokens, button_base};

use crate::credentials::{CredentialError, CredentialStore};

/// Per-hop secret handling ("simpan" vs "selalu tanya").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SshSecretPolicy {
    /// Keep the secret in Windows Credential Manager after the first prompt.
    #[default]
    Save,
    /// Prompt on every connect; never persisted.
    AlwaysAsk,
}

impl SshSecretPolicy {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Save => "Save in Credential Manager",
            Self::AlwaysAsk => "Always ask",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Save => Self::AlwaysAsk,
            Self::AlwaysAsk => Self::Save,
        }
    }
}

/// Short suffix used in credential ids.
pub const fn secret_kind_suffix(kind: SshSecretKind) -> &'static str {
    match kind {
        SshSecretKind::Password => "password",
        SshSecretKind::KeyPassphrase => "passphrase",
    }
}

/// Human label for a secret kind.
pub const fn secret_kind_label(kind: SshSecretKind) -> &'static str {
    match kind {
        SshSecretKind::Password => "SSH password",
        SshSecretKind::KeyPassphrase => "Key passphrase",
    }
}

/// Credential id (passed to [`CredentialStore`], which prefixes `invoke-db:`):
/// `{profile_id}.ssh.{user}@{host}:{port}.{password|passphrase}`.
/// Host is lowercased; any NUL is stripped (`target_name_for_profile` rejects NUL).
pub fn ssh_credential_id(profile_id: &str, hop: &SshHop, kind: SshSecretKind) -> String {
    let raw = format!(
        "{profile_id}.ssh.{}@{}:{}.{}",
        hop.username.trim(),
        hop.host.trim().to_ascii_lowercase(),
        hop.port,
        secret_kind_suffix(kind)
    );
    raw.replace('\0', "")
}

/// Secret kind the hop may need for its auth method (`None` for agent auth).
pub fn secret_kind_for_hop(hop: &SshHop) -> Option<SshSecretKind> {
    match hop.auth {
        SshAuthMethod::Password => Some(SshSecretKind::Password),
        SshAuthMethod::KeyFile { .. } => Some(SshSecretKind::KeyPassphrase),
        SshAuthMethod::Agent => None,
    }
}

/// Prompt request sent to the UI. Answer with `Some(secret)` or `None`
/// (cancel). Dropping `reply` = cancel.
pub struct SshSecretPromptRequest {
    pub profile_id: String,
    pub profile_name: String,
    pub request: SshSecretRequest,
    /// `true` when the answer will be stored in Credential Manager (policy Save).
    pub will_save: bool,
    pub reply: oneshot::Sender<Option<String>>,
}

impl fmt::Debug for SshSecretPromptRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshSecretPromptRequest")
            .field("profile_id", &self.profile_id)
            .field("request", &self.request)
            .field("will_save", &self.will_save)
            .finish_non_exhaustive()
    }
}

/// [`SshSecretSource`] over the platform [`CredentialStore`] + UI prompt.
/// Create one per connect attempt.
#[derive(Clone)]
pub struct CredentialSshSecrets {
    profile_id: String,
    profile_name: String,
    store: Arc<dyn CredentialStore>,
    /// Policy per hop index; missing entries default to [`SshSecretPolicy::Save`].
    policies: Vec<SshSecretPolicy>,
    prompts: async_channel::Sender<SshSecretPromptRequest>,
}

impl fmt::Debug for CredentialSshSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialSshSecrets")
            .field("profile_id", &self.profile_id)
            .field("policies", &self.policies)
            .finish_non_exhaustive()
    }
}

impl CredentialSshSecrets {
    pub fn new(
        profile_id: impl Into<String>,
        profile_name: impl Into<String>,
        store: Arc<dyn CredentialStore>,
        policies: Vec<SshSecretPolicy>,
        prompts: async_channel::Sender<SshSecretPromptRequest>,
    ) -> Self {
        Self {
            profile_id: profile_id.into(),
            profile_name: profile_name.into(),
            store,
            policies,
            prompts,
        }
    }

    pub fn into_shared(self) -> Arc<dyn SshSecretSource> {
        Arc::new(self)
    }

    pub fn policy_for(&self, hop_index: usize) -> SshSecretPolicy {
        self.policies.get(hop_index).copied().unwrap_or_default()
    }

    /// Delete a saved secret (call after `SshError::AuthFailed` so a stale
    /// password is not retried forever).
    pub fn forget(&self, hop: &SshHop, kind: SshSecretKind) -> Result<(), CredentialError> {
        self.store
            .delete_password(&ssh_credential_id(&self.profile_id, hop, kind))
    }

    async fn secret_inner(&self, request: SshSecretRequest) -> Result<Option<String>, SshError> {
        let policy = self.policy_for(request.hop_index);
        let id = ssh_credential_id(&self.profile_id, &request.hop, request.kind);

        if policy == SshSecretPolicy::Save {
            // A backend read error falls through to the prompt instead of
            // failing the connect.
            if let Ok(Some(saved)) = self.store.get_password(&id) {
                return Ok(Some(saved));
            }
        }

        let (reply, answer) = oneshot::channel();
        let prompt = SshSecretPromptRequest {
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            request,
            will_save: policy == SshSecretPolicy::Save,
            reply,
        };
        if self.prompts.send(prompt).await.is_err() {
            return Ok(None);
        }
        let secret = answer.await.ok().flatten();
        if let Some(secret) = &secret
            && policy == SshSecretPolicy::Save
        {
            // Failure to save is non-fatal: the secret is still used for this connect.
            let _ = self.store.set_password(&id, secret);
        }
        Ok(secret)
    }
}

impl SshSecretSource for CredentialSshSecrets {
    fn secret(&self, request: SshSecretRequest) -> BoxFuture<'_, Result<Option<String>, SshError>> {
        Box::pin(self.secret_inner(request))
    }
}

// =============================================================================
// Masked prompt modal
// =============================================================================

/// UI state of the masked secret prompt. Holds the reply sender; dropping the
/// state without submitting cancels the request.
pub struct SshSecretPromptState {
    pub profile_id: String,
    pub profile_name: String,
    pub request: SshSecretRequest,
    pub will_save: bool,
    value: String,
    reply: Option<oneshot::Sender<Option<String>>>,
}

impl fmt::Debug for SshSecretPromptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshSecretPromptState")
            .field("profile_name", &self.profile_name)
            .field("request", &self.request)
            .field("will_save", &self.will_save)
            .field("value", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// Actions emitted by [`render_ssh_secret_prompt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshSecretPromptAction {
    /// Focus the masked input (route keystrokes to [`SshSecretPromptState::value_mut`]).
    FocusInput,
    Submit,
    Cancel,
}

impl SshSecretPromptState {
    pub fn from_request(req: SshSecretPromptRequest) -> Self {
        Self {
            profile_id: req.profile_id,
            profile_name: req.profile_name,
            request: req.request,
            will_save: req.will_save,
            value: String::new(),
            reply: Some(req.reply),
        }
    }

    /// Mutable input buffer for keystroke routing.
    pub fn value_mut(&mut self) -> &mut String {
        &mut self.value
    }

    pub fn value_len(&self) -> usize {
        self.value.chars().count()
    }

    pub fn is_pending(&self) -> bool {
        self.reply.is_some()
    }

    /// Send the typed secret (an empty password is a valid answer). Clears the buffer.
    pub fn submit(&mut self) {
        let secret = std::mem::take(&mut self.value);
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Some(secret));
        }
    }

    /// Cancel the request (connect fails with an auth error).
    pub fn cancel(&mut self) {
        self.value.clear();
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(None);
        }
    }

    /// Apply a non-focus action; returns `true` when the modal should close.
    pub fn apply(&mut self, action: SshSecretPromptAction) -> bool {
        match action {
            SshSecretPromptAction::FocusInput => false,
            SshSecretPromptAction::Submit => {
                self.submit();
                true
            }
            SshSecretPromptAction::Cancel => {
                self.cancel();
                true
            }
        }
    }

    fn title(&self) -> String {
        format!("{} required", secret_kind_label(self.request.kind))
    }

    fn target_line(&self) -> String {
        let hop = &self.request.hop;
        format!(
            "Hop {} · {}@{}:{}",
            self.request.hop_index + 1,
            hop.username,
            hop.host,
            hop.port
        )
    }
}

impl Drop for SshSecretPromptState {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Masked secret prompt modal (backdrop + card). `focused` = input has focus.
pub fn render_ssh_secret_prompt(
    state: &SshSecretPromptState,
    focused: bool,
    tokens: &ThemeTokens,
    on_action: impl Fn(SshSecretPromptAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let cb = |action: SshSecretPromptAction| {
        let on_action = Rc::clone(&on_action);
        move |_ev: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
            on_action(action, window, cx)
        }
    };
    let focus_cb = Rc::clone(&on_action);

    let len = state.value_len();
    let display = if len == 0 {
        "Enter secret…".to_string()
    } else {
        "•".repeat(len)
    };
    let display = if focused {
        format!("{display}|")
    } else {
        display
    };

    let mut details = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .font_family(tokens.font_mono.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_secondary)
        .child(state.target_line());
    if let SshAuthMethod::KeyFile { path } = &state.request.hop.auth {
        details = details.child(format!("Key: {path}"));
    }

    let card = div()
        .id("ssh-secret-card")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w(px(420.0))
        .p(px(tokens.spacing_lg))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_surface_elevated)
        .border_1()
        .border_color(tokens.border_strong)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_md))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.text_primary)
                        .child(state.title()),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .text_color(tokens.text_muted)
                        .child(state.profile_name.clone()),
                ),
        )
        .child(details)
        .child(
            div()
                .id("ssh-secret-input")
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_input)
                .border_1()
                .border_color(if focused {
                    tokens.border_focus
                } else {
                    tokens.border_default
                })
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .text_color(if len == 0 {
                    tokens.text_muted
                } else {
                    tokens.text_primary
                })
                .cursor_text()
                .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                    focus_cb(SshSecretPromptAction::FocusInput, window, cx)
                })
                .child(display),
        )
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(if state.will_save {
                    "Will be saved in Credential Manager (never in config files)."
                } else {
                    "Always ask: used for this connection only, never saved."
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(tokens.spacing_sm))
                .child(
                    button_base(
                        "ssh-secret-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        tokens,
                    )
                    .on_click(cb(SshSecretPromptAction::Cancel)),
                )
                .child(
                    button_base(
                        "ssh-secret-submit",
                        "Connect",
                        ButtonVariant::Primary,
                        tokens,
                    )
                    .on_click(cb(SshSecretPromptAction::Submit)),
                ),
        );

    div()
        .id("ssh-secret-backdrop")
        .absolute()
        .inset_0()
        // Clicks and scrolling must not reach the editor or grid behind.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0.0, 0.0, 0.0, 0.58))
        .p(px(tokens.spacing_lg))
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::InMemoryCredStore;

    fn hop(host: &str, auth: SshAuthMethod) -> SshHop {
        SshHop::new(host, 22, "deploy", auth)
    }

    fn req(i: usize, hop: SshHop, kind: SshSecretKind) -> SshSecretRequest {
        SshSecretRequest {
            hop_index: i,
            hop,
            kind,
        }
    }

    fn source(
        policies: Vec<SshSecretPolicy>,
    ) -> (
        CredentialSshSecrets,
        Arc<InMemoryCredStore>,
        async_channel::Receiver<SshSecretPromptRequest>,
    ) {
        let store = Arc::new(InMemoryCredStore::new());
        let (tx, rx) = async_channel::unbounded();
        let s = CredentialSshSecrets::new("p1", "Prod", store.clone(), policies, tx);
        (s, store, rx)
    }

    async fn answer(
        rx: &async_channel::Receiver<SshSecretPromptRequest>,
        value: Option<&str>,
    ) -> bool {
        let r = rx.recv().await.unwrap();
        let will_save = r.will_save;
        let mut st = SshSecretPromptState::from_request(r);
        match value {
            Some(v) => {
                st.value_mut().push_str(v);
                assert!(st.apply(SshSecretPromptAction::Submit));
            }
            None => drop(st),
        }
        will_save
    }

    #[test]
    fn credential_id_shape_and_stability() {
        let h = SshHop::new(" Bastion.Example ", 2222, "ops", SshAuthMethod::Password);
        assert_eq!(
            ssh_credential_id("p1", &h, SshSecretKind::Password),
            "p1.ssh.ops@bastion.example:2222.password"
        );
        assert!(
            crate::credentials::target_name_for_profile(&ssh_credential_id(
                "p1",
                &h,
                SshSecretKind::KeyPassphrase
            ))
            .is_ok()
        );
        let other = SshHop::new("evil", 2222, "ops", SshAuthMethod::Password);
        assert_ne!(
            ssh_credential_id("p1", &h, SshSecretKind::Password),
            ssh_credential_id("p1", &other, SshSecretKind::Password)
        );
    }

    #[tokio::test]
    async fn save_policy_uses_stored_secret_without_prompt() {
        let (s, store, rx) = source(vec![SshSecretPolicy::Save]);
        let h = hop("bastion", SshAuthMethod::Password);
        store
            .set_password(&ssh_credential_id("p1", &h, SshSecretKind::Password), "pw1")
            .unwrap();
        let got = s.secret(req(0, h, SshSecretKind::Password)).await.unwrap();
        assert_eq!(got.as_deref(), Some("pw1"));
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn save_policy_prompts_when_missing_then_stores() {
        let (s, store, rx) = source(vec![SshSecretPolicy::Save]);
        let h = hop(
            "bastion",
            SshAuthMethod::KeyFile {
                path: "C:/k".into(),
            },
        );
        let (got, will_save) = tokio::join!(
            s.secret(req(0, h.clone(), SshSecretKind::KeyPassphrase)),
            answer(&rx, Some("phrase"))
        );
        assert!(will_save);
        assert_eq!(got.unwrap().as_deref(), Some("phrase"));
        assert_eq!(
            store
                .get_password(&ssh_credential_id("p1", &h, SshSecretKind::KeyPassphrase))
                .unwrap()
                .as_deref(),
            Some("phrase")
        );
    }

    #[tokio::test]
    async fn always_ask_prompts_even_if_saved_and_never_stores() {
        let (s, store, rx) = source(vec![SshSecretPolicy::Save, SshSecretPolicy::AlwaysAsk]);
        let h = hop("db-gw", SshAuthMethod::Password);
        let id = ssh_credential_id("p1", &h, SshSecretKind::Password);
        store.set_password(&id, "stale").unwrap();
        let (got, will_save) = tokio::join!(
            s.secret(req(1, h, SshSecretKind::Password)),
            answer(&rx, Some("fresh"))
        );
        assert!(!will_save);
        assert_eq!(got.unwrap().as_deref(), Some("fresh"));
        assert_eq!(store.get_password(&id).unwrap().as_deref(), Some("stale"));
    }

    #[tokio::test]
    async fn cancelled_or_dropped_prompt_yields_none() {
        let (s, store, rx) = source(vec![SshSecretPolicy::Save]);
        let h = hop("bastion", SshAuthMethod::Password);
        let (got, _) = tokio::join!(
            s.secret(req(0, h.clone(), SshSecretKind::Password)),
            answer(&rx, None)
        );
        assert_eq!(got.unwrap(), None);
        assert_eq!(
            store
                .get_password(&ssh_credential_id("p1", &h, SshSecretKind::Password))
                .unwrap(),
            None
        );
        drop(rx);
        assert_eq!(
            s.secret(req(0, h, SshSecretKind::Password)).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn forget_removes_saved_secret() {
        let (s, store, _rx) = source(vec![]);
        let h = hop("bastion", SshAuthMethod::Password);
        let id = ssh_credential_id("p1", &h, SshSecretKind::Password);
        store.set_password(&id, "x").unwrap();
        s.forget(&h, SshSecretKind::Password).unwrap();
        assert_eq!(store.get_password(&id).unwrap(), None);
    }

    #[test]
    fn debug_output_is_redacted() {
        let (tx, rx) = oneshot::channel();
        let mut st = SshSecretPromptState::from_request(SshSecretPromptRequest {
            profile_id: "p1".into(),
            profile_name: "Prod".into(),
            request: req(
                0,
                hop("h", SshAuthMethod::Password),
                SshSecretKind::Password,
            ),
            will_save: false,
            reply: tx,
        });
        st.value_mut().push_str("hunter2-secret");
        let dbg = format!("{st:?}");
        assert!(!dbg.contains("hunter2-secret"));
        assert!(dbg.contains("redacted"));
        st.cancel();
        assert_eq!(st.value_len(), 0);
        assert_eq!(rx.blocking_recv().unwrap(), None);

        let (s, store, _rx) = source(vec![]);
        store
            .set_password("p1.ssh.x@y:22.password", "zzz-secret")
            .unwrap();
        assert!(!format!("{s:?}").contains("zzz-secret"));
    }

    #[test]
    fn secret_kind_for_auth() {
        assert_eq!(
            secret_kind_for_hop(&hop("h", SshAuthMethod::Password)),
            Some(SshSecretKind::Password)
        );
        assert_eq!(
            secret_kind_for_hop(&hop("h", SshAuthMethod::KeyFile { path: "k".into() })),
            Some(SshSecretKind::KeyPassphrase)
        );
        assert_eq!(secret_kind_for_hop(&hop("h", SshAuthMethod::Agent)), None);
    }
}
