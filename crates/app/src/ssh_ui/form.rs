//! SSH section of the connection-profile form: enable toggle, ordered multi-hop
//! list (add / remove / reorder), per-hop auth + secret policy, field-level
//! validation and conversion to/from [`SshTunnelConfig`].
//!
//! Keystroke routing follows the app's `ActiveField` + `String` buffer pattern:
//! the host view keeps `Option<SshField>` focus, writes text through
//! [`SshProfileFormState::insert_text`] / [`SshProfileFormState::backspace`],
//! and handles [`SshFormAction::Focus`] itself (everything else goes to
//! [`SshProfileFormState::apply`]).

use std::rc::Rc;

use db_transport::ssh::{SshAgentProvider, SshAuthMethod, SshHop, SshTunnelConfig};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use serde::{Deserialize, Serialize};
use ui_kit::{ButtonVariant, ThemeTokens, button_base, status_pill};

use super::secrets::SshSecretPolicy;

/// Default SSH port for new hops.
pub const DEFAULT_SSH_PORT: u16 = 22;

/// Persisted SSH settings of a profile (NO secrets). The coordinator stores
/// `Option<SshProfileSettings>` on `ConnectionProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshProfileSettings {
    pub tunnel: SshTunnelConfig,
    /// One entry per hop (same order as `tunnel.hops`); missing = `Save`.
    #[serde(default)]
    pub secret_policies: Vec<SshSecretPolicy>,
}

impl SshProfileSettings {
    pub fn policy_for(&self, hop_index: usize) -> SshSecretPolicy {
        self.secret_policies
            .get(hop_index)
            .copied()
            .unwrap_or_default()
    }
}

/// Auth selector value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SshAuthKind {
    #[default]
    Password,
    KeyFile,
    Agent,
}

impl SshAuthKind {
    pub const ALL: [Self; 3] = [Self::Password, Self::KeyFile, Self::Agent];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Password => "Password",
            Self::KeyFile => "Key file",
            Self::Agent => "Agent",
        }
    }

    /// Whether this auth kind may need a secret (and thus a secret policy).
    pub const fn uses_secret(self) -> bool {
        !matches!(self, Self::Agent)
    }
}

/// Editable text field of one hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SshHopField {
    Host,
    Port,
    Username,
    KeyPath,
}

/// Address of one editable field (`hop` is 0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SshField {
    pub hop: usize,
    pub field: SshHopField,
}

impl SshField {
    pub const fn new(hop: usize, field: SshHopField) -> Self {
        Self { hop, field }
    }

    /// Ports accept ASCII digits only.
    pub const fn is_numeric(self) -> bool {
        matches!(self.field, SshHopField::Port)
    }
}

/// Field-level validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshFieldError {
    pub field: SshField,
    pub message: String,
}

/// Form-level validation failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SshFormError {
    #[error("at least one SSH hop is required")]
    NoHops,
    #[error("{} SSH field(s) are invalid", .0.len())]
    Fields(Vec<SshFieldError>),
}

/// Editable state of one hop (text buffers, unparsed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHopFormState {
    pub host: String,
    pub port: String,
    pub username: String,
    pub auth: SshAuthKind,
    /// Kept when switching auth away from KeyFile so toggling back is lossless.
    pub key_path: String,
    pub secret_policy: SshSecretPolicy,
}

impl Default for SshHopFormState {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: DEFAULT_SSH_PORT.to_string(),
            username: String::new(),
            auth: SshAuthKind::Password,
            key_path: String::new(),
            secret_policy: SshSecretPolicy::Save,
        }
    }
}

impl SshHopFormState {
    pub fn from_hop(hop: &SshHop, policy: SshSecretPolicy) -> Self {
        let (auth, key_path) = match &hop.auth {
            SshAuthMethod::Password => (SshAuthKind::Password, String::new()),
            SshAuthMethod::KeyFile { path } => (SshAuthKind::KeyFile, path.clone()),
            SshAuthMethod::Agent => (SshAuthKind::Agent, String::new()),
        };
        Self {
            host: hop.host.clone(),
            port: hop.port.to_string(),
            username: hop.username.clone(),
            auth,
            key_path,
            secret_policy: policy,
        }
    }

    fn field_mut(&mut self, field: SshHopField) -> Option<&mut String> {
        match field {
            SshHopField::Host => Some(&mut self.host),
            SshHopField::Port => Some(&mut self.port),
            SshHopField::Username => Some(&mut self.username),
            SshHopField::KeyPath if self.auth == SshAuthKind::KeyFile => Some(&mut self.key_path),
            SshHopField::KeyPath => None,
        }
    }

