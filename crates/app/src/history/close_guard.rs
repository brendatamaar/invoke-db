//! `Q1` Close-Tab Guard wrapping `db_core::session::step`.
//!
//! Enforces the formal `Q1` invariant `InvNoCloseWithOpenTx`:
//! - Closing an `Idle` or `StreamingReadOnly` tab releases any internal read-only portal
//!   and closes immediately without prompting.
//! - Closing a tab with an explicit user transaction open (`InTransaction` or
//!   `Cancelling { return_to_tx: true }`) transitions to `TabState::ClosePromptPending`
//!   and emits `SessionEffect::ShowClosePrompt`.
//! - While an active query is still running inside the transaction, `Commit & Close` is
//!   blocked (leaving `ClosePromptPending` intact), while `Rollback & Close` is always allowed.

use db_core::session::{SessionCore, SessionEffect, SessionInput, SessionState, TabState, step};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use ui_kit::{
    BannerKind, ButtonVariant, PillTone, TextStyleExt, ThemeTokens, banner, button_base,
    overlay_card, pill,
};

/// Result of requesting to close an editor tab via [`request_close_tab`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseTabOutcome {
    /// Tab transitioned directly to `TabState::Closed` (no explicit user tx open;
    /// any `StreamingReadOnly` portal is released automatically).
    CloseNow { effects: Vec<SessionEffect> },
    /// An explicit user transaction is open; the UI must show a Commit / Rollback prompt.
    PromptCommitOrRollback { effects: Vec<SessionEffect> },
    /// Request was a no-op (e.g. tab already `Closed` or `ClosePromptPending`).
    Ignored,
}

/// UI modal state displayed when `Q1` transitions a tab into `TabState::ClosePromptPending`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseTabPromptState {
    pub tab_id: u64,
    pub tab_title: String,
    pub has_active_query_in_tx: bool,
}

impl CloseTabPromptState {
    /// Construct prompt state directly from the current `Q1` [`SessionCore`].
    #[must_use]
    pub fn from_session(tab_id: u64, tab_title: impl Into<String>, core: &SessionCore) -> Self {
        Self {
            tab_id,
            tab_title: tab_title.into(),
            has_active_query_in_tx: has_active_query_in_tx(core),
        }
    }
}

/// Returns `true` when an explicit user transaction currently has a running or
/// cancelling query (which blocks `ConfirmCloseCommit` in `Q1`).
#[must_use]
pub fn has_active_query_in_tx(core: &SessionCore) -> bool {
    match core.session {
        SessionState::InTransaction { active: Some(_) } => true,
        SessionState::Cancelling(c) => c.return_to_tx,
        _ => false,
    }
}

/// Step `Q1` with [`SessionInput::RequestCloseTab`].
///
/// - If an explicit user transaction is open (`TabState::ClosePromptPending`), returns
///   [`CloseTabOutcome::PromptCommitOrRollback`].
/// - If `Idle`, `Executing`, `StreamingReadOnly`, non-tx `Cancelling`, or `Disconnected`,
///   any portal is auto-released and [`CloseTabOutcome::CloseNow`] is returned.
/// - If the tab is already `Closed` or `ClosePromptPending`, returns [`CloseTabOutcome::Ignored`].
pub fn request_close_tab(core: &mut SessionCore) -> CloseTabOutcome {
    let (next, effects) = step(core, SessionInput::RequestCloseTab);
    *core = next;

    if effects.is_empty() {
        return CloseTabOutcome::Ignored;
    }

    match core.tab {
        TabState::ClosePromptPending => CloseTabOutcome::PromptCommitOrRollback { effects },
        TabState::Closed => CloseTabOutcome::CloseNow { effects },
        TabState::Open => CloseTabOutcome::Ignored,
    }
}

/// Confirm closing a prompted tab by committing its explicit user transaction (`Q1` `ConfirmCloseCommit`).
///
/// If an active query is still running in the transaction (or the tab is not in
/// `TabState::ClosePromptPending`), returns `Err(...)` while keeping `core` unchanged
/// (preserving `TabState::ClosePromptPending`).
pub fn confirm_close_with_commit(core: &mut SessionCore) -> Result<Vec<SessionEffect>, &'static str> {
    if core.tab != TabState::ClosePromptPending {
        return Err("close-tab prompt is not pending");
    }

    let (next, effects) = step(core, SessionInput::ConfirmCloseCommit);
    if next.tab == TabState::Closed {
        *core = next;
        Ok(effects)
    } else {
        Err("cannot commit while a query is still active in the transaction; cancel or rollback instead")
    }
}

/// Confirm closing a prompted tab by rolling back its explicit user transaction
/// (`Q1` `ConfirmCloseRollback`). Always allowed in an open user transaction and
/// settles to `TabState::Closed`.
pub fn confirm_close_with_rollback(core: &mut SessionCore) -> Vec<SessionEffect> {
    let (next, effects) = step(core, SessionInput::ConfirmCloseRollback);
    *core = next;
    effects
}

