//! Connection modal (New / Edit connection):
//! - 1-click 2-step flow: Step 1 (Select database engine with official brand
//!   SVGs) → Step 2 (Configure connection with General / SSL / SSH tabs).
//! - Grouped General tab: Connection, Server (Connect by Host | URL with
//!   bidirectional URI parser), and Authentication.

use db_core::driver::{DbEngine, SslMode};
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, div, px, transparent_black,
};
use ui_kit::{
    BannerKind, ButtonVariant, Icon, IconName, TextStyleExt, ThemeTokens, banner, brand_icon,
    button_base, divider_h, icon_button, overlay_card, segmented_well, tooltip,
};

use super::{
    ActiveField, InvokeDbView, PORT_FIELD_WIDTH, PROFILE_FORM_BODY_MAX_HEIGHT,
    PROFILE_FORM_MAX_HEIGHT, ProfileFormState,
};
use crate::export_ui::{
    SUPPORTED_ENGINES, default_port_for_engine, engine_brand_icon, engine_label,
};
use crate::profiles::PasswordPolicy;
use crate::ssh_ui::render_ssh_profile_form;

/// Which step of the New/Edit Connection modal is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ProfileFormStep {
    #[default]
    SelectEngine,
    Configure,
}

/// Active tab inside Step 2 (Configure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ProfileFormTab {
    #[default]
    General,
    Advanced,
}

/// Server target mode in the General tab (network engines only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ConnectMode {
    #[default]
    Host,
    Url,
}

/// Parsed fields extracted from a `postgresql://`, `postgres://`, or `mysql://` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedConnectionUrl {
    pub engine: Option<DbEngine>,
    pub host: String,
    pub port: Option<u16>,
    pub database: String,
    pub username: String,
    pub password: Option<String>,
    pub ssl_mode: Option<SslMode>,
}

/// Formats a connection URI from individual fields so switching `By Host → By URL`
/// preserves the user's current inputs. Passwords are intentionally omitted so
/// secrets aren't echoed into plain-text URL fields unless pasted by the user.
pub(crate) fn format_connection_url(
    engine: DbEngine,
    host: &str,
    port: &str,
    database: &str,
    username: &str,
    ssl_mode: SslMode,
) -> String {
    let scheme = match engine {
        DbEngine::Postgres => "postgresql",
        DbEngine::MySql => "mysql",
        DbEngine::Sqlite => return String::new(),
    };
    let host_clean = host.trim();
    let host_part = if host_clean.is_empty() {
        "localhost".to_string()
    } else if host_clean.contains(':') && !host_clean.starts_with('[') {
        format!("[{host_clean}]")
    } else {
        host_clean.to_string()
    };

    let mut out = format!("{scheme}://");
    let user_clean = username.trim();
    if !user_clean.is_empty() {
        out.push_str(&percent_encode_userinfo(user_clean));
        out.push('@');
    }
    out.push_str(&host_part);
    let port_clean = port.trim();
    if !port_clean.is_empty() {
        out.push(':');
        out.push_str(port_clean);
    }
    let db_clean = database.trim();
    if !db_clean.is_empty() {
        out.push('/');
        out.push_str(db_clean);
    }
    if engine == DbEngine::Postgres && ssl_mode != SslMode::Prefer {
        out.push_str("?sslmode=");
        out.push_str(ssl_mode_query_value(ssl_mode));
    } else if engine == DbEngine::MySql && ssl_mode != SslMode::Prefer {
        out.push_str("?ssl-mode=");
        out.push_str(ssl_mode_query_value(ssl_mode));
    }
    out
}