    fn field(&self, field: SshHopField) -> &str {
        match field {
            SshHopField::Host => &self.host,
            SshHopField::Port => &self.port,
            SshHopField::Username => &self.username,
            SshHopField::KeyPath => &self.key_path,
        }
    }

    /// Visible fields in tab order.
    fn visible_fields(&self) -> &'static [SshHopField] {
        if self.auth == SshAuthKind::KeyFile {
            &[
                SshHopField::Host,
                SshHopField::Port,
                SshHopField::Username,
                SshHopField::KeyPath,
            ]
        } else {
            &[SshHopField::Host, SshHopField::Port, SshHopField::Username]
        }
    }

    fn validate(&self, hop: usize, out: &mut Vec<SshFieldError>) -> Option<SshHop> {
        let start = out.len();
        let mut err = |field, message: &str| {
            out.push(SshFieldError {
                field: SshField::new(hop, field),
                message: message.to_string(),
            })
        };

        let host = self.host.trim();
        if host.is_empty() {
            err(SshHopField::Host, "Host is required");
        } else if host.chars().any(char::is_whitespace) {
            err(SshHopField::Host, "Host must not contain spaces");
        }

        let port = match self.port.trim().parse::<u16>() {
            Ok(0) | Err(_) => {
                err(SshHopField::Port, "Port must be 1–65535");
                0
            }
            Ok(p) => p,
        };

        let username = self.username.trim();
        if username.is_empty() {
            err(SshHopField::Username, "Username is required");
        }

        let auth = match self.auth {
            SshAuthKind::Password => SshAuthMethod::Password,
            SshAuthKind::Agent => SshAuthMethod::Agent,
            SshAuthKind::KeyFile => {
                let path = self.key_path.trim();
                if path.is_empty() {
                    err(SshHopField::KeyPath, "Key file path is required");
                }
                SshAuthMethod::KeyFile {
                    path: path.to_string(),
                }
            }
        };

        (out.len() == start).then(|| SshHop::new(host, port, username, auth))
    }
}

/// Agent availability shown next to the "Agent" auth option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub label: String,
    pub available: bool,
}

impl AgentStatus {
    pub fn from_provider(provider: &dyn SshAgentProvider) -> Self {
        Self {
            label: provider.label().to_string(),
            available: provider.is_available(),
        }
    }

    /// Probe [`db_transport::ssh::default_agent_provider`]. May touch the OS
    /// (named pipe / socket); call when the form opens, not every frame.
    pub fn probe_default() -> Self {
        Self::from_provider(db_transport::ssh::default_agent_provider().as_ref())
    }
}

impl Default for AgentStatus {
    fn default() -> Self {
        Self {
            label: "SSH agent".into(),
            available: false,
        }
    }
}

/// Mouse actions emitted by [`render_ssh_profile_form`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshFormAction {
    ToggleEnabled,
    AddHop,
    RemoveHop(usize),
    MoveHopUp(usize),
    MoveHopDown(usize),
    SetAuth(usize, SshAuthKind),
    ToggleSecretPolicy(usize),
    /// Handled by the host view (set its focus + `window.focus(..)`).
    Focus(SshField),
}

/// Pure state of the SSH section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshProfileFormState {
    pub enabled: bool,
    pub hops: Vec<SshHopFormState>,
    pub keepalive_secs: u32,
    pub connect_timeout_ms: u64,
    pub agent: AgentStatus,
    /// Errors from the last [`Self::validate`]; cleared per field on edit.
    pub errors: Vec<SshFieldError>,
}

impl Default for SshProfileFormState {
    fn default() -> Self {
        let defaults = SshTunnelConfig::single(SshHop::new(
            "",
            DEFAULT_SSH_PORT,
            "",
            SshAuthMethod::Password,
        ));
        Self {
            enabled: false,
            hops: vec![SshHopFormState::default()],
            keepalive_secs: defaults.keepalive_secs,
            connect_timeout_ms: defaults.connect_timeout_ms,
            agent: AgentStatus::default(),
            errors: Vec::new(),
        }
    }
}

impl SshProfileFormState {
    /// Disabled form with one empty hop (for "New connection").
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder: set agent availability.
    pub fn with_agent(mut self, agent: AgentStatus) -> Self {
        self.agent = agent;
        self
    }

