//! Window chrome: top bar, status bar, transient notices and the two small
//! dialogs (delete confirmation, password prompt).

use std::time::Duration;

use db_core::connection::ProfileState;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, hsla, px,
};
use ui_kit::{ButtonVariant, Icon, IconName, button_base, icon_button, kbd_hint, tooltip};

use crate::export_ui::engine_label;

use super::commands::UiCommand;
use super::menu::item;
use super::workspace::TabKind;
use super::{ActiveField, FluentWhen as _, InvokeDbView, PasswordPromptState, TabExtras};

pub(super) struct Toast {
    message: String,
    error: bool,
    seq: u64,
}

const TOAST_TIME: Duration = Duration::from_millis(2600);
const ERROR_TOAST_TIME: Duration = Duration::from_millis(8000);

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
            (IconName::Check, t.success)
        };
        Some(
            div()
                .id("toast")
                .occlude()
                .absolute()
                .right(px(14.0))
                .bottom(px(36.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .max_w(px(460.0))
                .px(px(14.0))
                .py(px(9.0))
                .rounded(px(8.0))
                .bg(t.bg_surface_elevated)
                .border_1()
                .border_color(t.border_default)
                .shadow_lg()
                .text_size(px(t.text_sm))
                .text_color(t.text_secondary)
                .cursor_pointer()
                .child(Icon::new(icon, color).size(13.0))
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
        let mut breadcrumb = div()
            .flex()
            .flex_row()
            .gap(px(5.0))
            .min_w_0()
            .overflow_hidden()
            .text_size(px(t.text_sm))
            .text_color(t.text_muted);
        for (index, part) in crumbs.into_iter().enumerate() {
            if index > 0 {
                breadcrumb = breadcrumb.child("/");
            }
            breadcrumb = breadcrumb.child(
                div()
                    .truncate()
                    .when(index > 0, |d| d.text_color(t.text_secondary))
                    .child(part),
            );
        }

        let strong = t.border_strong;
        let hover_fg = t.text_secondary;
        let search = div()
            .id("btn-command-palette")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .w(px(340.0))
            .h(px(t.control_height))
            .px(px(8.0))
            .rounded(px(t.radius_sm))
            .bg(t.bg_app)
            .border_1()
            .border_color(t.border_default)
            .text_size(px(t.text_sm))
            .text_color(t.text_muted)
            .cursor_pointer()
            .hover(move |s| s.border_color(strong).text_color(hover_fg))
            .child(Icon::new(IconName::Search, t.text_muted).size(13.0))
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

        div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .h(px(38.0))
            .w_full()
            .pl(px(12.0))
            .pr(px(8.0))
            .bg(t.bg_sidebar)
            .border_b_1()
            .border_color(t.border_subtle)
            // Equal side columns keep the search box centred.
            .child(
                div()
                    .flex()
                    .flex_1()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(px(t.text_md))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(Icon::new(IconName::Database, t.accent).size(15.0))
                            .child("Invoke DB"),
                    )
                    .child(
                        icon_button(
                            "btn-toggle-sidebar",
                            IconName::Sidebar,
                            ButtonVariant::Ghost,
                            t,
                        )
                        .tooltip(tooltip("Toggle sidebar  Ctrl B"))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.run_command(UiCommand::ToggleSidebar, window, cx);
                        })),
                    )
                    .child(breadcrumb),
            )
            .child(search)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .flex_row()
                    .justify_end()
                    .gap(px(4.0))
                    .child(
                        icon_button(
                            "btn-toggle-history",
                            IconName::History,
                            ButtonVariant::Ghost,
                            t,
                        )
                        .when(self.history_open, |d| d.bg(t.bg_selected))
                        .tooltip(tooltip("Query history"))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.run_command(UiCommand::ToggleHistory, window, cx);
                        })),
                    )
                    .child(
                        icon_button("btn-app-menu", IconName::More, ButtonVariant::Ghost, t)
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
                .gap(px(6.0))
                .h(px(18.0))
                .px(px(6.0))
                .rounded(px(4.0))
        };
        let clickable =
            |id: &'static str| segment(id).cursor_pointer().hover(move |s| s.bg(hover_bg));

        let mut bar = div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .h(px(24.0))
            .w_full()
            .px(px(6.0))
            .bg(t.bg_sidebar)
            .border_t_1()
            .border_color(t.border_subtle)
            .text_size(px(t.text_xs))
            .text_color(t.text_muted);

        let tab = self.editor_tabs.get(self.active_editor_tab);
        let profile = tab
            .and_then(|tab| tab.core.profile_id.as_deref())
            .and_then(|pid| self.profiles.iter().find(|p| p.profile.id == pid));

        match profile {
            None => bar = bar.child(segment("status-no-connection").child("No connection")),
            Some(rt) => {
                let dot = if rt.connecting || rt.core.profile_state == ProfileState::Closing {
                    t.warning
                } else if rt.is_connected() {
                    t.success
                } else if rt.last_error.is_some() {
                    t.danger
                } else {
                    t.text_disabled
                };
                let id = rt.profile.id.clone();
                bar = bar
                    .child(
                        clickable("status-connection")
                            .child(div().size(px(6.0)).rounded_full().bg(dot))
                            .child(rt.profile.name.clone())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                                    let entries = this.connection_menu(&id);
                                    this.open_menu(ev.position, entries, cx);
                                }),
                            ),
                    )
                    .child(segment("status-engine").child(engine_label(rt.profile.config.engine)));
            }
        }

        if profile.is_some()
            && let Some(tab) = tab
            && !self.tab_kinds.contains_key(&tab.core.id.0)
            && let Some(extras) = self.tab_extras.get(&tab.core.id.0)
        {
            let tab_id = tab.core.id.0;
            if TabExtras::is_in_explicit_tx(extras) {
                bar = bar
                    .child(
                        segment("status-tx")
                            .text_color(t.warning)
                            .child("Transaction open"),
                    )
                    .child(
                        clickable("status-commit")
                            .text_color(t.success)
                            .child("Commit")
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.run_command(UiCommand::CommitTx(tab_id), window, cx);
                            })),
                    )
                    .child(
                        clickable("status-rollback")
                            .text_color(t.danger)
                            .child("Rollback")
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.run_command(UiCommand::RollbackTx(tab_id), window, cx);
                            })),
                    );
            } else if extras.session_core.session_connected {
                bar = bar.child(
                    clickable("status-autocommit")
                        .child("Auto-commit")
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
            .gap(px(4.0));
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

    fn dialog_card(&self, title: String, body: SharedString) -> gpui::Div {
        let t = &self.tokens;
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w(px(380.0))
            .p(px(18.0))
            .rounded(px(10.0))
            .bg(t.bg_surface_elevated)
            .border_1()
            .border_color(t.border_default)
            .shadow_lg()
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(t.text_sm))
                    .text_color(t.text_secondary)
                    .child(body),
            )
    }

    fn dialog_backdrop(card: gpui::Div) -> AnyElement {
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0.0, 0.0, 0.0, 0.55))
            .child(card)
            .into_any_element()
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
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(6.0))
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
        Some(Self::dialog_backdrop(card))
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
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(6.0))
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
        Self::dialog_backdrop(card)
    }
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
