//! Window chrome: top bar, status bar, transient notices and the two small
//! dialogs (delete confirmation, password prompt).

use std::time::Duration;

use db_core::connection::ProfileState;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use ui_kit::{
    ButtonVariant, ICON_SIZE_SM, Icon, IconName, PillTone, TextStyleExt, ThemeTokens, button_base,
    divider_v, icon_button, kbd_hint, modal_scrim, overlay_card, pill, tooltip,
};

use crate::export_ui::engine_label;

use super::commands::UiCommand;
use super::menu::{item, theme_toggle_label};
use super::workspace::TabKind;
use super::{ActiveField, FluentWhen as _, InvokeDbView, PasswordPromptState, TabExtras};

pub(super) struct Toast {
    message: String,
    error: bool,
    seq: u64,
}

const TOAST_TIME: Duration = Duration::from_millis(2600);
const ERROR_TOAST_TIME: Duration = Duration::from_millis(8000);

/// Toasts wrap rather than run across the window.
const TOAST_MAX_WIDTH: f32 = 460.0;
/// The command palette trigger in the top bar.
const SEARCH_TRIGGER_WIDTH: f32 = 340.0;
/// Connection-state dot in the status bar.
const STATUS_DOT_SIZE: f32 = 6.0;

/// Failures stay on screen longer and are marked.
fn is_error_notice(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "fail",
        "error",
        "cannot",
        "could not",
        "refused",
        "denied",
        "dropped",
        "lost",
        "rejected",
        "read-only",
        "not started",
        "not found",
        "blocked",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

impl InvokeDbView {
    /// Turn a pending `notice` into a toast. Called once per render.
    pub(super) fn collect_notice(&mut self, cx: &mut Context<Self>) {
        if self.notice.is_empty() {
            return;
        }
        let message = std::mem::take(&mut self.notice);
        let error = is_error_notice(&message);
        self.toast_seq += 1;
        let seq = self.toast_seq;
        self.toast = Some(Toast {
            message,
            error,
            seq,
        });
        let time = if error { ERROR_TOAST_TIME } else { TOAST_TIME };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(time).await;
            let _ = this.update(cx, |view, cx| {
                if view.toast.as_ref().is_some_and(|t| t.seq == seq) {
                    view.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let toast = self.toast.as_ref()?;
        let t = &self.tokens;
        let (icon, color) = if toast.error {
            (IconName::Close, t.danger)
        } else {
            (IconName::Check, t.add_ink)
        };
        Some(
            overlay_card(t)
                .id("toast")
                .occlude()
                .absolute()
                .right(px(t.spacing_lg))
                .bottom(px(t.row_height + t.spacing_sm))
                .flex_row()
                .items_center()
                .gap(px(t.spacing_sm))
                .max_w(px(TOAST_MAX_WIDTH))
                .px(px(t.spacing_md))
                .py(px(t.spacing_sm))
                .text_style(&::tokens::TEXT_BODY, t)
                .text_color(t.ink)
                .cursor_pointer()
                .child(Icon::new(icon, color).small())
                .child(div().min_w_0().child(toast.message.clone()))
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.toast = None;
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// `connection / database / schema` of the active tab.
    fn breadcrumb(&self) -> Vec<String> {
        let Some(tab) = self.editor_tabs.get(self.active_editor_tab) else {
            return Vec::new();
        };
        let Some(rt) = tab
            .core
            .profile_id
            .as_deref()
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid))
        else {
            return Vec::new();
        };
        let mut parts = vec![rt.profile.name.clone()];
        if !rt.profile.config.database.is_empty() {
            parts.push(rt.profile.config.database.clone());
        }
        match self.tab_kinds.get(&tab.core.id.0) {
            Some(TabKind::Table(table)) if !table.schema.is_empty() => {
                parts.push(table.schema.clone());
            }
            Some(TabKind::Er(er)) => parts.push(er.view.schema.clone()),
            _ => {}
        }
        parts
    }

    pub(super) fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let crumbs = self.breadcrumb();
        let last = crumbs.len().saturating_sub(1);
        let mut breadcrumb = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_xs))
            .min_w_0()
            .overflow_hidden()
            .text_style(&::tokens::TEXT_SMALL, t)
            .text_color(t.ink_muted);
        for (index, part) in crumbs.into_iter().enumerate() {
            if index > 0 {
                breadcrumb = breadcrumb.child(div().text_color(t.ink_faint).child("/"));
            }
            breadcrumb = breadcrumb.child(
                div()
                    .truncate()
                    .when(index == last, |d| d.text_color(t.ink))
                    .child(part),
            );
        }

        let hover_bg = t.bg_hover;
        let search = div()
            .id("btn-command-palette")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .w(px(SEARCH_TRIGGER_WIDTH))
            .h(px(t.control_height))
            .pl(px(t.spacing_sm))
            .pr(px(t.spacing_xs))
            .rounded(px(t.radius_md))
            .bg(t.bg_raised)
            .border_1()
            .border_color(t.line_control)
            .text_style(&::tokens::TEXT_SMALL, t)
            .text_color(t.ink_faint)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(Icon::muted(IconName::Search, t).small())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child("Search tables, actions, connections…"),
            )
            .child(kbd_hint("Ctrl K", t))
            .on_click(cx.listener(|this, _ev, window, cx| {
                this.run_command(UiCommand::OpenPalette, window, cx);
            }));

        let (theme_label, theme_icon) = theme_toggle_label(t.is_light());

        div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_md))
            .h(px(t.toolbar_height))
            .w_full()
            .pl(px(t.spacing_md))
            .pr(px(t.spacing_sm))
            .bg(t.bg_panel)
            .border_b_1()
            .border_color(t.line)
            // Equal side columns keep the search box centred.
            .child(
                div()
                    .flex()
                    .flex_1()
                    .flex_row()
                    .items_center()
                    .gap(px(t.spacing_md))
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .flex_row()
                            .items_center()
                            .gap(px(t.spacing_sm))
                            .text_style(&::tokens::TEXT_BODY, t)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink)
                            .child(Icon::new(IconName::Database, t.accent))
                            .child("Invoke DB"),
                    )
                    .child(
                        toolbar_toggle(
                            "btn-toggle-sidebar",
                            IconName::Sidebar,
                            self.sidebar_open,
                            t,
                        )
                        .tooltip(tooltip("Toggle sidebar  Ctrl B"))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.run_command(UiCommand::ToggleSidebar, window, cx);
                        })),
                    )
                    .child(divider_v(t))
                    .child(breadcrumb),
            )
            .child(search)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(t.spacing_xs))
                    .child(
                        toolbar_toggle(
                            "btn-toggle-history",
                            IconName::History,
                            self.history_open,
                            t,
                        )
                        .tooltip(tooltip("Query history"))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.run_command(UiCommand::ToggleHistory, window, cx);
                        })),
                    )
                    .child(
                        icon_button("btn-toggle-theme", theme_icon, ButtonVariant::Ghost, t)
                            .tooltip(tooltip(theme_label))
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.run_command(UiCommand::ToggleTheme, window, cx);
                            })),
                    )
                    .child(
                        icon_button("btn-app-menu", IconName::More, ButtonVariant::Ghost, t)
                            .tooltip(tooltip("More"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                                    this.open_menu(ev.position, this.app_menu(), cx);
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.tokens;
        let hover_bg = t.bg_hover;
        let segment = |id: &'static str| {
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(t.spacing_xs + t.spacing_xs / 2.0))
                .h(px(t.control_height_compact - t.spacing_xs))
                .px(px(t.spacing_sm))
                .rounded(px(t.radius_sm))
        };
        let clickable =
            |id: &'static str| segment(id).cursor_pointer().hover(move |s| s.bg(hover_bg));

        let mut bar = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_xs))
            .h(px(t.row_height))
            .w_full()
            .px(px(t.spacing_xs))
            .bg(t.bg_panel)
            .border_t_1()
            .border_color(t.line)
            .text_style(&::tokens::TEXT_SMALL, t)
            .text_color(t.ink_muted);

        let tab = self.editor_tabs.get(self.active_editor_tab);
        let profile = tab
            .and_then(|tab| tab.core.profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid));

        match profile {
            None => {
                bar = bar.child(
                    segment("status-no-connection")
                        .child(status_dot(t.ink_faint))
                        .child("No connection"),
                )
            }
            Some(rt) => {
                let dot = if rt.connecting || rt.core.profile_state == ProfileState::Closing {
                    t.warning
                } else if rt.is_connected() {
                    t.add_ink
                } else if rt.last_error.is_some() {
                    t.danger
                } else {
                    t.ink_faint
                };
                let id = rt.profile.id.clone();
                bar = bar
                    .child(
                        clickable("status-connection")
                            .text_color(t.ink)
                            .child(status_dot(dot))
                            .child(rt.profile.name.clone())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                                    let entries = this.connection_menu(&id);
                                    this.open_menu(ev.position, entries, cx);
                                }),
                            ),
                    )
                    .child(pill(
                        engine_label(rt.profile.config.engine),
                        PillTone::Neutral,
                        t,
                    ));
            }
        }

        if profile.is_some()
            && let Some(tab) = tab
            && !self.tab_kinds.contains_key(&tab.core.id.0)
            && let Some(extras) = self.tab_extras.get(&tab.core.id.0)
        {
            let tab_id = tab.core.id.0;
            bar = bar.child(div().px(px(t.spacing_xs)).child(divider_v(t)));
            if TabExtras::is_in_explicit_tx(extras) {
                bar = bar
                    .child(pill("Transaction open", PillTone::Warning, t))
                    .child(
                        clickable("status-commit")
                            .text_color(t.add_ink)
                            .font_weight(FontWeight::MEDIUM)
                            .child(Icon::new(IconName::Check, t.add_ink).size(ICON_SIZE_SM))
                            .child("Commit")
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.run_command(UiCommand::CommitTx(tab_id), window, cx);
                            })),
                    )
                    .child(
                        clickable("status-rollback")
                            .text_color(t.danger)
                            .font_weight(FontWeight::MEDIUM)
                            .child(Icon::new(IconName::Undo, t.danger).size(ICON_SIZE_SM))
                            .child("Rollback")
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.run_command(UiCommand::RollbackTx(tab_id), window, cx);
                            })),
                    );
            } else if extras.session_core.session_connected {
                bar = bar.child(
                    clickable("status-autocommit")
                        .child("Auto-commit")
                        .child(Icon::muted(IconName::ChevronDown, t).size(ICON_SIZE_SM))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                                let entries = vec![item(
                                    "Begin transaction",
                                    IconName::Edit,
                                    UiCommand::BeginTx(tab_id),
                                )];
                                this.open_menu(ev.position, entries, cx);
                            }),
                        ),
                );
            } else {
                bar = bar.child(segment("status-autocommit").child("Auto-commit"));
            }
        }

        let mut right = div()
            .ml_auto()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_xs))
            .text_style(&::tokens::TEXT_CODE_SMALL, t);
        if let Some(tab) = tab
            && !self.tab_kinds.contains_key(&tab.core.id.0)
        {
            let (line, column) = tab.editor.read(cx).cursor_line_col();
            right = right.child(segment("status-cursor").child(format!(
                "Ln {}, Col {}",
                line + 1,
                column + 1
            )));
        }
        if std::env::var_os("IDB_PERF").is_some()
            && let Some(ms) = self.cold_start_ms
        {
            right = right.child(segment("status-perf").child(format!("Cold {ms:.1} ms")));
        }
        bar.child(right).into_any_element()
    }

    /// A floating dialog: `dialog` width, `space-6` padding, a `title`
    /// heading and a `body` paragraph in `ink-muted`.
    fn dialog_card(&self, title: String, body: SharedString) -> gpui::Div {
        let t = &self.tokens;
        overlay_card(t)
            .gap(px(t.spacing_md))
            .w(px(t.dialog_width))
            .p(px(t.spacing_xl))
            .child(
                div()
                    .text_style(&::tokens::TEXT_TITLE, t)
                    .text_color(t.ink)
                    .child(title),
            )
            .child(
                div()
                    .text_style(&::tokens::TEXT_BODY, t)
                    .text_color(t.ink_muted)
                    .child(body),
            )
    }

    /// The right-aligned button row at the bottom of a [`Self::dialog_card`].
    fn dialog_actions(&self) -> gpui::Div {
        let t = &self.tokens;
        div()
            .flex()
            .flex_row()
            .justify_end()
            .gap(px(t.spacing_sm))
            .pt(px(t.spacing_sm))
    }

    pub(super) fn render_delete_confirm(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.delete_confirm.clone()?;
        let rt = self.profiles.iter().find(|p| p.profile.id == id)?;
        let t = &self.tokens;
        let card = self
            .dialog_card(
                format!("Delete “{}”?", rt.profile.name),
                "This removes the saved connection and its password from Invoke DB. \
                 Your database and its data are not affected."
                    .into(),
            )
            .child(
                self.dialog_actions()
                    .child(
                        button_base("delete-cancel", "Cancel", ButtonVariant::Secondary, t)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.delete_confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        button_base("delete-confirm", "Delete", ButtonVariant::Danger, t).on_click(
                            cx.listener(move |this, _ev, _window, cx| {
                                this.delete_confirm = None;
                                this.delete_profile(&id, cx);
                                cx.notify();
                            }),
                        ),
                    ),
            );
        Some(modal_scrim(t).child(card).into_any_element())
    }

    pub(super) fn render_password_prompt(
        &self,
        prompt: &PasswordPromptState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.tokens;
        let card = self
            .dialog_card(
                format!("Password for {}", prompt.profile_name),
                "Used for this connection only and not saved.".into(),
            )
            .child(self.render_input_field(
                "input-prompt-password",
                "Password",
                &prompt.password,
                "Enter password",
                true,
                ActiveField::PromptPassword,
                cx,
            ))
            .child(
                self.dialog_actions()
                    .child(
                        button_base("prompt-cancel", "Cancel", ButtonVariant::Secondary, t)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.password_prompt = None;
                                this.active_field = ActiveField::None;
                                cx.notify();
                            })),
                    )
                    .child(
                        button_base("prompt-connect", "Connect", ButtonVariant::Primary, t)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.submit_password_prompt(cx);
                            })),
                    ),
            );
        modal_scrim(t).child(card).into_any_element()
    }
}