    /// Enabled form from an existing config (policies default to `Save`).
    pub fn from_config(config: &SshTunnelConfig) -> Self {
        let mut s = Self {
            enabled: true,
            hops: config
                .hops
                .iter()
                .map(|h| SshHopFormState::from_hop(h, SshSecretPolicy::Save))
                .collect(),
            keepalive_secs: config.keepalive_secs,
            connect_timeout_ms: config.connect_timeout_ms,
            ..Self::default()
        };
        if s.hops.is_empty() {
            s.hops.push(SshHopFormState::default());
        }
        s
    }

    /// Form from the persisted profile value (`None` = SSH disabled).
    pub fn from_settings(settings: Option<&SshProfileSettings>) -> Self {
        match settings {
            None => Self::default(),
            Some(st) => {
                let mut s = Self::from_config(&st.tunnel);
                for (i, hop) in s.hops.iter_mut().enumerate() {
                    hop.secret_policy = st.policy_for(i);
                }
                s
            }
        }
    }

    /// All field errors for the current buffers (does not store them).
    pub fn field_errors(&self) -> Vec<SshFieldError> {
        let mut out = Vec::new();
        for (i, hop) in self.hops.iter().enumerate() {
            hop.validate(i, &mut out);
        }
        out
    }

    /// Validate and store errors for rendering. Returns `true` when valid.
    pub fn validate(&mut self) -> bool {
        // A disabled tunnel is never used, so its (empty-by-default) hop must not block saving.
        if !self.enabled {
            self.errors.clear();
            return true;
        }
        self.errors = self.field_errors();
        self.errors.is_empty() && !self.hops.is_empty()
    }

    /// Build the tunnel config (ignores `enabled`).
    pub fn to_config(&self) -> Result<SshTunnelConfig, SshFormError> {
        if self.hops.is_empty() {
            return Err(SshFormError::NoHops);
        }
        let mut errors = Vec::new();
        let hops: Vec<SshHop> = self
            .hops
            .iter()
            .enumerate()
            .filter_map(|(i, h)| h.validate(i, &mut errors))
            .collect();
        if !errors.is_empty() {
            return Err(SshFormError::Fields(errors));
        }
        let config = SshTunnelConfig {
            hops,
            keepalive_secs: self.keepalive_secs,
            connect_timeout_ms: self.connect_timeout_ms,
        };
        // Defence in depth: the transport's own validator must agree.
        config.validate().map_err(|e| {
            SshFormError::Fields(vec![SshFieldError {
                field: SshField::new(0, SshHopField::Host),
                message: e.to_string(),
            }])
        })?;
        Ok(config)
    }

    /// Secret policy per hop, aligned with `to_config().hops`.
    pub fn secret_policies(&self) -> Vec<SshSecretPolicy> {
        self.hops.iter().map(|h| h.secret_policy).collect()
    }

    /// Persisted value: `Ok(None)` when SSH is disabled.
    pub fn to_settings(&self) -> Result<Option<SshProfileSettings>, SshFormError> {
        if !self.enabled {
            return Ok(None);
        }
        Ok(Some(SshProfileSettings {
            tunnel: self.to_config()?,
            secret_policies: self.secret_policies(),
        }))
    }

    /// First error message for `field`, if any.
    pub fn error_for(&self, field: SshField) -> Option<&str> {
        self.errors
            .iter()
            .find(|e| e.field == field)
            .map(|e| e.message.as_str())
    }

    fn clear_error(&mut self, field: SshField) {
        self.errors.retain(|e| e.field != field);
    }

    /// Mutable buffer for `field` (`None` if the hop or field does not exist,
    /// e.g. KeyPath while auth != KeyFile).
    pub fn field_mut(&mut self, field: SshField) -> Option<&mut String> {
        self.hops.get_mut(field.hop)?.field_mut(field.field)
    }

    /// Current text of `field` (empty if missing).
    pub fn field_value(&self, field: SshField) -> &str {
        self.hops
            .get(field.hop)
            .map_or("", |h| h.field(field.field))
    }

    /// Append typed / pasted text (control chars and newlines dropped; ports
    /// keep digits only, max 5). Returns `true` if anything changed.
    pub fn insert_text(&mut self, field: SshField, text: &str) -> bool {
        let numeric = field.is_numeric();
        let Some(buf) = self.field_mut(field) else {
            return false;
        };
        let before = buf.len();
        for ch in text.chars() {
            if ch.is_control() || (numeric && (!ch.is_ascii_digit() || buf.len() >= 5)) {
                continue;
            }
            buf.push(ch);
        }
        let changed = buf.len() != before;
        if changed {
            self.clear_error(field);
        }
        changed
    }