/// Dismiss the close-tab confirmation prompt and keep the tab open (`Q1` `CancelClosePrompt`).
pub fn cancel_close_prompt(core: &mut SessionCore) -> Vec<SessionEffect> {
    let (next, effects) = step(core, SessionInput::CancelClosePrompt);
    *core = next;
    effects
}

/// Mouse-first GPUI modal card for the `Q1` Close-Tab Guard (host wraps it in
/// [`ui_kit::modal_scrim`]).
///
/// Disables **Commit & Close** whenever `prompt.has_active_query_in_tx` is `true`,
/// while keeping **Rollback & Close** and **Cancel** enabled.
pub fn render_close_tab_prompt_modal(
    prompt: &CloseTabPromptState,
    tokens: &ThemeTokens,
    on_commit: impl Fn(&mut Window, &mut App) + 'static,
    on_rollback: impl Fn(&mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let title_text = format!("Close \"{}\" with open transaction?", prompt.tab_title);
    let description =
        "This tab has an uncommitted explicit transaction. Choose whether to commit or roll back changes before closing the session.";

    let commit_button: AnyElement = if prompt.has_active_query_in_tx {
        // Explicitly disabled when a query is still running inside the transaction (`Q1`).
        div()
            .id("btn-close-tab-commit-disabled")
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(tokens.control_height))
            .px(px(tokens.spacing_md))
            .rounded(px(tokens.radius_md))
            .border_1()
            .bg(tokens.bg_raised)
            .border_color(tokens.line)
            .text_style(&::tokens::TEXT_BODY_MEDIUM, tokens)
            .text_color(tokens.ink_faint)
            .cursor_default()
            .child("Commit & Close")
            .into_any_element()
    } else {
        button_base(
            "btn-close-tab-commit",
            "Commit & Close",
            ButtonVariant::Primary,
            tokens,
        )
        .on_click(move |_ev, window, cx| on_commit(window, cx))
        .into_any_element()
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .border_b_1()
        .border_color(tokens.line)
        .child(pill("Open TX", PillTone::Warning, tokens))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_style(&::tokens::TEXT_TITLE, tokens)
                .text_color(tokens.ink)
                .child(SharedString::from(title_text)),
        );

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(tokens.spacing_md))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .child(
            div()
                .text_style(&::tokens::TEXT_BODY, tokens)
                .text_color(tokens.ink_muted)
                .child(description),
        );

    if prompt.has_active_query_in_tx {
        body = body.child(banner(
            BannerKind::Warning,
            "A query is still active inside this transaction. Commit is disabled until it finishes; you may still Rollback & Close.",
            tokens,
        ));
    }

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(tokens.spacing_sm))
        .px(px(tokens.spacing_xl))
        .py(px(tokens.spacing_lg))
        .border_t_1()
        .border_color(tokens.line)
        .child(
            button_base(
                "btn-close-tab-cancel",
                "Cancel",
                ButtonVariant::Secondary,
                tokens,
            )
            .on_click(move |_ev, window, cx| on_cancel(window, cx)),
        )
        .child(
            button_base(
                "btn-close-tab-rollback",
                "Rollback & Close",
                ButtonVariant::Danger,
                tokens,
            )
            .on_click(move |_ev, window, cx| on_rollback(window, cx)),
        )
        .child(commit_button);

    overlay_card(tokens)
        .id("close-tab-guard-modal-card")
        .w(px(tokens.dialog_width))
        .child(header)
        .child(body)
        .child(footer)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use db_core::session::{QueryId, SessionMode};
    use ui_kit::theme;

    use super::*;

    fn open_tab(mode: SessionMode) -> SessionCore {
        let (core, _) = step(&SessionCore::closed(), SessionInput::OpenTab(mode));
        core
    }

    #[test]
    fn idle_tab_closes_immediately_without_prompt() {
        let mut core = open_tab(SessionMode::AutoCommit);
        let outcome = request_close_tab(&mut core);
        assert_eq!(
            outcome,
            CloseTabOutcome::CloseNow {
                effects: vec![SessionEffect::TabClosed]
            }
        );
        assert_eq!(core.tab, TabState::Closed);

        // Requesting close again on a closed tab is ignored.
        assert_eq!(request_close_tab(&mut core), CloseTabOutcome::Ignored);
    }

    #[test]
    fn streaming_readonly_portal_auto_releases_and_closes_without_prompt() {
        let mut core = open_tab(SessionMode::AutoCommit);
        let (next, _) = step(&core, SessionInput::ExecuteQuery);
        core = next;
        let (next, _) = step(
            &core,
            SessionInput::ReceivePage {
                qid: QueryId(1),
                count: 100,
                eof: false,
            },
        );
        core = next;
        assert!(matches!(core.session, SessionState::StreamingReadOnly(_)));

        let outcome = request_close_tab(&mut core);
        assert_eq!(
            outcome,
            CloseTabOutcome::CloseNow {
                effects: vec![
                    SessionEffect::ReleasePortal(QueryId(1)),
                    SessionEffect::QueryCancelled(QueryId(1)),
                    SessionEffect::CloseSession,
                    SessionEffect::TabClosed,
                ]
            }
        );
        assert_eq!(core.tab, TabState::Closed);
        assert!(!core.session_connected);
    }

    #[test]
    fn open_tx_prompts_and_supports_cancel_commit_and_rollback() {
        // Start in ManualCommit and finish a query so the session is TX_IDLE.
        let mut core = open_tab(SessionMode::ManualCommit);
        let (next, _) = step(&core, SessionInput::ExecuteQuery);
        core = next;
        let (next, _) = step(
            &core,
            SessionInput::ReceivePage {
                qid: QueryId(1),
                count: 5,
                eof: true,
            },
        );
        core = next;
        assert_eq!(core.session, SessionState::InTransaction { active: None });
        assert!(!has_active_query_in_tx(&core));

        // Request close -> must prompt, never close immediately.
        let outcome = request_close_tab(&mut core);
        assert_eq!(
            outcome,
            CloseTabOutcome::PromptCommitOrRollback {
                effects: vec![SessionEffect::ShowClosePrompt]
            }
        );
        assert_eq!(core.tab, TabState::ClosePromptPending);

        // Cancel returns cleanly to Open.
        let cancel_effs = cancel_close_prompt(&mut core);
        assert_eq!(cancel_effs, vec![SessionEffect::HideClosePrompt]);
        assert_eq!(core.tab, TabState::Open);

        // Re-request close -> ConfirmCloseCommit succeeds when tx is idle.
        assert!(matches!(
            request_close_tab(&mut core),
            CloseTabOutcome::PromptCommitOrRollback { .. }
        ));
        let commit_effs = confirm_close_with_commit(&mut core).expect("commit should succeed");
        assert_eq!(
            commit_effs,
            vec![
                SessionEffect::TxCommit,
                SessionEffect::CloseSession,
                SessionEffect::TabClosed,
            ]
        );
        assert_eq!(core.tab, TabState::Closed);
        assert!(!core.session_connected);
    }

    #[test]
    fn active_query_in_tx_blocks_commit_but_allows_rollback() {
        let mut core = open_tab(SessionMode::ManualCommit);
        let (next, _) = step(&core, SessionInput::ExecuteQuery);
        core = next;
        assert!(has_active_query_in_tx(&core));

        let outcome = request_close_tab(&mut core);
        assert_eq!(
            outcome,
            CloseTabOutcome::PromptCommitOrRollback {
                effects: vec![SessionEffect::ShowClosePrompt]
            }
        );
        assert_eq!(core.tab, TabState::ClosePromptPending);

        let prompt = CloseTabPromptState::from_session(7, "orders.sql", &core);
        assert!(prompt.has_active_query_in_tx);

        // Commit must be blocked and keep ClosePromptPending intact.
        let err = confirm_close_with_commit(&mut core).expect_err("commit must be blocked");
        assert!(err.contains("cannot commit"));
        assert_eq!(core.tab, TabState::ClosePromptPending);

        // Rollback is ALWAYS allowed and cleanly aborts query + rolls back tx + closes tab.
        let rb_effs = confirm_close_with_rollback(&mut core);
        assert_eq!(
            rb_effs,
            vec![
                SessionEffect::SendCancel(QueryId(1)),
                SessionEffect::ReleasePortal(QueryId(1)),
                SessionEffect::QueryCancelled(QueryId(1)),
                SessionEffect::TxRollback,
                SessionEffect::CloseSession,
                SessionEffect::TabClosed,
            ]
        );
        assert_eq!(core.tab, TabState::Closed);
        assert!(!core.session_connected);
    }

    #[test]
    fn close_tab_prompt_modal_builds_headlessly_in_both_modes() {
        let t = theme();

        let idle_tx_prompt = CloseTabPromptState {
            tab_id: 1,
            tab_title: "Query 1".into(),
            has_active_query_in_tx: false,
        };
        let _el_idle = render_close_tab_prompt_modal(
            &idle_tx_prompt,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _| {},
        );

        let active_tx_prompt = CloseTabPromptState {
            tab_id: 2,
            tab_title: "Query 2".into(),
            has_active_query_in_tx: true,
        };
        let _el_active = render_close_tab_prompt_modal(
            &active_tx_prompt,
            &t,
            |_, _| {},
            |_, _| {},
            |_, _| {},
        );
    }
}