/// A connection-state dot: the colour carries the state, the label beside
/// it says it in words.
fn status_dot(color: Hsla) -> gpui::Div {
    div()
        .flex_none()
        .size(px(STATUS_DOT_SIZE))
        .rounded_full()
        .bg(color)
}

/// A 24px icon toggle for the top bar: ghost at rest, `accent` icon on
/// `accent-soft` while its panel is open.
fn toolbar_toggle(
    id: &'static str,
    icon: IconName,
    active: bool,
    t: &ThemeTokens,
) -> gpui::Stateful<gpui::Div> {
    if !active {
        return icon_button(id, icon, ButtonVariant::Ghost, t);
    }
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(t.control_height_compact))
        .rounded(px(t.radius_md))
        .bg(t.accent_soft)
        .cursor_pointer()
        .child(Icon::active(icon, t).small())
}

#[cfg(test)]
mod tests {
    use super::is_error_notice;

    #[test]
    fn failures_are_told_apart_from_confirmations() {
        for message in [
            "Connect failed: timeout",
            "Query error: syntax",
            "Cannot delete 'x': 1 active session(s) open",
            "Column is read-only under current DB grants",
        ] {
            assert!(is_error_notice(message), "{message}");
        }
        for message in ["Saved profile 'x'", "DDL copied", "Transaction committed"] {
            assert!(!is_error_notice(message), "{message}");
        }
    }
}