    /// Delete the last character. Returns `true` if anything changed.
    pub fn backspace(&mut self, field: SshField) -> bool {
        let changed = self.field_mut(field).and_then(String::pop).is_some();
        if changed {
            self.clear_error(field);
        }
        changed
    }

    /// Tab order over all visible fields of all hops (wraps around).
    pub fn next_field(&self, current: Option<SshField>) -> Option<SshField> {
        let order: Vec<SshField> = self
            .hops
            .iter()
            .enumerate()
            .flat_map(|(i, h)| h.visible_fields().iter().map(move |f| SshField::new(i, *f)))
            .collect();
        let first = order.first().copied();
        match current.and_then(|c| order.iter().position(|f| *f == c)) {
            Some(pos) => order.get(pos + 1).copied().or(first),
            None => first,
        }
    }

    /// Drop focus that no longer points at an editable field (after removal or
    /// auth change).
    pub fn sanitize_focus(&self, focus: Option<SshField>) -> Option<SshField> {
        let f = focus?;
        let hop = self.hops.get(f.hop)?;
        hop.visible_fields().contains(&f.field).then_some(f)
    }

    pub fn add_hop(&mut self) {
        // New hops inherit the previous hop's username as a convenience.
        let username = self
            .hops
            .last()
            .map(|h| h.username.clone())
            .unwrap_or_default();
        self.hops.push(SshHopFormState {
            username,
            ..SshHopFormState::default()
        });
    }

    /// Remove hop `i`; the last remaining hop cannot be removed.
    pub fn remove_hop(&mut self, i: usize) -> bool {
        if self.hops.len() <= 1 || i >= self.hops.len() {
            return false;
        }
        self.hops.remove(i);
        self.errors = Vec::new();
        true
    }

    pub fn move_hop_up(&mut self, i: usize) -> bool {
        if i == 0 || i >= self.hops.len() {
            return false;
        }
        self.hops.swap(i - 1, i);
        self.errors = Vec::new();
        true
    }

    pub fn move_hop_down(&mut self, i: usize) -> bool {
        if i + 1 >= self.hops.len() {
            return false;
        }
        self.hops.swap(i, i + 1);
        self.errors = Vec::new();
        true
    }

    /// Apply a structural action. [`SshFormAction::Focus`] is a no-op here.
    pub fn apply(&mut self, action: SshFormAction) {
        match action {
            SshFormAction::ToggleEnabled => {
                self.enabled = !self.enabled;
                if self.hops.is_empty() {
                    self.hops.push(SshHopFormState::default());
                }
            }
            SshFormAction::AddHop => self.add_hop(),
            SshFormAction::RemoveHop(i) => {
                self.remove_hop(i);
            }
            SshFormAction::MoveHopUp(i) => {
                self.move_hop_up(i);
            }
            SshFormAction::MoveHopDown(i) => {
                self.move_hop_down(i);
            }
            SshFormAction::SetAuth(i, kind) => {
                if let Some(h) = self.hops.get_mut(i) {
                    h.auth = kind;
                    self.clear_error(SshField::new(i, SshHopField::KeyPath));
                }
            }
            SshFormAction::ToggleSecretPolicy(i) => {
                if let Some(h) = self.hops.get_mut(i) {
                    h.secret_policy = h.secret_policy.toggle();
                }
            }
            SshFormAction::Focus(_) => {}
        }
    }

    /// Role caption of hop `i` in the chain.
    pub fn hop_role(&self, i: usize) -> &'static str {
        match (i, self.hops.len()) {
            (_, 1) => "SSH host · forwards to database",
            (0, _) => "Entry host",
            (i, n) if i + 1 == n => "Last hop · forwards to database",
            _ => "Jump host",
        }
    }
}

// =============================================================================
// Render
// =============================================================================

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

type ActionCb = Rc<dyn Fn(SshFormAction, &mut Window, &mut App)>;

fn click(
    cb: &ActionCb,
    action: SshFormAction,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let cb = Rc::clone(cb);
    move |_ev, window, cx| cb(action, window, cx)
}

fn caption(text: impl Into<gpui::SharedString>, tokens: &ThemeTokens) -> gpui::Div {
    div()
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_secondary)
        .child(text.into())
}

