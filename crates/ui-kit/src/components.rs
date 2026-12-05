//! Mouse-first Linear-style UI primitives built directly on GPUI + `ThemeTokens`.

use gpui::{
    Div, ElementId, FontWeight, Hsla, InteractiveElement, ParentElement, SharedString, Stateful,
    Styled, div, hsla, px, transparent_black,
};

use crate::tokens::ThemeTokens;
use crate::virtual_tree::TreeNodeKind;

/// Visual emphasis variants for mouse-first buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    hsla(color.h, color.s, color.l, alpha.clamp(0.0, 1.0))
}

/// Base interactive button primitive styled with `ThemeTokens`.
///
/// Returns a `Stateful<Div>` so callers can attach `.on_click(...)`,
/// `.w_full()`, or additional layout modifiers directly.
pub fn button_base(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(tokens.spacing_xs))
        .h(px(26.0))
        .px(px(tokens.spacing_sm + 2.0))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_sm))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer();

    let styled = match variant {
        ButtonVariant::Primary => {
            let accent_hover = tokens.accent_hover;
            base.bg(tokens.accent)
                .border_color(with_alpha(tokens.accent_hover, 0.45))
                .text_color(tokens.text_primary)
                .hover(move |s| s.bg(accent_hover))
        }
        ButtonVariant::Secondary => {
            let hover_bg = tokens.bg_hover;
            let strong_border = tokens.border_strong;
            base.bg(tokens.bg_surface_elevated)
                .border_color(tokens.border_default)
                .text_color(tokens.text_primary)
                .hover(move |s| s.bg(hover_bg).border_color(strong_border))
        }
        ButtonVariant::Ghost => {
            let hover_bg = tokens.bg_hover;
            let hover_fg = tokens.text_primary;
            base.bg(transparent_black())
                .border_color(transparent_black())
                .text_color(tokens.text_secondary)
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        }
        ButtonVariant::Danger => {
            let danger_hover_bg = with_alpha(tokens.danger, 0.24);
            let danger_hover_border = with_alpha(tokens.danger, 0.55);
            base.bg(with_alpha(tokens.danger, 0.14))
                .border_color(with_alpha(tokens.danger, 0.35))
                .text_color(tokens.danger)
                .hover(move |s| s.bg(danger_hover_bg).border_color(danger_hover_border))
        }
    };

    styled.child(label.into())
}

/// Compact semantic status pill with a leading indicator dot.
pub fn status_pill(
    label: impl Into<SharedString>,
    color: Hsla,
    tokens: &ThemeTokens,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(999.0))
        .bg(with_alpha(color, 0.14))
        .border_1()
        .border_color(with_alpha(color, 0.30))
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(div().w(px(6.0)).h(px(6.0)).rounded(px(999.0)).bg(color))
        .child(label.into())
}

/// Compact monospaced schema-object kind badge (`DB`, `S`, `T`, `V`, `MV`, `fn`, `C`, etc.).
pub fn kind_pill(kind: TreeNodeKind, tokens: &ThemeTokens) -> Div {
    let color = tokens.badge_color(kind);
    let label = ThemeTokens::badge_label(kind);

    div()
        .flex()
        .items_center()
        .justify_center()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(tokens.radius_sm))
        .bg(with_alpha(color, 0.14))
        .border_1()
        .border_color(with_alpha(color, 0.28))
        .font_family(tokens.font_mono.clone())
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(label)
}

/// Muted Linear-style section divider header with an optional right-aligned count badge.
pub fn section_header(
    title: impl Into<SharedString>,
    count: Option<usize>,
    tokens: &ThemeTokens,
) -> Div {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(26.0))
        .px(px(tokens.spacing_md))
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.text_muted)
        .child(title.into());

    if let Some(count) = count {
        row = row.child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_surface_elevated)
                .border_1()
                .border_color(tokens.border_subtle)
                .font_family(tokens.font_mono.clone())
                .text_size(px(10.5))
                .font_weight(FontWeight::NORMAL)
                .text_color(tokens.text_secondary)
                .child(count.to_string()),
        );
    }

    row
}

/// Top panel header bar with crisp 1px bottom hairline and optional muted subtitle.
///
/// Additional right-side action controls can be appended via `.child(...)`.
pub fn panel_header(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    tokens: &ThemeTokens,
) -> Div {
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_sm))
        .min_w_0()
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.text_primary)
                .child(title.into()),
        );

    if let Some(subtitle) = subtitle {
        left = left.child(
            div()
                .font_family(tokens.font_mono.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(subtitle),
        );
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(tokens.header_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_surface)
        .border_b_1()
        .border_color(tokens.border_subtle)
        .child(left)
}

/// Calm centered empty state for panels, browsers, and result views.
pub fn empty_state(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    tokens: &ThemeTokens,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(tokens.spacing_xs))
        .p(px(tokens.spacing_lg))
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_md))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.text_primary)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(360.0))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .text_color(tokens.text_muted)
                .child(description.into()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::theme;

    #[test]
    fn component_builders_construct_headlessly() {
        let t = theme();

        for (idx, variant) in [
            ButtonVariant::Primary,
            ButtonVariant::Secondary,
            ButtonVariant::Ghost,
            ButtonVariant::Danger,
        ]
        .into_iter()
        .enumerate()
        {
            let _btn = button_base(("btn", idx), "Action", variant, &t);
        }

        let _pill = status_pill("Connected", t.success, &t);

        for kind in [
            TreeNodeKind::Connection,
            TreeNodeKind::Database,
            TreeNodeKind::Schema,
            TreeNodeKind::Folder,
            TreeNodeKind::Table,
            TreeNodeKind::View,
            TreeNodeKind::MaterializedView,
            TreeNodeKind::Function,
            TreeNodeKind::Procedure,
            TreeNodeKind::Column,
        ] {
            let _badge = kind_pill(kind, &t);
        }

        let _sec_some = section_header("Tables", Some(10_000), &t);
        let _sec_none = section_header("Connections", None, &t);
        let _hdr_sub = panel_header("Schema Browser", Some("postgres@localhost".into()), &t);
        let _hdr_no_sub = panel_header("DDL", None, &t);
        let _empty = empty_state("No connections", "Create a PostgreSQL profile to begin.", &t);
    }
}
