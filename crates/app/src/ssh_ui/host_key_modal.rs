//! Mandatory SSH host-key verification modal.
//!
//! * First connect ([`HostKeyModalKind::FirstConnect`]): exactly **Accept** and
//!   **Reject**. No "skip", no "don't ask again", no bypass.
//! * Pinned key changed ([`HostKeyModalKind::Mismatch`]): hard error showing the
//!   pinned vs presented fingerprint with only **Close**. Nothing in this
//!   module can accept a mismatching key.
//! * Escape / backdrop / dropping the state = Reject.

use std::fmt;
use std::rc::Rc;

use db_transport::ssh::{HostKeyFingerprint, HostKeyVerdict};
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, hsla, px,
};
use tokio::sync::oneshot;
use ui_kit::{ButtonVariant, ThemeTokens, button_base};

use super::verifier::{HostKeyMismatchNotice, HostKeyPromptRequest};

/// Buttons a modal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostKeyModalAction {
    Accept,
    Reject,
    /// Mismatch variant only (equivalent to Reject).
    Close,
}

impl HostKeyModalAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Accept => "Accept",
            Self::Reject => "Reject",
            Self::Close => "Close",
        }
    }
}

const FIRST_CONNECT_ACTIONS: [HostKeyModalAction; 2] =
    [HostKeyModalAction::Reject, HostKeyModalAction::Accept];
const MISMATCH_ACTIONS: [HostKeyModalAction; 1] = [HostKeyModalAction::Close];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyModalKind {
    FirstConnect,
    Mismatch { pinned: HostKeyFingerprint },
}

/// State of the host-key modal. Owns the verifier's reply channel for the
/// first-connect variant; resolving or dropping it always answers.
pub struct HostKeyModalState {
    pub profile_id: String,
    pub profile_name: String,
    pub hop_index: usize,
    pub hop_count: usize,
    pub host: String,
    pub port: u16,
    pub presented: HostKeyFingerprint,
    pub kind: HostKeyModalKind,
    reply: Option<oneshot::Sender<HostKeyVerdict>>,
}

impl fmt::Debug for HostKeyModalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostKeyModalState")
            .field("profile_id", &self.profile_id)
            .field("hop_index", &self.hop_index)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("presented", &self.presented)
            .field("kind", &self.kind)
            .field("pending", &self.reply.is_some())
            .finish()
    }
}

impl HostKeyModalState {
    /// First-connect prompt from the verifier.
    pub fn from_prompt(req: HostKeyPromptRequest) -> Self {
        Self {
            profile_id: req.profile_id,
            profile_name: req.profile_name,
            hop_index: req.check.hop_index,
            hop_count: req.hop_count,
            host: req.check.host,
            port: req.check.port,
            presented: req.check.fingerprint,
            kind: HostKeyModalKind::FirstConnect,
            reply: Some(req.reply),
        }
    }

    /// Hard mismatch error (the verifier already rejected).
    pub fn from_mismatch(notice: HostKeyMismatchNotice) -> Self {
        Self {
            profile_id: notice.profile_id,
            profile_name: notice.profile_name,
            hop_index: notice.check.hop_index,
            hop_count: notice.hop_count,
            host: notice.check.host,
            port: notice.check.port,
            presented: notice.check.fingerprint,
            kind: HostKeyModalKind::Mismatch {
                pinned: notice.pinned,
            },
            reply: None,
        }
    }

    pub fn is_mismatch(&self) -> bool {
        matches!(self.kind, HostKeyModalKind::Mismatch { .. })
    }

    /// The only buttons this modal renders.
    pub fn available_actions(&self) -> &'static [HostKeyModalAction] {
        match self.kind {
            HostKeyModalKind::FirstConnect => &FIRST_CONNECT_ACTIONS,
            HostKeyModalKind::Mismatch { .. } => &MISMATCH_ACTIONS,
        }
    }

    /// Resolve the modal. Returns the verdict actually sent; an action not
    /// offered by this variant (e.g. Accept on a mismatch) resolves as Reject.
    /// The modal should be closed afterwards.
    pub fn resolve(&mut self, action: HostKeyModalAction) -> HostKeyVerdict {
        let verdict = if action == HostKeyModalAction::Accept
            && self.kind == HostKeyModalKind::FirstConnect
        {
            HostKeyVerdict::Accept
        } else {
            HostKeyVerdict::Reject
        };
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(verdict);
        }
        verdict
    }

    /// Escape key / backdrop click.
    pub fn on_escape(&mut self) -> HostKeyVerdict {
        self.resolve(HostKeyModalAction::Reject)
    }

    /// `"hop 2 of 3"` style label.
    pub fn hop_label(&self) -> String {
        let total = self.hop_count.max(self.hop_index + 1);
        if total <= 1 {
            "SSH host".to_string()
        } else if self.hop_index == 0 {
            format!("Hop 1 of {total} · entry host")
        } else {
            format!("Hop {} of {total} · jump host", self.hop_index + 1)
        }
    }

    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