fn render_text_field(
    state: &SshProfileFormState,
    field: SshField,
    label: &'static str,
    placeholder: &'static str,
    focused: Option<SshField>,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> gpui::Div {
    let value = state.field_value(field);
    let is_focused = focused == Some(field);
    let error = state.error_for(field);
    let mut display = if value.is_empty() {
        placeholder.to_string()
    } else {
        value.to_string()
    };
    if is_focused {
        display.push('|');
    }
    let border = if error.is_some() {
        tokens.danger
    } else if is_focused {
        tokens.border_focus
    } else {
        tokens.border_default
    };
    let focus_cb = Rc::clone(cb);
    let id_base = match field.field {
        SshHopField::Host => "ssh-host",
        SshHopField::Port => "ssh-port",
        SshHopField::Username => "ssh-user",
        SshHopField::KeyPath => "ssh-key",
    };

    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(caption(label, tokens))
        .child(
            div()
                .id((id_base, field.hop))
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_input)
                .border_1()
                .border_color(border)
                .font_family(if field.field == SshHopField::KeyPath {
                    tokens.font_mono.clone()
                } else {
                    tokens.font_sans.clone()
                })
                .text_size(px(tokens.text_sm))
                .text_color(if value.is_empty() {
                    tokens.text_muted
                } else {
                    tokens.text_primary
                })
                .cursor_text()
                .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                    focus_cb(SshFormAction::Focus(field), window, cx)
                })
                .child(display),
        );
    if let Some(msg) = error {
        col = col.child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.danger)
                .child(msg.to_string()),
        );
    }
    col
}

fn render_auth_selector(
    state: &SshProfileFormState,
    hop_index: usize,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> gpui::Div {
    let selected = state.hops[hop_index].auth;
    let mut row = div()
        .flex()
        .flex_row()
        .w_full()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle);
    for (k, kind) in SshAuthKind::ALL.into_iter().enumerate() {
        let is_sel = kind == selected;
        let hover_bg = tokens.bg_hover;
        let mut seg = div()
            .id(("ssh-auth", hop_index * 8 + k))
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .h(px(24.0))
            .rounded(px(tokens.radius_sm - 1.0))
            .border_1()
            .font_family(tokens.font_sans.clone())
            .text_size(px(tokens.text_sm))
            .cursor_pointer()
            .child(kind.label())
            .on_click(click(cb, SshFormAction::SetAuth(hop_index, kind)));
        if kind == SshAuthKind::Agent {
            let dot = if state.agent.available {
                tokens.success
            } else {
                tokens.text_disabled
            };
            seg = seg.child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(dot));
        }
        seg = if is_sel {
            seg.bg(tokens.bg_selected)
                .border_color(with_alpha(tokens.accent, 0.55))
                .text_color(tokens.text_primary)
                .font_weight(FontWeight::SEMIBOLD)
        } else {
            seg.border_color(gpui::transparent_black())
                .text_color(tokens.text_secondary)
                .hover(move |s| s.bg(hover_bg))
        };
        row = row.child(seg);
    }
    row
}

