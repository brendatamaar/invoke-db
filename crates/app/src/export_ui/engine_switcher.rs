//! Multi-engine profile metadata defaults and 3-way mouse-first GPUI segmented switcher
//! for PostgreSQL, MySQL, and SQLite.

use std::rc::Rc;

use db_core::driver::DbEngine;
use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, transparent_black,
};
use ui_kit::{BrandIcon, TextStyleExt, ThemeTokens, brand_icon, segmented_well};

/// Official monochrome brand icon for `engine`.
pub fn engine_brand_icon(engine: DbEngine) -> BrandIcon {
    match engine {
        DbEngine::Postgres => BrandIcon::Postgres,
        DbEngine::MySql => BrandIcon::MySql,
        DbEngine::Sqlite => BrandIcon::Sqlite,
    }
}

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

/// Mouse-first 3-way segmented control for choosing PostgreSQL, MySQL, or SQLite
/// inside the Connection Manager profile form.
pub fn render_engine_switcher(
    selected: DbEngine,
    tokens: &ThemeTokens,
    on_select: impl Fn(DbEngine, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_select = Rc::new(on_select);

    let mut container = segmented_well(tokens).id("engine-switcher").w_full();

    for (idx, engine) in SUPPORTED_ENGINES.into_iter().enumerate() {
        let is_selected = engine == selected;
        let badge_color = engine_badge_color(engine, tokens);
        let cb = Rc::clone(&on_select);

        let badge = brand_icon(
            engine_brand_icon(engine),
            16.0,
            if is_selected {
                tokens.accent
            } else {
                badge_color
            },
        );

        let hover_bg = tokens.bg_hover;
        let hover_fg = tokens.ink;

        let mut segment = div()
            .id(("engine-switcher-item", idx))
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(tokens.spacing_xs + 2.0))
            .h(px(tokens.control_height))
            .px(px(tokens.spacing_sm))
            .rounded(px(tokens.radius_sm))
            .border_1()
            .text_style(&::tokens::TEXT_BODY, tokens)
            .font_weight(if is_selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .cursor_pointer()
            .child(badge)
            .child(engine_label(engine))
            .on_click(move |_ev, window, cx| cb(engine, window, cx));

        segment = if is_selected {
            segment
                .bg(tokens.bg_raised)
                .border_color(tokens.line_control)
                .text_color(tokens.ink)
        } else {
            segment
                .bg(transparent_black())
                .border_color(transparent_black())
                .text_color(tokens.ink_muted)
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        };

        container = container.child(segment);
    }

    container.into_any_element()
}