impl Drop for HostKeyModalState {
    fn drop(&mut self) {
        // Closing without an explicit answer is a rejection.
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(HostKeyVerdict::Reject);
        }
    }
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

fn kv_row(
    label: &'static str,
    value: String,
    mono: bool,
    color: Hsla,
    tokens: &ThemeTokens,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .gap(px(tokens.spacing_sm))
        .child(
            div()
                .w(px(96.0))
                .flex_none()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .font_family(if mono {
                    tokens.font_mono.clone()
                } else {
                    tokens.font_sans.clone()
                })
                .text_size(px(tokens.text_sm))
                .text_color(color)
                .child(value),
        )
}

fn fingerprint_box(
    caption: &'static str,
    fp: &HostKeyFingerprint,
    accent: Hsla,
    tokens: &ThemeTokens,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(with_alpha(accent, 0.45))
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(caption),
        )
        .child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_secondary)
                .child(fp.algorithm.clone()),
        )
        .child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_md))
                .text_color(tokens.text_primary)
                .child(fp.sha256.clone()),
        )
}

/// Render the modal (backdrop + card). The backdrop does NOT dismiss on click;
/// the host view maps Escape to [`HostKeyModalState::on_escape`].
pub fn render_host_key_modal(
    state: &HostKeyModalState,
    tokens: &ThemeTokens,
    on_action: impl Fn(HostKeyModalAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let mismatch = state.is_mismatch();
    let tone = if mismatch {
        tokens.danger
    } else {
        tokens.warning
    };

    let (badge, title, body) = if mismatch {
        (
            "HOST KEY CHANGED",
            "SSH host key does not match",
            "The server presented a different key than the one pinned for this host. \
             This can mean a man-in-the-middle attack or a reinstalled server. \
             The connection was refused. Verify the new key with your server \
             administrator; it cannot be accepted from here.",
        )
    } else {
        (
            "VERIFY HOST",
            "Verify SSH host key",
            "This host has not been seen before. Compare the fingerprint with the one \
             published by your server administrator before accepting. Accepting pins \
             this key; any future change will be refused.",
        )
    };

    let mut card = div()
        .id("host-key-modal-card")
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .w(px(520.0))
        .p(px(tokens.spacing_lg))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_surface_elevated)
        .border_1()
        .border_color(if mismatch {
            with_alpha(tokens.danger, 0.6)
        } else {
            tokens.border_strong
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(tokens.spacing_sm))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(tokens.radius_sm))
                        .bg(with_alpha(tone, 0.16))
                        .border_1()
                        .border_color(with_alpha(tone, 0.40))
                        .font_family(tokens.font_mono.clone())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tone)
                        .child(badge),
                )
                .child(
                    div()
                        .font_family(tokens.font_sans.clone())
                        .text_size(px(tokens.text_md))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.text_primary)
                        .child(title),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(kv_row(
                    "Profile",
                    state.profile_name.clone(),
                    false,
                    tokens.text_primary,
                    tokens,
                ))
                .child(kv_row(
                    "Host",
                    state.endpoint(),
                    true,
                    tokens.text_primary,
                    tokens,
                ))
                .child(kv_row(
                    "Chain",
                    state.hop_label(),
                    false,
                    tokens.text_secondary,
                    tokens,
                )),
        );

    card = match &state.kind {
        HostKeyModalKind::FirstConnect => card.child(fingerprint_box(
            "Presented key",
            &state.presented,
            tokens.accent,
            tokens,
        )),
        HostKeyModalKind::Mismatch { pinned } => card
            .child(fingerprint_box(
                "Pinned (trusted) key",
                pinned,
                tokens.text_muted,
                tokens,
            ))
            .child(fingerprint_box(
                "Presented key (refused)",
                &state.presented,
                tokens.danger,
                tokens,
            )),
    };

    card = card.child(
        div()
            .font_family(tokens.font_sans.clone())
            .text_size(px(tokens.text_xs))
            .text_color(tokens.text_secondary)
            .child(body),
    );

    let mut buttons = div()
        .flex()
        .flex_row()
        .justify_end()
        .gap(px(tokens.spacing_sm));
    for (idx, action) in state.available_actions().iter().copied().enumerate() {
        let variant = match action {
            HostKeyModalAction::Accept => ButtonVariant::Primary,
            HostKeyModalAction::Reject => ButtonVariant::Danger,
            HostKeyModalAction::Close => ButtonVariant::Secondary,
        };
        let cb = Rc::clone(&on_action);
        buttons = buttons.child(
            button_base(("host-key-action", idx), action.label(), variant, tokens)
                .on_click(move |_ev, window, cx| cb(action, window, cx)),
        );
    }
    card = card.child(buttons);

    div()
        .id("host-key-modal-backdrop")
        .absolute()
        .inset_0()
        // Clicks and scrolling must not reach the editor or grid behind.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0.0, 0.0, 0.0, 0.62))
        .p(px(tokens.spacing_lg))
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_transport::ssh::HostKeyCheck;

    fn fp(s: &str) -> HostKeyFingerprint {
        HostKeyFingerprint {
            algorithm: "ssh-ed25519".into(),
            sha256: format!("SHA256:{s}"),
        }
    }

    fn check(i: usize) -> HostKeyCheck {
        HostKeyCheck {
            hop_index: i,
            host: "bastion".into(),
            port: 22,
            fingerprint: fp("NEW"),
        }
    }

    fn prompt(i: usize) -> (HostKeyModalState, oneshot::Receiver<HostKeyVerdict>) {
        let (tx, rx) = oneshot::channel();
        let st = HostKeyModalState::from_prompt(HostKeyPromptRequest {
            profile_id: "p1".into(),
            profile_name: "Prod".into(),
            hop_count: 2,
            check: check(i),
            reply: tx,
        });
        (st, rx)
    }

    #[test]
    fn first_connect_offers_exactly_accept_and_reject() {
        let (st, _rx) = prompt(0);
        let acts = st.available_actions();
        assert_eq!(acts.len(), 2);
        assert!(acts.contains(&HostKeyModalAction::Accept));
        assert!(acts.contains(&HostKeyModalAction::Reject));
        assert_eq!(st.hop_label(), "Hop 1 of 2 · entry host");
        assert_eq!(st.endpoint(), "bastion:22");
    }

    #[test]
    fn accept_and_reject_send_verdicts() {
        let (mut st, mut rx) = prompt(1);
        assert_eq!(
            st.resolve(HostKeyModalAction::Accept),
            HostKeyVerdict::Accept
        );
        assert_eq!(rx.try_recv().unwrap(), HostKeyVerdict::Accept);

        let (mut st, mut rx) = prompt(0);
        assert_eq!(
            st.resolve(HostKeyModalAction::Reject),
            HostKeyVerdict::Reject
        );
        assert_eq!(rx.try_recv().unwrap(), HostKeyVerdict::Reject);
    }

    #[test]
    fn escape_and_drop_reject() {
        let (mut st, mut rx) = prompt(0);
        assert_eq!(st.on_escape(), HostKeyVerdict::Reject);
        assert_eq!(rx.try_recv().unwrap(), HostKeyVerdict::Reject);

        let (st, mut rx) = prompt(0);
        drop(st);
        assert_eq!(rx.try_recv().unwrap(), HostKeyVerdict::Reject);
    }

    #[test]
    fn mismatch_only_closes_and_can_never_accept() {
        let mut st = HostKeyModalState::from_mismatch(HostKeyMismatchNotice {
            profile_id: "p1".into(),
            profile_name: "Prod".into(),
            hop_count: 1,
            check: check(0),
            pinned: fp("OLD"),
        });
        assert!(st.is_mismatch());
        assert_eq!(st.available_actions(), &[HostKeyModalAction::Close]);
        assert_eq!(
            st.resolve(HostKeyModalAction::Accept),
            HostKeyVerdict::Reject
        );
        assert_eq!(
            st.resolve(HostKeyModalAction::Close),
            HostKeyVerdict::Reject
        );
        assert_eq!(st.kind, HostKeyModalKind::Mismatch { pinned: fp("OLD") });
        assert_eq!(st.presented, fp("NEW"));
        assert_eq!(st.hop_label(), "SSH host");
    }
}