fn render_hop(
    state: &SshProfileFormState,
    i: usize,
    focused: Option<SshField>,
    tokens: &ThemeTokens,
    cb: &ActionCb,
) -> AnyElement {
    let hop = &state.hops[i];
    let n = state.hops.len();

    let mut controls = div().flex().flex_row().items_center().gap(px(2.0));
    if i > 0 {
        controls = controls.child(
            button_base(("ssh-hop-up", i), "↑", ButtonVariant::Ghost, tokens)
                .on_click(click(cb, SshFormAction::MoveHopUp(i))),
        );
    }
    if i + 1 < n {
        controls = controls.child(
            button_base(("ssh-hop-down", i), "↓", ButtonVariant::Ghost, tokens)
                .on_click(click(cb, SshFormAction::MoveHopDown(i))),
        );
    }
    if n > 1 {
        controls = controls.child(
            button_base(
                ("ssh-hop-remove", i),
                "Remove",
                ButtonVariant::Ghost,
                tokens,
            )
            .on_click(click(cb, SshFormAction::RemoveHop(i))),
        );
    }

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(with_alpha(tokens.accent, 0.16))
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.accent)
                        .child(format!("HOP {}", i + 1)),
                )
                .child(caption(state.hop_role(i), tokens)),
        )
        .child(controls);

    let host_row = div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .child(div().flex_1().child(render_text_field(
            state,
            SshField::new(i, SshHopField::Host),
            "Host",
            "bastion.example.com",
            focused,
            tokens,
            cb,
        )))
        .child(div().w(px(80.0)).child(render_text_field(
            state,
            SshField::new(i, SshHopField::Port),
            "Port",
            "22",
            focused,
            tokens,
            cb,
        )));

    let mut card = div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .p(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_surface)
        .border_1()
        .border_color(tokens.border_subtle)
        .child(header)
        .child(host_row)
        .child(render_text_field(
            state,
            SshField::new(i, SshHopField::Username),
            "Username",
            "ubuntu",
            focused,
            tokens,
            cb,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(caption("Authentication", tokens))
                .child(render_auth_selector(state, i, tokens, cb)),
        );

    match hop.auth {
        SshAuthKind::KeyFile => {
            card = card.child(render_text_field(
                state,
                SshField::new(i, SshHopField::KeyPath),
                "Private key (OpenSSH or .ppk)",
                "C:\\Users\\me\\.ssh\\id_ed25519",
                focused,
                tokens,
                cb,
            ));
        }
        SshAuthKind::Agent => {
            let (text, color) = if state.agent.available {
                (format!("{} detected", state.agent.label), tokens.success)
            } else {
                (format!("{} not running", state.agent.label), tokens.warning)
            };
            card = card.child(div().flex().child(status_pill(text, color, tokens)));
        }
        SshAuthKind::Password => {}
    }

    if hop.auth.uses_secret() {
        let secret_name = if hop.auth == SshAuthKind::KeyFile {
            "Passphrase (if encrypted)"
        } else {
            "Password"
        };
        let hover_bg = tokens.bg_hover;
        card = card.child(
            div()
                .id(("ssh-secret-policy", i))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(tokens.spacing_sm))
                .py(px(4.0))
                .rounded(px(tokens.radius_sm))
                .border_1()
                .border_color(tokens.border_subtle)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(click(cb, SshFormAction::ToggleSecretPolicy(i)))
                .child(caption(secret_name, tokens))
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_xs))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.text_primary)
                        .child(hop.secret_policy.label()),
                ),
        );
    }

    card.into_any_element()
}

