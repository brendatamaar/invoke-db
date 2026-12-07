//! Mouse-first Linear-style UI primitives built directly on GPUI + `ThemeTokens`.

use gpui::{
    AnyView, App, AppContext, Context, Div, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, Stateful, Styled, Window, div, hsla, px,
    transparent_black, white,
};

use crate::icon::{Icon, IconName};
use crate::tokens::{ThemeTokens, theme};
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

/// Small hover label, usually an action name followed by its shortcut.
struct Tooltip {
    label: SharedString,
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = theme();
        // The outer padding keeps the label clear of the pointer.
        div().pl(px(2.0)).pt(px(6.0)).child(
            div()
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_surface_elevated)
                .border_1()
                .border_color(tokens.border_default)
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_secondary)
                .child(self.label.clone()),
        )
    }
}

/// Builder for `.tooltip(...)` on any stateful element.
pub fn tooltip(label: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let label = label.into();
    move |_window, cx| {
        let label = label.clone();
        cx.new(|_| Tooltip { label }).into()
    }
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
        .h(px(tokens.control_height))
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
                .border_color(tokens.accent)
                .text_color(white())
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

/// Interactive button with a leading monochrome outline icon.
pub fn button_with_icon(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let icon_color = match variant {
        ButtonVariant::Primary => white(),
        ButtonVariant::Secondary => tokens.text_secondary,
        ButtonVariant::Ghost => tokens.text_muted,
        ButtonVariant::Danger => tokens.danger,
    };

    let base = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(tokens.control_height))
        .px(px(tokens.spacing_sm + 1.0))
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
                .border_color(tokens.accent)
                .text_color(white())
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

    styled
        .child(Icon::new(icon, icon_color).small())
        .child(label.into())
}

/// Compact square icon-only button for tab strips, section headers, and card actions.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let icon_color = match variant {
        ButtonVariant::Primary => white(),
        ButtonVariant::Secondary => tokens.text_secondary,
        ButtonVariant::Ghost => tokens.text_muted,
        ButtonVariant::Danger => tokens.danger,
    };

    let base = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(tokens.radius_sm))
        .border_1()
        .cursor_pointer();

    let styled = match variant {
        ButtonVariant::Primary => {
            let accent_hover = tokens.accent_hover;
            base.bg(tokens.accent)
                .border_color(tokens.accent)
                .hover(move |s| s.bg(accent_hover))
        }
        ButtonVariant::Secondary => {
            let hover_bg = tokens.bg_hover;
            let strong_border = tokens.border_strong;
            base.bg(tokens.bg_surface_elevated)
                .border_color(tokens.border_default)
                .hover(move |s| s.bg(hover_bg).border_color(strong_border))
        }
        ButtonVariant::Ghost => {
            let hover_bg = tokens.bg_hover;
            base.bg(transparent_black())
                .border_color(transparent_black())
                .hover(move |s| s.bg(hover_bg))
        }
        ButtonVariant::Danger => {
            let danger_hover_bg = with_alpha(tokens.danger, 0.22);
            base.bg(transparent_black())
                .border_color(transparent_black())
                .hover(move |s| s.bg(danger_hover_bg))
        }
    };

    styled.child(Icon::new(icon, icon_color).small())
}

/// Linear / Invoke-Git style segmented control well (`bg_input` + `border_subtle`).
pub fn segmented_well(tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_input)
        .border_1()
        .border_color(tokens.border_subtle)
}

/// Individual option inside a [`segmented_well`].
pub fn segmented_item(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    active: bool,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let hover_bg = tokens.bg_hover;
    let hover_fg = tokens.text_primary;
    let icon_color = if active {
        tokens.text_primary
    } else {
        tokens.text_muted
    };

    let base = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(22.0))
        .px(px(8.0))
        .rounded(px(tokens.radius_sm))
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .cursor_pointer()
        .child(Icon::new(icon, icon_color).size(12.0))
        .child(label.into());

    if active {
        base.bg(tokens.bg_surface_elevated)
            .font_weight(FontWeight::MEDIUM)
            .text_color(tokens.text_primary)
    } else {
        base.text_color(tokens.text_muted)
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
    }
}

/// Subtle keyboard shortcut hint (e.g. `Ctrl+Enter`).
pub fn kbd_hint(shortcut: impl Into<SharedString>, tokens: &ThemeTokens) -> Div {
    div()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(with_alpha(tokens.bg_input, 0.75))
        .border_1()
        .border_color(tokens.border_subtle)
        .font_family(tokens.font_sans.clone())
        .text_size(px(tokens.text_xs))
        .text_color(tokens.text_muted)
        .child(shortcut.into())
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

/// Calm centered empty state with a subtle monochrome icon container and optional shortcut hint.
pub fn empty_state_with_icon(
    icon: IconName,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    shortcut_hint: Option<SharedString>,
    tokens: &ThemeTokens,
) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap(px(6.0))
        .p(px(tokens.spacing_lg))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .mb(px(2.0))
                .rounded(px(tokens.radius_md))
                .bg(tokens.bg_surface)
                .border_1()
                .border_color(tokens.border_subtle)
                .child(Icon::new(icon, tokens.text_muted).size(16.0)),
        )
        .child(
            div()
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_sm))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tokens.text_secondary)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(380.0))
                .font_family(tokens.font_sans.clone())
                .text_size(px(tokens.text_xs))
                .text_color(tokens.text_muted)
                .child(description.into()),
        );

    if let Some(hint) = shortcut_hint {
        col = col.child(div().pt(px(2.0)).child(kbd_hint(hint, tokens)));
    }

    col
}

#[cfg(test)]
mod tests {
    use super::*;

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