/// Parses a `postgresql://`, `postgres://`, or `mysql://` connection URI.
pub(crate) fn parse_connection_url(
    raw: &str,
    fallback_engine: DbEngine,
) -> Result<ParsedConnectionUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a connection URL (e.g. postgresql://user@host:5432/db)".into());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("URL must start with postgresql://, postgres://, or mysql://".into());
    };
    let engine = match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Some(DbEngine::Postgres),
        "mysql" => Some(DbEngine::MySql),
        other => {
            return Err(format!(
                "Unsupported scheme `{other}://` (expected postgresql:// or mysql://)"
            ));
        }
    };

    let (before_query, query) = match rest.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let (authority, path) = match before_query.split_once('/') {
        Some((a, b)) => (a, b),
        None => (before_query, ""),
    };
    if authority.is_empty() {
        return Err("URL is missing a host".into());
    }

    // Split optional `user[:pass]@host[:port]` using the LAST `@` so passwords
    // containing unescaped `@` still parse gracefully.
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let (username, password) = match userinfo {
        Some(u) => match u.split_once(':') {
            Some((user, pass)) => (percent_decode(user), Some(percent_decode(pass))),
            None => (percent_decode(u), None),
        },
        None => (String::new(), None),
    };

    let (host, port_str) = if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err("Unclosed IPv6 bracket in host".into());
        };
        let port_str = tail.strip_prefix(':');
        (ipv6.to_string(), port_str)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), Some(p))
    } else {
        (hostport.to_string(), None)
    };

    if host.trim().is_empty() {
        return Err("URL is missing a hostname".into());
    }

    let port = match port_str {
        Some(p) if !p.is_empty() => {
            let parsed = p
                .parse::<u16>()
                .map_err(|_| format!("Invalid port `{p}` in URL"))?;
            if parsed == 0 {
                return Err("Port must be between 1 and 65535".into());
            }
            Some(parsed)
        }
        _ => default_port_for_engine(engine.unwrap_or(fallback_engine)),
    };

    let database = percent_decode(path.split('#').next().unwrap_or(""));

    let mut ssl_mode = None;
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                let key = k.to_ascii_lowercase();
                if key == "sslmode" || key == "ssl-mode" {
                    ssl_mode = parse_ssl_mode_value(v);
                }
            }
        }
    }

    Ok(ParsedConnectionUrl {
        engine,
        host,
        port,
        database,
        username,
        password,
        ssl_mode,
    })
}

fn ssl_mode_query_value(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

fn parse_ssl_mode_value(raw: &str) -> Option<SslMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "disable" | "disabled" => Some(SslMode::Disable),
        "prefer" | "preferred" => Some(SslMode::Prefer),
        "require" | "required" => Some(SslMode::Require),
        "verify-ca" | "verify_ca" => Some(SslMode::VerifyCa),
        "verify-full" | "verify_full" | "verify-identity" | "verify_identity" => {
            Some(SslMode::VerifyFull)
        }
        _ => None,
    }
}

fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn engine_subtitle(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "Port 5432 · TLS & SSH",
        DbEngine::MySql => "Port 3306 · TLS & SSH",
        DbEngine::Sqlite => "Local file · :memory:",
    }
}

const SSL_MODES: [(SslMode, &str, &str); 5] = [
    (
        SslMode::Disable,
        "Disable",
        "Unencrypted connection. Recommended only for localhost or inside an SSH tunnel.",
    ),
    (
        SslMode::Prefer,
        "Prefer",
        "Try TLS first and fall back to unencrypted if the server does not support TLS.",
    ),
    (
        SslMode::Require,
        "Require",
        "Require TLS encryption without validating the server certificate authority.",
    ),
    (
        SslMode::VerifyCa,
        "Verify CA",
        "Require TLS and verify the server certificate against trusted CAs.",
    ),
    (
        SslMode::VerifyFull,
        "Verify Full",
        "Require TLS, verify CA chain, and match the server hostname.",
    ),
];

impl InvokeDbView {
    pub(super) fn render_profile_form(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = &self.tokens;
        let is_editing = form.editing_id.is_some();
        let title = if is_editing {
            "Edit connection"
        } else {
            "New connection"
        };

        let header = self.render_profile_modal_header(form, title, is_editing, cx);
        let stepper = if !is_editing {
            Some(self.render_profile_stepper(form, cx))
        } else {
            None
        };

        let content = match form.step {
            ProfileFormStep::SelectEngine => {
                self.render_profile_step_engine(form, cx).into_any_element()
            }
            ProfileFormStep::Configure => self
                .render_profile_step_configure(form, cx)
                .into_any_element(),
        };

        let footer = self.render_profile_modal_footer(form, is_editing, cx);

        let modal_width =
            if form.step == ProfileFormStep::Configure && form.engine != DbEngine::Sqlite {
                t.dialog_width + 120.0
            } else {
                t.dialog_width + 40.0
            };

        overlay_card(t)
            .id("profile-form-modal")
            .w(px(modal_width))
            .max_h(px(PROFILE_FORM_MAX_HEIGHT))
            .child(header)
            .when_some(stepper, |d, s| d.child(s))
            .child(content)
            .child(footer)
    }

