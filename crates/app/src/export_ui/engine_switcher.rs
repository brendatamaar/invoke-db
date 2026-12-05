//! Multi-engine profile metadata defaults and 3-way mouse-first GPUI segmented switcher
//! for PostgreSQL, MySQL, and SQLite.

use std::rc::Rc;

use db_core::driver::DbEngine;
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, hsla, px, transparent_black,
};
use ui_kit::ThemeTokens;

/// Ordered list of supported MVP engines shown in the switcher.
pub const SUPPORTED_ENGINES: [DbEngine; 3] =
    [DbEngine::Postgres, DbEngine::MySql, DbEngine::Sqlite];

/// Full human-readable display name for `engine`.
pub fn engine_label(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PostgreSQL",
        DbEngine::MySql => "MySQL",
        DbEngine::Sqlite => "SQLite",
    }
}

/// Compact 2-letter monospaced badge for `engine`.
pub fn engine_short_badge(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PG",
        DbEngine::MySql => "MY",
        DbEngine::Sqlite => "SL",
    }
}

/// Default TCP port for networked engines, or `None` for local file-based SQLite.
pub fn default_port_for_engine(engine: DbEngine) -> Option<u16> {
    match engine {
        DbEngine::Postgres => Some(5432),
        DbEngine::MySql => Some(3306),
        DbEngine::Sqlite => None,
    }
}

/// Default login username suggested when creating a new connection profile.
pub fn default_username_for_engine(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "postgres",
        DbEngine::MySql => "root",
        DbEngine::Sqlite => "",
    }
}

/// Default database/catalog name suggested when creating a new connection profile.
pub fn default_database_for_engine(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "postgres",
        DbEngine::MySql => "",
        DbEngine::Sqlite => "main",
    }
}

pub(crate) fn engine_badge_color(engine: DbEngine, tokens: &ThemeTokens) -> Hsla {
    match engine {
        DbEngine::Postgres => tokens.badge_db,
        DbEngine::MySql => tokens.warning,
        DbEngine::Sqlite => tokens.badge_table,
    }
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

/// Mouse-first 3-way segmented control for choosing PostgreSQL, MySQL, or SQLite
/// inside the Connection Manager profile form.
pub fn render_engine_switcher(
    selected: DbEngine,
    tokens: &ThemeTokens,
    on_select: impl Fn(DbEngine, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_select = Rc::new(on_select);

    let mut container = div()
        .id("engine-switcher")
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle);

    for (idx, engine) in SUPPORTED_ENGINES.into_iter().enumerate() {
        let is_selected = engine == selected;
        let badge_color = engine_badge_color(engine, tokens);
        let cb = Rc::clone(&on_select);

        let badge = div()
            .flex()
            .items_center()
            .justify_center()
            .px(px(4.0))
            .py(px(1.0))
            .rounded(px(3.0))
            .bg(with_alpha(badge_color, if is_selected { 0.22 } else { 0.12 }))
            .border_1()
            .border_color(with_alpha(
                badge_color,
                if is_selected { 0.45 } else { 0.24 },
            ))
            .font_family(tokens.font_mono.clone())
            .text_size(px(10.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(badge_color)
            .child(engine_short_badge(engine));

        let hover_bg = tokens.bg_hover;
        let hover_fg = tokens.text_primary;

        let mut segment = div()
            .id(("engine-switcher-item", idx))
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .h(px(28.0))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm - 1.0))
            .border_1()
            .font_family(tokens.font_sans.clone())
            .text_size(px(tokens.text_sm))
            .font_weight(if is_selected {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .cursor_pointer()
            .child(badge)
            .child(engine_label(engine))
            .on_click(move |_ev, window, cx| cb(engine, window, cx));

        segment = if is_selected {
            segment
                .bg(tokens.bg_selected)
                .border_color(with_alpha(tokens.accent, 0.55))
                .text_color(tokens.text_primary)
        } else {
            segment
                .bg(transparent_black())
                .border_color(transparent_black())
                .text_color(tokens.text_secondary)
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        };

        container = container.child(segment);
    }

    container.into_any_element()
}