/// SSH section to embed inside the connection-profile modal. `focused` is the
/// host view's current SSH field focus (if any).
pub fn render_ssh_profile_form(
    state: &SshProfileFormState,
    focused: Option<SshField>,
    tokens: &ThemeTokens,
    on_action: impl Fn(SshFormAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb: ActionCb = Rc::new(on_action);
    let hover_bg = tokens.bg_hover;

    let check_box = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(px(16.0))
        .h(px(16.0))
        .rounded(px(3.0))
        .border_1()
        .bg(if state.enabled {
            tokens.accent
        } else {
            tokens.bg_surface_elevated
        })
        .border_color(if state.enabled {
            tokens.accent_hover
        } else {
            tokens.border_strong
        })
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(tokens.text_primary)
        .child(if state.enabled { "✓" } else { "" });

    let toggle = div()
        .id("ssh-enable-toggle")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_sm))
        .py(px(6.0))
        .rounded(px(tokens.radius_sm))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(click(&cb, SshFormAction::ToggleEnabled))
        .child(check_box)
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_sm))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.text_primary)
                        .child("Connect through SSH tunnel"),
                )
                .child(caption(
                    "Host key is verified on first connect (mandatory)",
                    tokens,
                )),
        );

    let mut section = div()
        .id("ssh-profile-form")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .child(toggle);

    if state.enabled {
        for i in 0..state.hops.len() {
            section = section.child(render_hop(state, i, focused, tokens, &cb));
        }
        section = section.child(
            div().flex().flex_row().child(
                button_base(
                    "ssh-add-hop",
                    "+ Add jump host",
                    ButtonVariant::Secondary,
                    tokens,
                )
                .on_click(click(&cb, SshFormAction::AddHop)),
            ),
        );
    }

    section.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(host: &str, user: &str, auth: SshAuthKind) -> SshHopFormState {
        SshHopFormState {
            host: host.into(),
            port: "22".into(),
            username: user.into(),
            auth,
            key_path: if auth == SshAuthKind::KeyFile {
                "C:/keys/id".into()
            } else {
                String::new()
            },
            secret_policy: SshSecretPolicy::Save,
        }
    }

    fn three_hops() -> SshProfileFormState {
        SshProfileFormState {
            enabled: true,
            hops: vec![
                filled("a", "u1", SshAuthKind::Agent),
                filled("b", "u2", SshAuthKind::Password),
                filled("c", "u3", SshAuthKind::KeyFile),
            ],
            ..SshProfileFormState::default()
        }
    }

    fn hosts(s: &SshProfileFormState) -> Vec<&str> {
        s.hops.iter().map(|h| h.host.as_str()).collect()
    }

    #[test]
    fn defaults() {
        let s = SshProfileFormState::new();
        assert!(!s.enabled);
        assert_eq!(s.hops.len(), 1);
        assert_eq!(s.hops[0].port, "22");
        assert_eq!(s.to_settings().unwrap(), None);
    }

    #[test]
    fn disabled_tunnel_validates_even_with_the_empty_default_hop() {
        // Regression: a new profile without SSH could not be saved ("Fix the highlighted
        // SSH tunnel fields") because the unused empty hop was validated.
        let mut s = SshProfileFormState::new();
        assert!(!s.enabled);
        assert!(s.validate());
        assert!(s.errors.is_empty());
        assert_eq!(s.to_settings().unwrap(), None);

        // Enabling it makes the same empty hop invalid again; disabling clears the errors.
        s.enabled = true;
        assert!(!s.validate());
        assert!(!s.errors.is_empty());
        s.enabled = false;
        assert!(s.validate());
        assert!(s.errors.is_empty());
    }

    #[test]
    fn validation_reports_field_errors() {
        let mut s = SshProfileFormState::new();
        s.enabled = true;
        s.hops[0].port = "0".into();
        s.hops[0].auth = SshAuthKind::KeyFile;
        assert!(!s.validate());
        let f = |field| SshField::new(0, field);
        assert_eq!(s.error_for(f(SshHopField::Host)), Some("Host is required"));
        assert!(s.error_for(f(SshHopField::Port)).is_some());
        assert_eq!(
            s.error_for(f(SshHopField::Username)),
            Some("Username is required")
        );
        assert!(s.error_for(f(SshHopField::KeyPath)).is_some());
        assert!(matches!(s.to_config(), Err(SshFormError::Fields(e)) if e.len() == 4));

        // Port overflow and host with spaces.
        s.hops[0].port = "70000".into();
        s.hops[0].host = "a b".into();
        assert!(!s.validate());
        assert_eq!(
            s.error_for(f(SshHopField::Host)),
            Some("Host must not contain spaces")
        );
        assert!(s.error_for(f(SshHopField::Port)).is_some());

        // Editing a field clears only its error.
        assert!(s.insert_text(f(SshHopField::Username), "deploy"));
        assert!(s.error_for(f(SshHopField::Username)).is_none());
        assert!(s.error_for(f(SshHopField::Host)).is_some());

        // Errors on hop 2 are attributed to hop index 1.
        let mut t = three_hops();
        t.hops[1].host.clear();
        assert!(!t.validate());
        assert_eq!(t.errors.len(), 1);
        assert_eq!(t.errors[0].field, SshField::new(1, SshHopField::Host));
    }

    #[test]
    fn empty_hop_list_is_rejected() {
        let mut s = three_hops();
        s.hops.clear();
        assert_eq!(s.to_config(), Err(SshFormError::NoHops));
        assert!(!s.validate());
    }

    #[test]
    fn config_roundtrip_with_policies() {
        let mut s = three_hops();
        s.hops[1].secret_policy = SshSecretPolicy::AlwaysAsk;
        s.hops[0].host = "  Bastion  ".into();
        let settings = s.to_settings().unwrap().unwrap();
        let cfg = &settings.tunnel;
        assert_eq!(cfg.hops.len(), 3);
        assert_eq!(cfg.hops[0].host, "Bastion");
        assert_eq!(cfg.hops[0].auth, SshAuthMethod::Agent);
        assert_eq!(cfg.hops[1].auth, SshAuthMethod::Password);
        assert_eq!(
            cfg.hops[2].auth,
            SshAuthMethod::KeyFile {
                path: "C:/keys/id".into()
            }
        );
        assert_eq!(
            settings.secret_policies,
            vec![
                SshSecretPolicy::Save,
                SshSecretPolicy::AlwaysAsk,
                SshSecretPolicy::Save
            ]
        );

        let back = SshProfileFormState::from_settings(Some(&settings));
        assert!(back.enabled);
        assert_eq!(back.to_settings().unwrap().unwrap(), settings);

        // JSON roundtrip of the persisted value.
        let json = serde_json::to_string(&settings).unwrap();
        let parsed: SshProfileSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, settings);

        // from_config keeps keepalive/timeout and defaults policies.
        let mut cfg2 = cfg.clone();
        cfg2.keepalive_secs = 5;
        cfg2.connect_timeout_ms = 1234;
        let f = SshProfileFormState::from_config(&cfg2);
        assert_eq!(f.to_config().unwrap(), cfg2);
        assert!(
            f.secret_policies()
                .iter()
                .all(|p| *p == SshSecretPolicy::Save)
        );
    }

    #[test]
    fn hop_reordering_add_remove() {
        let mut s = three_hops();
        s.apply(SshFormAction::MoveHopUp(0)); // no-op
        assert_eq!(hosts(&s), ["a", "b", "c"]);
        s.apply(SshFormAction::MoveHopDown(2)); // no-op
        assert_eq!(hosts(&s), ["a", "b", "c"]);
        s.apply(SshFormAction::MoveHopUp(2));
        assert_eq!(hosts(&s), ["a", "c", "b"]);
        s.apply(SshFormAction::MoveHopDown(0));
        assert_eq!(hosts(&s), ["c", "a", "b"]);
        assert_eq!(s.to_config().unwrap().entry_hop().unwrap().host, "c");

        s.apply(SshFormAction::RemoveHop(1));
        assert_eq!(hosts(&s), ["c", "b"]);
        s.apply(SshFormAction::RemoveHop(9)); // out of range
        s.apply(SshFormAction::RemoveHop(0));
        s.apply(SshFormAction::RemoveHop(0)); // last hop stays
        assert_eq!(hosts(&s), ["b"]);

        s.apply(SshFormAction::AddHop);
        assert_eq!(s.hops.len(), 2);
        assert_eq!(s.hops[1].username, "u2");
        assert_eq!(s.hops[1].port, "22");
        assert_eq!(s.hop_role(0), "Entry host");
        assert_eq!(s.hop_role(1), "Last hop · forwards to database");
    }

    #[test]
    fn text_entry_rules_and_focus() {
        let mut s = three_hops();
        let port = SshField::new(0, SshHopField::Port);
        s.hops[0].port.clear();
        assert!(s.insert_text(port, "2a2\n2x"));
        assert_eq!(s.hops[0].port, "222");
        s.insert_text(port, "123456");
        assert_eq!(s.hops[0].port, "22212");
        assert!(s.backspace(port));
        assert_eq!(s.hops[0].port, "2221");

        // KeyPath only editable with KeyFile auth.
        let key0 = SshField::new(0, SshHopField::KeyPath);
        assert!(!s.insert_text(key0, "x"));
        assert_eq!(s.sanitize_focus(Some(key0)), None);
        s.apply(SshFormAction::SetAuth(0, SshAuthKind::KeyFile));
        assert!(s.insert_text(key0, "k"));
        assert_eq!(s.sanitize_focus(Some(key0)), Some(key0));
        // Switching away keeps the buffer (lossless toggle) but drops focus.
        s.apply(SshFormAction::SetAuth(0, SshAuthKind::Password));
        assert_eq!(s.hops[0].key_path, "k");
        assert_eq!(s.sanitize_focus(Some(key0)), None);

        // Tab order: hop0 (3 fields) → hop1 (3) → hop2 (4, keyfile) → wrap.
        let mut f = s.next_field(None);
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(f.unwrap());
            f = s.next_field(f);
        }
        assert_eq!(seen[0], SshField::new(0, SshHopField::Host));
        assert_eq!(seen[3], SshField::new(1, SshHopField::Host));
        assert_eq!(seen[9], SshField::new(2, SshHopField::KeyPath));
        assert_eq!(f, Some(SshField::new(0, SshHopField::Host)));

        // Focus on removed hop is dropped.
        s.apply(SshFormAction::RemoveHop(2));
        assert_eq!(
            s.sanitize_focus(Some(SshField::new(2, SshHopField::Host))),
            None
        );
    }

    #[test]
    fn toggles() {
        let mut s = SshProfileFormState::new();
        s.apply(SshFormAction::ToggleEnabled);
        assert!(s.enabled);
        s.apply(SshFormAction::ToggleSecretPolicy(0));
        assert_eq!(s.hops[0].secret_policy, SshSecretPolicy::AlwaysAsk);
        s.apply(SshFormAction::Focus(SshField::new(0, SshHopField::Host)));
        assert_eq!(s.hops.len(), 1);
    }

    #[test]
    fn agent_status_from_provider() {
        struct Fake;
        impl SshAgentProvider for Fake {
            fn label(&self) -> &'static str {
                "Pageant"
            }
            fn is_available(&self) -> bool {
                true
            }
        }
        let a = AgentStatus::from_provider(&Fake);
        assert_eq!(
            a,
            AgentStatus {
                label: "Pageant".into(),
                available: true
            }
        );
        // Probing the real default must not panic on any platform.
        let _ = AgentStatus::probe_default();
    }
}