    fn render_profile_modal_header(
        &self,
        form: &ProfileFormState,
        title: &'static str,
        is_editing: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;
        let is_step1 = form.step == ProfileFormStep::SelectEngine;

        let mut right = div().flex().flex_row().items_center().gap(px(t.spacing_sm));

        if !is_step1 {
            let mut chip = div()
                .id("conn-engine-chip")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(t.spacing_sm))
                .h(px(t.control_height))
                .px(px(t.spacing_sm))
                .rounded(px(t.radius_md))
                .bg(t.bg_raised)
                .border_1()
                .border_color(t.line)
                .text_style(&::tokens::TEXT_SMALL, t)
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.ink)
                .child(brand_icon(engine_brand_icon(form.engine), 16.0, t.accent))
                .child(engine_label(form.engine));

            if !is_editing {
                let accent = t.accent;
                let hover_bg = t.bg_hover;
                chip = chip
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).border_color(accent))
                    .child(
                        div()
                            .text_style(&::tokens::TEXT_SMALL, t)
                            .text_color(t.accent)
                            .child("Change"),
                    )
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        if let Some(f) = &mut this.profile_form {
                            f.step = ProfileFormStep::SelectEngine;
                            this.active_field = ActiveField::None;
                            cx.notify();
                        }
                    }));
            }
            right = right.child(chip);
        }

        right = right.child(
            icon_button("btn-form-close", IconName::Close, ButtonVariant::Ghost, t)
                .tooltip(tooltip("Close"))
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.profile_form = None;
                    this.active_field = ActiveField::None;
                    this.field_all_selected = false;
                    cx.notify();
                })),
        );

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(t.spacing_md))
            .px(px(t.spacing_xl))
            .py(px(t.spacing_md))
            .border_b_1()
            .border_color(t.line)
            .child(
                div()
                    .text_style(&::tokens::TEXT_TITLE, t)
                    .text_color(t.ink)
                    .child(title),
            )
            .child(right)
    }

    fn render_profile_stepper(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;
        let is_step1 = form.step == ProfileFormStep::SelectEngine;

        let step1_badge = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(18.0))
            .rounded_full()
            .border_1()
            .text_style(&::tokens::TEXT_LABEL, t)
            .bg(if is_step1 { t.accent } else { t.accent_soft })
            .border_color(if is_step1 { t.accent } else { t.line_control })
            .text_color(if is_step1 { t.on_accent } else { t.accent })
            .child(if is_step1 { "1" } else { "✓" });

        let step2_badge = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(18.0))
            .rounded_full()
            .border_1()
            .text_style(&::tokens::TEXT_LABEL, t)
            .bg(if !is_step1 { t.accent } else { t.bg_raised })
            .border_color(if !is_step1 { t.accent } else { t.line })
            .text_color(if !is_step1 { t.on_accent } else { t.ink_muted })
            .child("2");

        // Step 1 is clickable only when returning from Step 2; Step 2 is never
        // clickable directly from Step 1 (user must click Continue).
        let mut step1_el = div()
            .id("conn-step-1")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .text_style(&::tokens::TEXT_SMALL, t)
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_step1 { t.ink } else { t.ink_muted })
            .child(step1_badge)
            .child("Database");

        if !is_step1 {
            let hover_fg = t.ink;
            step1_el = step1_el
                .cursor_pointer()
                .hover(move |s| s.text_color(hover_fg))
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.step = ProfileFormStep::SelectEngine;
                        this.active_field = ActiveField::None;
                        cx.notify();
                    }
                }));
        }

        let step2_el = div()
            .id("conn-step-2")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .text_style(&::tokens::TEXT_SMALL, t)
            .font_weight(FontWeight::MEDIUM)
            .text_color(if !is_step1 { t.ink } else { t.ink_muted })
            .child(step2_badge)
            .child("Configure");

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(t.spacing_sm))
            .px(px(t.spacing_xl))
            .py(px(t.spacing_sm))
            .bg(t.bg_app)
            .border_b_1()
            .border_color(t.line)
            .child(step1_el)
            .child(div().w(px(t.spacing_lg)).h(px(1.0)).bg(t.line))
            .child(step2_el)
    }

    fn render_profile_step_engine(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;

        let mut grid = div()
            .flex()
            .flex_row()
            .gap(px(t.spacing_md))
            .w_full();

        for (idx, engine) in SUPPORTED_ENGINES.into_iter().enumerate() {
            let is_selected = form.engine == engine;
            let hover_bg = t.bg_hover;
            let accent = t.accent;

            let icon_box = div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(40.0))
                .rounded(px(t.radius_md))
                .bg(if is_selected {
                    t.accent_soft
                } else {
                    t.bg_raised
                })
                .border_1()
                .border_color(if is_selected { t.accent } else { t.line })
                .child(brand_icon(
                    engine_brand_icon(engine),
                    22.0,
                    if is_selected { t.accent } else { t.ink },
                ));

            let radio = div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(16.0))
                .rounded_full()
                .border_1()
                .border_color(if is_selected {
                    t.accent
                } else {
                    t.line_control
                })
                .bg(if is_selected {
                    t.accent
                } else {
                    transparent_black()
                })
                .when(is_selected, |d| {
                    d.child(Icon::new(IconName::Check, t.on_accent).small())
                });

            let card = div()
                .id(("engine-pick-card", idx))
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(t.spacing_md))
                .p(px(t.spacing_lg))
                .rounded(px(t.radius_md))
                .bg(if is_selected { t.accent_soft } else { t.bg_app })
                .border_1()
                .border_color(if is_selected { t.accent } else { t.line })
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).border_color(accent))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .child(icon_box)
                        .child(radio),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(t.spacing_xs))
                        .child(
                            div()
                                .text_style(&::tokens::TEXT_BODY_MEDIUM, t)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.ink)
                                .child(engine_label(engine)),
                        )
                        .child(
                            div()
                                .text_style(&::tokens::TEXT_SMALL, t)
                                .text_color(t.ink_muted)
                                .child(engine_subtitle(engine)),
                        ),
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.switch_engine(engine);
                        cx.notify();
                    }
                }));

            grid = grid.child(card);
        }

        div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_md))
            .px(px(t.spacing_xl))
            .py(px(t.spacing_xl))
            .child(
                div()
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child("SELECT DATABASE ENGINE"),
            )
            .child(grid)
    }

    fn render_profile_step_configure(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;
        let is_sqlite = form.engine == DbEngine::Sqlite;

        let mut body = div()
            .id("profile-form-scroll")
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(t.spacing_lg))
            .max_h(px(PROFILE_FORM_BODY_MAX_HEIGHT))
            .overflow_y_scroll()
            .px(px(t.spacing_xl))
            .py(px(t.spacing_lg));

        match if is_sqlite {
            ProfileFormTab::General
        } else {
            form.active_tab
        } {
            ProfileFormTab::General => {
                body = body.child(self.render_profile_tab_general(form, cx));
            }
            ProfileFormTab::Advanced => {
                body = body.child(self.render_profile_tab_advanced(form, cx));
            }
        }

        if let Some(ref err) = form.validation_error {
            body = body.child(banner(BannerKind::Danger, err.clone(), t));
        }

        if is_sqlite {
            // SQLite has no SSL/TLS or SSH tunnel — hide the side navigation completely.
            return div().flex().flex_col().child(body);
        }

        // Network engines: Settings-style left sidebar (General | Advanced) + right content pane.
        let side_nav = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(t.spacing_xs))
            .w(px(164.0))
            .px(px(t.spacing_md))
            .py(px(t.spacing_lg))
            .bg(t.bg_app)
            .border_r_1()
            .border_color(t.line)
            .child(
                div()
                    .px(px(t.spacing_sm))
                    .pb(px(t.spacing_xs))
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child("SETTINGS"),
            )
            .child(self.render_profile_tab_button(
                "tab-conn-general",
                "General",
                form.active_tab == ProfileFormTab::General,
                ProfileFormTab::General,
                cx,
            ))
            .child(self.render_profile_tab_button(
                "tab-conn-advanced",
                "Advanced",
                form.active_tab == ProfileFormTab::Advanced,
                ProfileFormTab::Advanced,
                cx,
            ));

        div()
            .flex()
            .flex_row()
            .w_full()
            .child(side_nav)
            .child(body)
    }

    fn render_profile_tab_button(
        &self,
        id: &'static str,
        label: &'static str,
        active: bool,
        target: ProfileFormTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;
        let hover_bg = t.bg_hover;
        let hover_fg = t.ink;

        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(t.row_height))
            .px(px(t.spacing_sm))
            .rounded(px(t.radius_md))
            .border_1()
            .bg(if active {
                t.accent_soft
            } else {
                transparent_black()
            })
            .border_color(if active {
                t.accent
            } else {
                transparent_black()
            })
            .text_style(&::tokens::TEXT_BODY_MEDIUM, t)
            .text_color(if active { t.ink } else { t.ink_muted })
            .cursor_pointer()
            .when(!active, |d| {
                d.hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            })
            .child(label)
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                if let Some(f) = &mut this.profile_form {
                    f.active_tab = target;
                    cx.notify();
                }
            }))
    }

    fn render_profile_tab_general(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;

        // Group 1: CONNECTION
        let connection_group = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_sm))
            .child(
                div()
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child("CONNECTION"),
            )
            .child(self.render_input_field(
                "field-name",
                "Name",
                &form.name,
                "e.g. Local database",
                false,
                ActiveField::FormName,
                cx,
            ));

        let mut root = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_lg))
            .child(connection_group)
            .child(divider_h(t));

        if form.engine == DbEngine::Sqlite {
            let ro_bg = if form.read_only {
                t.accent
            } else {
                t.bg_raised
            };
            let ro_border = if form.read_only {
                t.accent
            } else {
                t.line_control
            };
            let hover_bg = t.bg_hover;

            let sqlite_group = div()
                .flex()
                .flex_col()
                .gap(px(t.spacing_md))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_LABEL, t)
                        .text_color(t.ink_muted)
                        .child("DATABASE FILE"),
                )
                .child(self.render_input_field(
                    "field-sqlite-path",
                    "File path (or :memory:)",
                    &form.file_path,
                    "C:\\data\\app.sqlite",
                    false,
                    ActiveField::FormFilePath,
                    cx,
                ))
                .child(
                    div()
                        .id("btn-toggle-sqlite-ro")
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(t.spacing_md))
                        .px(px(t.spacing_md))
                        .py(px(t.spacing_md))
                        .rounded(px(t.radius_md))
                        .bg(t.bg_app)
                        .border_1()
                        .border_color(t.line)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(t.spacing_xs))
                                .child(
                                    div()
                                        .text_style(&::tokens::TEXT_BODY_MEDIUM, t)
                                        .text_color(t.ink)
                                        .child("Open in read-only mode"),
                                )
                                .child(
                                    div()
                                        .text_style(&::tokens::TEXT_SMALL, t)
                                        .text_color(t.ink_muted)
                                        .child(
                                            "Prevents writes and inline cell edits on this file",
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(16.0))
                                .rounded(px(t.radius_sm))
                                .bg(ro_bg)
                                .border_1()
                                .border_color(ro_border)
                                .when(form.read_only, |d| {
                                    d.child(Icon::new(IconName::Check, t.on_accent).small())
                                }),
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            if let Some(f) = &mut this.profile_form {
                                f.read_only = !f.read_only;
                                cx.notify();
                            }
                        })),
                );
            return root.child(sqlite_group);
        }

        // Network engines: Group 2 (SERVER) + Group 3 (AUTHENTICATION)
        let port_ph = if form.engine == DbEngine::MySql {
            "3306"
        } else {
            "5432"
        };
        let user_ph = if form.engine == DbEngine::MySql {
            "root"
        } else {
            "postgres"
        };
        let url_ph = if form.engine == DbEngine::MySql {
            "mysql://root@localhost:3306/app"
        } else {
            "postgresql://postgres@localhost:5432/postgres?sslmode=prefer"
        };

        let mode_toggle = segmented_well(t)
            .child(
                seg_text_item(
                    "conn-mode-host",
                    "By Host",
                    form.connect_mode == ConnectMode::Host,
                    t,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.connect_mode = ConnectMode::Host;
                        f.url_parse_error = None;
                        if this.active_field == ActiveField::FormUrl {
                            this.active_field = ActiveField::FormHost;
                        }
                        cx.notify();
                    }
                })),
            )
            .child(
                seg_text_item(
                    "conn-mode-url",
                    "By URL",
                    form.connect_mode == ConnectMode::Url,
                    t,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.sync_url_from_fields();
                        f.connect_mode = ConnectMode::Url;
                        this.active_field = ActiveField::FormUrl;
                        cx.notify();
                    }
                })),
            );

        let mut server_group = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_md))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_style(&::tokens::TEXT_LABEL, t)
                            .text_color(t.ink_muted)
                            .child("SERVER"),
                    )
                    .child(mode_toggle),
            );

        if form.connect_mode == ConnectMode::Host {
            server_group = server_group
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(t.spacing_md))
                        .child(div().flex_1().min_w_0().child(self.render_input_field(
                            "field-host",
                            "Host",
                            &form.host,
                            "localhost",
                            false,
                            ActiveField::FormHost,
                            cx,
                        )))
                        .child(div().w(px(PORT_FIELD_WIDTH)).child(self.render_input_field(
                            "field-port",
                            "Port",
                            &form.port,
                            port_ph,
                            false,
                            ActiveField::FormPort,
                            cx,
                        ))),
                )
                .child(self.render_input_field(
                    "field-db",
                    "Database",
                    &form.database,
                    if form.engine == DbEngine::MySql {
                        "Optional"
                    } else {
                        "postgres"
                    },
                    false,
                    ActiveField::FormDatabase,
                    cx,
                ));
        } else {
            server_group = server_group.child(self.render_input_field(
                "field-url",
                "Connection URL",
                &form.connection_url,
                url_ph,
                false,
                ActiveField::FormUrl,
                cx,
            ));

            if let Some(ref err) = form.url_parse_error {
                server_group = server_group.child(banner(BannerKind::Warning, err.clone(), t));
            } else {
                let preview = div()
                    .flex()
                    .flex_row()
                    .gap(px(t.spacing_md))
                    .px(px(t.spacing_md))
                    .py(px(t.spacing_sm))
                    .rounded(px(t.radius_md))
                    .bg(t.bg_app)
                    .border_1()
                    .border_color(t.line)
                    .child(render_parsed_kv(
                        "HOST",
                        if form.host.is_empty() { "—" } else { &form.host },
                        t,
                    ))
                    .child(render_parsed_kv(
                        "PORT",
                        if form.port.is_empty() { "—" } else { &form.port },
                        t,
                    ))
                    .child(render_parsed_kv(
                        "DATABASE",
                        if form.database.is_empty() {
                            "—"
                        } else {
                            &form.database
                        },
                        t,
                    ))
                    .child(render_parsed_kv(
                        "USER",
                        if form.username.is_empty() {
                            "—"
                        } else {
                            &form.username
                        },
                        t,
                    ));
                server_group = server_group.child(preview);
            }
        }

        // Group 3: AUTHENTICATION
        let pw_policy_toggle = segmented_well(t)
            .child(
                seg_text_item(
                    "conn-pw-save",
                    "Save password",
                    form.password_policy == PasswordPolicy::Save,
                    t,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.password_policy = PasswordPolicy::Save;
                        cx.notify();
                    }
                })),
            )
            .child(
                seg_text_item(
                    "conn-pw-ask",
                    "Ask every time",
                    form.password_policy == PasswordPolicy::AlwaysAsk,
                    t,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.password_policy = PasswordPolicy::AlwaysAsk;
                        cx.notify();
                    }
                })),
            );

        let password_col = if form.password_policy == PasswordPolicy::Save {
            self.render_input_field(
                "field-password",
                "Password",
                &form.password,
                if form.editing_id.is_some() {
                    "Unchanged if blank"
                } else {
                    "Saved in Credential Manager"
                },
                true,
                ActiveField::FormPassword,
                cx,
            )
            .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(t.spacing_xs))
                .child(
                    div()
                        .text_style(&::tokens::TEXT_SMALL, t)
                        .text_color(t.ink_muted)
                        .child("Password"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(t.control_height))
                        .px(px(t.spacing_sm))
                        .rounded(px(t.radius_md))
                        .bg(t.bg_app)
                        .border_1()
                        .border_color(t.line)
                        .text_style(&::tokens::TEXT_SMALL, t)
                        .text_color(t.ink_faint)
                        .child("Prompted on connect"),
                )
                .into_any_element()
        };

        let auth_group = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_md))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_style(&::tokens::TEXT_LABEL, t)
                            .text_color(t.ink_muted)
                            .child("AUTHENTICATION"),
                    )
                    .child(pw_policy_toggle),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(t.spacing_md))
                    .child(div().flex_1().min_w_0().child(self.render_input_field(
                        "field-user",
                        "Username",
                        &form.username,
                        user_ph,
                        false,
                        ActiveField::FormUsername,
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(password_col)),
            );

        root = root
            .child(server_group)
            .child(divider_h(t))
            .child(auth_group);

        root
    }

    fn render_profile_tab_advanced(
        &self,
        form: &ProfileFormState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;

        // Group 1: SSL / TLS
        let mut ssl_bar = segmented_well(t).w_full();
        for (idx, (mode, name, _desc)) in SSL_MODES.into_iter().enumerate() {
            let active = form.ssl_mode == mode;
            let hover_bg = t.bg_hover;
            let hover_fg = t.ink;
            ssl_bar = ssl_bar.child(
                div()
                    .id(("conn-ssl-opt", idx))
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(24.0))
                    .px(px(t.spacing_sm))
                    .rounded(px(t.radius_sm))
                    .bg(if active {
                        t.bg_raised
                    } else {
                        transparent_black()
                    })
                    .text_style(&::tokens::TEXT_SMALL, t)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if active { t.ink } else { t.ink_muted })
                    .cursor_pointer()
                    .when(!active, |d| {
                        d.hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                    })
                    .child(name)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        if let Some(f) = &mut this.profile_form {
                            f.ssl_mode = mode;
                            if f.connect_mode == ConnectMode::Url {
                                f.sync_url_from_fields();
                            }
                            cx.notify();
                        }
                    })),
            );
        }

        let active_ssl_desc = SSL_MODES
            .iter()
            .find(|(m, _, _)| *m == form.ssl_mode)
            .map(|(_, _, desc)| *desc)
            .unwrap_or("");

        let ssl_group = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_sm))
            .child(
                div()
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child("SSL / TLS"),
            )
            .child(ssl_bar)
            .child(
                div()
                    .text_style(&::tokens::TEXT_SMALL, t)
                    .text_color(t.ink_muted)
                    .child(active_ssl_desc),
            );

        // Group 2: SSH TUNNEL
        let focused = match self.active_field {
            ActiveField::Ssh(field) => Some(field),
            _ => None,
        };
        let view_ssh = cx.entity().clone();
        let ssh_group = div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_sm))
            .child(
                div()
                    .text_style(&::tokens::TEXT_LABEL, t)
                    .text_color(t.ink_muted)
                    .child("SSH TUNNEL"),
            )
            .child(render_ssh_profile_form(
                &form.ssh,
                focused,
                t,
                move |action, window, cx| {
                    view_ssh.update(cx, |this, cx| {
                        this.handle_ssh_form_action(action, window, cx);
                    });
                },
            ));

        div()
            .flex()
            .flex_col()
            .gap(px(t.spacing_lg))
            .child(ssl_group)
            .child(divider_h(t))
            .child(ssh_group)
    }

    fn render_profile_modal_footer(
        &self,
        form: &ProfileFormState,
        is_editing: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = &self.tokens;
        let is_step1 = form.step == ProfileFormStep::SelectEngine;

        let left = if is_step1 {
            div()
                .text_style(&::tokens::TEXT_SMALL, t)
                .text_color(t.ink_muted)
                .child("Step 1 of 2")
                .into_any_element()
        } else if !is_editing {
            button_base("btn-form-back", "← Back", ButtonVariant::Ghost, t)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    if let Some(f) = &mut this.profile_form {
                        f.step = ProfileFormStep::SelectEngine;
                        this.active_field = ActiveField::None;
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let mut right = div().flex().flex_row().items_center().gap(px(t.spacing_sm));
        right = right.child(self.render_button(
            "btn-form-cancel",
            "Cancel",
            ButtonVariant::Ghost,
            |this, _window, cx| {
                this.profile_form = None;
                this.active_field = ActiveField::None;
                this.field_all_selected = false;
                cx.notify();
            },
            cx,
        ));

        if is_step1 {
            right = right.child(
                button_base("btn-form-continue", "Continue →", ButtonVariant::Primary, t).on_click(
                    cx.listener(|this, _ev, _window, cx| {
                        if let Some(f) = &mut this.profile_form {
                            f.step = ProfileFormStep::Configure;
                            this.active_field = ActiveField::FormName;
                            this.field_all_selected = false;
                            cx.notify();
                        }
                    }),
                ),
            );
        } else {
            right = right.child(self.render_button(
                "btn-form-save",
                "Save connection",
                ButtonVariant::Primary,
                |this, _window, cx| {
                    this.submit_profile_form(cx);
                },
                cx,
            ));
        }

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(t.spacing_md))
            .px(px(t.spacing_xl))
            .py(px(t.spacing_md))
            .border_t_1()
            .border_color(t.line)
            .child(left)
            .child(right)
    }
}

fn seg_text_item(
    id: &'static str,
    label: &'static str,
    active: bool,
    t: &ThemeTokens,
) -> Stateful<gpui::Div> {
    let hover_bg = t.bg_hover;
    let hover_fg = t.ink;
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(24.0))
        .px(px(t.spacing_sm))
        .rounded(px(t.radius_sm))
        .bg(if active {
            t.bg_raised
        } else {
            transparent_black()
        })
        .text_style(&::tokens::TEXT_SMALL, t)
        .font_weight(FontWeight::MEDIUM)
        .text_color(if active { t.ink } else { t.ink_muted })
        .cursor_pointer()
        .when(!active, |d| {
            d.hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        })
        .child(label)
}

fn render_parsed_kv(key: &'static str, value: &str, t: &ThemeTokens) -> impl IntoElement + use<> {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(t.spacing_xs))
        .child(
            div()
                .text_style(&::tokens::TEXT_LABEL, t)
                .text_color(t.ink_muted)
                .child(key),
        )
        .child(
            div()
                .text_style(&::tokens::TEXT_CODE_SMALL, t)
                .text_color(t.ink)
                .truncate()
                .child(value.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_postgres_url_extracts_all_parts_and_sslmode() {
        let parsed = parse_connection_url(
            "postgresql://analyst%20ro:s%40cret@db.acme.dev:5433/analytics?sslmode=verify-full",
            DbEngine::Postgres,
        )
        .expect("valid pg url");
        assert_eq!(parsed.engine, Some(DbEngine::Postgres));
        assert_eq!(parsed.host, "db.acme.dev");
        assert_eq!(parsed.port, Some(5433));
        assert_eq!(parsed.database, "analytics");
        assert_eq!(parsed.username, "analyst ro");
        assert_eq!(parsed.password.as_deref(), Some("s@cret"));
        assert_eq!(parsed.ssl_mode, Some(SslMode::VerifyFull));
    }

    #[test]
    fn parse_mysql_url_uses_default_port_and_handles_ipv6() {
        let parsed = parse_connection_url("mysql://root@[::1]/app_prod", DbEngine::MySql)
            .expect("valid mysql url");
        assert_eq!(parsed.engine, Some(DbEngine::MySql));
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, Some(3306));
        assert_eq!(parsed.database, "app_prod");
        assert_eq!(parsed.username, "root");
        assert_eq!(parsed.password, None);
    }

    #[test]
    fn parse_rejects_bad_scheme_and_port() {
        assert!(parse_connection_url("http://localhost:5432/db", DbEngine::Postgres).is_err());
        assert!(parse_connection_url("postgres://localhost:abc/db", DbEngine::Postgres).is_err());
        assert!(parse_connection_url("", DbEngine::Postgres).is_err());
    }

    #[test]
    fn format_and_reparse_round_trips_cleanly() {
        let url = format_connection_url(
            DbEngine::Postgres,
            "db.internal.dev",
            "5432",
            "analytics",
            "analyst_ro",
            SslMode::Require,
        );
        assert_eq!(
            url,
            "postgresql://analyst_ro@db.internal.dev:5432/analytics?sslmode=require"
        );
        let parsed = parse_connection_url(&url, DbEngine::Postgres).expect("round-trip");
        assert_eq!(parsed.host, "db.internal.dev");
        assert_eq!(parsed.port, Some(5432));
        assert_eq!(parsed.database, "analytics");
        assert_eq!(parsed.username, "analyst_ro");
        assert_eq!(parsed.ssl_mode, Some(SslMode::Require));
    }
}
