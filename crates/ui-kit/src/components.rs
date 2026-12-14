//! Mouse-first UI primitives in the Invoke Git design language, built on GPUI
//! and [`ThemeTokens`].
//!
//! Every colour, size, radius and text style comes from the tokens: buttons
//! are 28px (`row-list`) with `radius-md`, pills use the soft state fills,
//! section labels use the uppercase `label` style, and only floating things
//! (tooltips, popovers, dialogs) cast `shadow-overlay`.

use gpui::{
    AnyView, App, AppContext, BoxShadow, Context, Div, ElementId, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, point, px, transparent_black,
};

use crate::icon::{ICON_SIZE, ICON_SIZE_SM, Icon, IconName};
use crate::text::TextStyleExt;
use crate::theme::ThemeExt;
use crate::tokens::ThemeTokens;
use crate::virtual_tree::TreeNodeKind;

/// Focus ring width (half of `space-1`, 2px), drawn outside the control.
pub const FOCUS_RING_WIDTH: f32 = ::tokens::SPACE_1 / 2.0;

/// Opacity of a filled (primary / danger) button while hovered and pressed,
/// as in Invoke Git.
const FILL_HOVER_OPACITY: f32 = 0.9;
const FILL_ACTIVE_OPACITY: f32 = 0.8;

/// Visual emphasis variants for mouse-first buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    /// `accent` fill, `on-accent` label. At most one per view.
    Primary,
    /// `bg-raised` fill, `ink` label, `line` border; `bg-hover` on hover.
    Secondary,
    /// No fill, `ink-muted` label; `bg-hover` + `ink` on hover.
    Ghost,
    /// `danger` fill, `on-danger` label. Destructive actions only.
    Danger,
}

/// The 2px `focus` ring as a box shadow, for `.shadow(...)` on a focused
/// control.
pub fn focus_ring(tokens: &ThemeTokens) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: tokens.focus,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(FOCUS_RING_WIDTH),
    }]
}

/// Small hover label, usually an action name followed by its shortcut.
struct Tooltip {
    label: SharedString,
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = cx.theme_tokens();
        // The outer padding keeps the label clear of the pointer.
        div()
            .pl(px(tokens.spacing_xs / 2.0))
            .pt(px(tokens.spacing_sm))
            .child(
                div()
                    .px(px(tokens.spacing_sm))
                    .py(px(tokens.spacing_xs / 2.0))
                    .rounded(px(tokens.radius_md))
                    .bg(tokens.bg_raised)
                    .border_1()
                    .border_color(tokens.line)
                    .shadow(tokens.shadow_overlay.clone())
                    .text_style(&::tokens::TEXT_SMALL, &tokens)
                    .text_color(tokens.ink)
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

/// Label/icon colour for a button variant.
fn button_ink(variant: ButtonVariant, tokens: &ThemeTokens) -> Hsla {
    match variant {
        ButtonVariant::Primary => tokens.on_accent,
        ButtonVariant::Secondary => tokens.ink,
        ButtonVariant::Ghost => tokens.ink_muted,
        ButtonVariant::Danger => tokens.on_danger,
    }
}

/// Icon colour for a button variant (secondary icons sit back in
/// `ink-muted`, as in Invoke Git).
fn button_icon_ink(variant: ButtonVariant, tokens: &ThemeTokens) -> Hsla {
    match variant {
        ButtonVariant::Secondary => tokens.ink_muted,
        other => button_ink(other, tokens),
    }
}

/// Fill, border and hover/press states for a button variant.
fn apply_variant(
    base: Stateful<Div>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let hover_bg = tokens.bg_hover;
    let hover_border = tokens.line_control;
    let hover_ink = tokens.ink;
    let base = base.border_1().text_color(button_ink(variant, tokens));
    match variant {
        ButtonVariant::Primary => base
            .bg(tokens.accent)
            .border_color(tokens.accent)
            .hover(|s| s.opacity(FILL_HOVER_OPACITY))
            .active(|s| s.opacity(FILL_ACTIVE_OPACITY)),
        ButtonVariant::Secondary => base
            .bg(tokens.bg_raised)
            .border_color(tokens.line)
            .hover(move |s| s.bg(hover_bg).border_color(hover_border))
            .active(|s| s.opacity(FILL_ACTIVE_OPACITY)),
        ButtonVariant::Ghost => base
            .bg(transparent_black())
            .border_color(transparent_black())
            .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
            .active(|s| s.opacity(FILL_ACTIVE_OPACITY)),
        ButtonVariant::Danger => base
            .bg(tokens.danger)
            .border_color(tokens.danger)
            .hover(|s| s.opacity(FILL_HOVER_OPACITY))
            .active(|s| s.opacity(FILL_ACTIVE_OPACITY)),
    }
}

/// The shared shape of a default (28px) or compact (24px) button.
fn button_shell(id: impl Into<ElementId>, compact: bool, tokens: &ThemeTokens) -> Stateful<Div> {
    let (height, pad_x, radius, style) = if compact {
        (
            tokens.control_height_compact,
            tokens.spacing_sm,
            tokens.radius_sm,
            &::tokens::TEXT_SMALL,
        )
    } else {
        (
            tokens.control_height,
            tokens.spacing_md,
            tokens.radius_md,
            &::tokens::TEXT_BODY_MEDIUM,
        )
    };
    let shell = div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(tokens.spacing_xs))
        .whitespace_nowrap()
        .h(px(height))
        .px(px(pad_x))
        .rounded(px(radius))
        .text_style(style, tokens)
        .cursor_pointer();
    if compact {
        shell.font_weight(FontWeight::MEDIUM)
    } else {
        shell
    }
}

/// Base interactive button: 28px (`row-list`), `radius-md`, `body-medium`.
///
/// Returns a `Stateful<Div>` so callers can attach `.on_click(...)`,
/// `.w_full()`, or additional layout modifiers directly.
pub fn button_base(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    apply_variant(button_shell(id, false, tokens), variant, tokens).child(label.into())
}

/// Compact 24px button (`radius-sm`, `small` 500) for use inside 28px rows,
/// table cells and dense toolbars.
pub fn button_compact(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    apply_variant(button_shell(id, true, tokens), variant, tokens).child(label.into())
}

/// Interactive 28px button with a leading monochrome outline icon.
pub fn button_with_icon(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    apply_variant(button_shell(id, false, tokens), variant, tokens)
        .child(Icon::new(icon, button_icon_ink(variant, tokens)).small())
        .child(label.into())
}

/// Compact 24px button with a leading icon, for dense toolbars.
pub fn button_compact_with_icon(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    apply_variant(button_shell(id, true, tokens), variant, tokens)
        .child(Icon::new(icon, button_icon_ink(variant, tokens)).size(ICON_SIZE_SM))
        .child(label.into())
}

/// The quiet destructive trigger with a label (compact, 24px): no fill,
/// `danger` icon and text, `bg-hover` on hover. A solid `Danger` button is
/// for the confirming button of a destructive dialog only.
pub fn button_quiet_danger(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let hover_bg = tokens.bg_hover;
    button_shell(id, true, tokens)
        .border_1()
        .border_color(transparent_black())
        .text_color(tokens.danger)
        .hover(move |s| s.bg(hover_bg))
        .active(|s| s.opacity(FILL_ACTIVE_OPACITY))
        .child(Icon::new(icon, tokens.danger).size(ICON_SIZE_SM))
        .child(label.into())
}

/// A compact (24px) button that cannot be pressed now: `ink-faint`, no
/// fill, no hover, the default cursor.
pub fn button_compact_disabled(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    button_shell(id, true, tokens)
        .border_1()
        .border_color(transparent_black())
        .text_color(tokens.ink_faint)
        .cursor_default()
        .child(Icon::new(icon, tokens.ink_faint).size(ICON_SIZE_SM))
        .child(label.into())
}

/// Compact square (24px) icon-only button for tab strips, section headers
/// and card actions. Pair it with [`tooltip`]: an icon alone needs one.
///
/// `Danger` here is the quiet destructive trigger: no fill, a `danger` icon,
/// `bg-hover` on hover.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    variant: ButtonVariant,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let size = tokens.control_height_compact;
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(tokens.radius_md))
        .cursor_pointer();
    let hover_bg = tokens.bg_hover;
    let (styled, icon_color) = match variant {
        ButtonVariant::Danger => (
            base.border_1()
                .border_color(transparent_black())
                .hover(move |s| s.bg(hover_bg))
                .active(|s| s.opacity(FILL_ACTIVE_OPACITY)),
            tokens.danger,
        ),
        other => (
            apply_variant(base, other, tokens),
            button_icon_ink(other, tokens),
        ),
    };
    styled.child(Icon::new(icon, icon_color).small())
}

/// Segmented control well: a `bg-app` well with a hairline `line` border.
pub fn segmented_well(tokens: &ThemeTokens) -> Div {
    let inset = tokens.spacing_xs / 2.0;
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(inset))
        .p(px(inset))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
}

/// Individual option inside a [`segmented_well`]; the chosen option is
/// raised (`bg-raised`, `ink`, 500).
pub fn segmented_item(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
    active: bool,
    tokens: &ThemeTokens,
) -> Stateful<Div> {
    let hover_bg = tokens.bg_hover;
    let hover_fg = tokens.ink;
    let icon_color = if active { tokens.ink } else { tokens.ink_muted };

    let base = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .whitespace_nowrap()
        .h(px(tokens.control_height_compact))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .cursor_pointer()
        .child(Icon::new(icon, icon_color).size(ICON_SIZE_SM))
        .child(label.into());

    if active {
        base.bg(tokens.bg_raised)
            .font_weight(FontWeight::MEDIUM)
            .text_color(tokens.ink)
    } else {
        base.text_color(tokens.ink_muted)
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
    }
}

/// Keyboard shortcut hint (e.g. `Ctrl+Enter`) in `code-small`.
pub fn kbd_hint(shortcut: impl Into<SharedString>, tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(::tokens::ROW_DIFF))
        .px(px(tokens.spacing_xs))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_app)
        .border_1()
        .border_color(tokens.line)
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
        .text_color(tokens.ink_muted)
        .child(shortcut.into())
}

/// Tone of a [`status_pill`] / [`pill`]: which soft fill and ink it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PillTone {
    /// `accent-soft` / `accent`: the active or current thing.
    #[default]
    Accent,
    /// `bg-raised` / `ink-muted` with a `line` border.
    Neutral,
    /// `add-bg` / `add-ink`: connected, succeeded, clean.
    Success,
    /// `warning-soft` / `warning`: pending, paused, slow.
    Warning,
    /// `remove-bg` / `remove-ink`: failed, disconnected, error.
    Danger,
}

impl PillTone {
    /// The tone whose ink is `color`, so callers passing a semantic token
    /// colour (`tokens.success`, `tokens.warning`, ...) get the matching
    /// soft fill. Unknown colours are neutral.
    pub fn from_color(color: Hsla, tokens: &ThemeTokens) -> Self {
        if color == tokens.accent || color == tokens.info {
            PillTone::Accent
        } else if color == tokens.add_ink {
            PillTone::Success
        } else if color == tokens.warning {
            PillTone::Warning
        } else if color == tokens.danger || color == tokens.remove_ink {
            PillTone::Danger
        } else {
            PillTone::Neutral
        }
    }

    /// `(fill, ink, bordered)` for this tone.
    pub fn colors(self, tokens: &ThemeTokens) -> (Hsla, Hsla, bool) {
        match self {
            PillTone::Accent => (tokens.accent_soft, tokens.accent, false),
            PillTone::Neutral => (tokens.bg_raised, tokens.ink_muted, true),
            PillTone::Success => (tokens.add_bg, tokens.add_ink, false),
            PillTone::Warning => (tokens.warning_soft, tokens.warning, false),
            PillTone::Danger => (tokens.remove_bg, tokens.remove_ink, false),
        }
    }
}

/// A compact 20px (`row-diff`) pill in the `small` style, `radius-sm`.
pub fn pill(label: impl Into<SharedString>, tone: PillTone, tokens: &ThemeTokens) -> Div {
    let (fill, ink, bordered) = tone.colors(tokens);
    let pill = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .whitespace_nowrap()
        .h(px(::tokens::ROW_DIFF))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_sm))
        .bg(fill)
        .text_style(&::tokens::TEXT_SMALL, tokens)
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink);
    let pill = if bordered {
        pill.border_1().border_color(tokens.line)
    } else {
        pill
    };
    pill.child(label.into())
}

/// Status pill with a leading indicator dot. `color` picks the tone (see
/// [`PillTone::from_color`]); the dot always carries the tone's ink so the
/// state is not shown by the fill alone.
pub fn status_pill(label: impl Into<SharedString>, color: Hsla, tokens: &ThemeTokens) -> Div {
    let tone = PillTone::from_color(color, tokens);
    let (_, ink, _) = tone.colors(tokens);
    let dot = tokens.spacing_xs + tokens.spacing_xs / 2.0;
    pill(label, tone, tokens).child(div().size(px(dot)).rounded_full().bg(ink))
}

/// `accent-soft` pill with `accent` text: the current database, active
/// schema or connected profile.
pub fn accent_pill(label: impl Into<SharedString>, tokens: &ThemeTokens) -> Div {
    pill(label, PillTone::Accent, tokens)
}

/// Compact monospaced schema-object kind badge (`DB`, `S`, `T`, `V`, `MV`,
/// `fn`, `C`, ...), tinted with the kind's lane colour.
pub fn kind_pill(kind: TreeNodeKind, tokens: &ThemeTokens) -> Div {
    let color = tokens.badge_color(kind);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(tokens.spacing_lg))
        .px(px(tokens.spacing_xs))
        .rounded(px(tokens.radius_sm))
        .bg(tokens.bg_raised)
        .border_1()
        .border_color(tokens.line)
        .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(ThemeTokens::badge_label(kind))
}

/// Uppercase section label (`label` style, `ink-muted`) on a 28px row, with
/// an optional right-aligned count.
pub fn section_header(
    title: impl Into<SharedString>,
    count: Option<usize>,
    tokens: &ThemeTokens,
) -> Div {
    let title: SharedString = title.into();
    let mut row = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(tokens.row_height))
        .px(px(tokens.spacing_md))
        .text_style(&::tokens::TEXT_LABEL, tokens)
        .text_color(tokens.ink_muted)
        .child(SharedString::from(title.to_uppercase()));

    if let Some(count) = count {
        row = row.child(
            div()
                .px(px(tokens.spacing_xs + tokens.spacing_xs / 2.0))
                .rounded(px(tokens.radius_sm))
                .bg(tokens.bg_raised)
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(count.to_string()),
        );
    }

    row
}

/// Panel header bar: 40px (`toolbar`), `bg-panel`, a `line` bottom edge,
/// `title` style heading and an optional `code-small` subtitle.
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
                .flex_none()
                .text_style(&::tokens::TEXT_TITLE, tokens)
                .text_color(tokens.ink)
                .child(title.into()),
        );

    if let Some(subtitle) = subtitle {
        left = left.child(
            div()
                .min_w_0()
                .truncate()
                .text_style(&::tokens::TEXT_CODE_SMALL, tokens)
                .text_color(tokens.ink_muted)
                .child(subtitle),
        );
    }

    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(tokens.spacing_sm))
        .w_full()
        .h(px(tokens.toolbar_height))
        .px(px(tokens.spacing_md))
        .bg(tokens.bg_panel)
        .border_b_1()
        .border_color(tokens.line)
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
        .p(px(tokens.spacing_2xl))
        .child(
            div()
                .text_style(&::tokens::TEXT_TITLE, tokens)
                .text_color(tokens.ink)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(tokens.dialog_width * 0.75))
                .text_style(&::tokens::TEXT_BODY, tokens)
                .text_color(tokens.ink_muted)
                .text_center()
                .child(description.into()),
        )
}

/// Calm centered empty state with a monochrome icon tile and an optional
/// shortcut hint.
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
        .gap(px(tokens.spacing_sm))
        .p(px(tokens.spacing_2xl))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(tokens.spacing_2xl))
                .mb(px(tokens.spacing_xs))
                .rounded(px(tokens.radius_md))
                .bg(tokens.bg_raised)
                .border_1()
                .border_color(tokens.line)
                .child(Icon::new(icon, tokens.ink_muted).size(ICON_SIZE)),
        )
        .child(
            div()
                .text_style(&::tokens::TEXT_TITLE, tokens)
                .text_color(tokens.ink)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(tokens.dialog_width * 0.75))
                .text_style(&::tokens::TEXT_BODY, tokens)
                .text_color(tokens.ink_muted)
                .text_center()
                .child(description.into()),
        );

    if let Some(hint) = shortcut_hint {
        col = col.child(
            div()
                .pt(px(tokens.spacing_xs))
                .child(kbd_hint(hint, tokens)),
        );
    }

    col
}

/// A 1px horizontal `line` divider that fills the width.
pub fn divider_h(tokens: &ThemeTokens) -> Div {
    div().flex_none().h(px(1.)).w_full().bg(tokens.line)
}

/// A 1px vertical `line` divider, 20px tall, as between toolbar groups.
pub fn divider_v(tokens: &ThemeTokens) -> Div {
    div()
        .flex_none()
        .w(px(1.))
        .h(px(::tokens::ROW_DIFF))
        .bg(tokens.line)
}

/// What a [`banner`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
    /// `accent` on `accent-soft`.
    Info,
    /// `add-ink` on `add-bg`.
    Success,
    /// `warning` on `warning-soft`.
    Warning,
    /// `danger` on `remove-bg`.
    Danger,
}

impl BannerKind {
    /// `(fill, ink)` for this kind.
    pub fn colors(self, tokens: &ThemeTokens) -> (Hsla, Hsla) {
        match self {
            BannerKind::Info => (tokens.accent_soft, tokens.accent),
            BannerKind::Success => (tokens.add_bg, tokens.add_ink),
            BannerKind::Warning => (tokens.warning_soft, tokens.warning),
            BannerKind::Danger => (tokens.remove_bg, tokens.danger),
        }
    }
}

/// A message bar with a leading 2px indicator in the kind's ink. Append
/// action buttons with `.child(...)`; they wrap under the message when the
/// bar is narrow.
pub fn banner(kind: BannerKind, message: impl Into<SharedString>, tokens: &ThemeTokens) -> Div {
    let (fill, ink) = kind.colors(tokens);
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(tokens.spacing_md))
        .w_full()
        .px(px(tokens.spacing_md))
        .py(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_md))
        .bg(fill)
        .border_1()
        .border_color(tokens.line)
        .text_style(&::tokens::TEXT_BODY, tokens)
        .text_color(ink)
        .child(
            div()
                .flex_none()
                .w(px(FOCUS_RING_WIDTH))
                .h(px(tokens.spacing_lg))
                .rounded(px(tokens.radius_sm))
                .bg(ink),
        )
        .child(div().flex_1().min_w_0().child(message.into()))
}

/// A floating card for dialogs and popovers: `bg-panel`, `radius-lg`, a
/// `line` border and `shadow-overlay`. Use [`menu_card`] for menus.
pub fn overlay_card(tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(tokens.radius_lg))
        .bg(tokens.bg_panel)
        .border_1()
        .border_color(tokens.line)
        .shadow(tokens.shadow_overlay.clone())
        .overflow_hidden()
}

/// The full-window layer behind a modal dialog: the translucent `scrim`,
/// occluding clicks and scrolls to what is behind, centring its child.
/// Put an [`overlay_card`] inside with `.child(...)`.
pub fn modal_scrim(tokens: &ThemeTokens) -> Div {
    div()
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(tokens.scrim)
}

/// A floating menu or dropdown: `bg-raised`, `radius-lg`, `shadow-overlay`.
pub fn menu_card(tokens: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .p(px(tokens.spacing_xs))
        .rounded(px(tokens.radius_lg))
        .bg(tokens.bg_raised)
        .border_1()
        .border_color(tokens.line)
        .shadow(tokens.shadow_overlay.clone())
}

/// The frame of a single-line input: 28px, `radius-md`, `line-control`
/// border on `bg-app`; when `focused`, a `focus` border and 2px ring. Put
/// the text element inside with `.child(...)`.
pub fn input_shell(focused: bool, tokens: &ThemeTokens) -> Div {
    let shell = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(tokens.spacing_xs))
        .h(px(tokens.control_height))
        .px(px(tokens.spacing_sm))
        .rounded(px(tokens.radius_md))
        .bg(tokens.bg_input)
        .border_1()
        .text_style(&::tokens::TEXT_BODY, tokens)
        .text_color(tokens.ink);
    if focused {
        shell.border_color(tokens.focus).shadow(focus_ring(tokens))
    } else {
        shell.border_color(tokens.line_control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VARIANTS: [ButtonVariant; 4] = [
        ButtonVariant::Primary,
        ButtonVariant::Secondary,
        ButtonVariant::Ghost,
        ButtonVariant::Danger,
    ];

    fn both() -> [ThemeTokens; 2] {
        [ThemeTokens::dark(), ThemeTokens::light()]
    }

    #[test]
    fn component_builders_construct_headlessly() {
        for t in both() {
            for (idx, variant) in VARIANTS.into_iter().enumerate() {
                let _btn = button_base(("btn", idx), "Action", variant, &t);
                let _compact = button_compact(("compact", idx), "Action", variant, &t);
                let _with_icon = button_with_icon(("bi", idx), IconName::Play, "Run", variant, &t);
                let _icon = icon_button(("ib", idx), IconName::Close, variant, &t);
                let _ci = button_compact_with_icon(("ci", idx), IconName::Plus, "Add", variant, &t);
            }

            for color in [t.success, t.warning, t.danger, t.accent, t.ink_muted] {
                let _pill = status_pill("Connected", color, &t);
            }
            let _accent = accent_pill("public", &t);
            let _scrim = modal_scrim(&t);
            let _quiet = button_quiet_danger("qd", IconName::Trash, "Delete row", &t);
            let _off = button_compact_disabled("off", IconName::Check, "Review SQL", &t);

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
            let _empty = empty_state("No connections", "Create a profile to begin.", &t);
            let _empty_icon = empty_state_with_icon(
                IconName::Database,
                "No connections",
                "Create a profile to begin.",
                Some("Ctrl+N".into()),
                &t,
            );
            let _well = segmented_well(&t)
                .child(segmented_item("a", IconName::Table, "Data", true, &t))
                .child(segmented_item("b", IconName::Code, "DDL", false, &t));
            let _kbd = kbd_hint("Ctrl+Enter", &t);
            let _dh = divider_h(&t);
            let _dv = divider_v(&t);
            for kind in [
                BannerKind::Info,
                BannerKind::Success,
                BannerKind::Warning,
                BannerKind::Danger,
            ] {
                let _banner = banner(kind, "Message", &t);
            }
            let _card = overlay_card(&t);
            let _menu = menu_card(&t);
            let _input = input_shell(false, &t);
            let _focused = input_shell(true, &t);
        }
    }

    #[test]
    fn button_labels_are_readable_on_their_fills() {
        for t in both() {
            let p = t.palette;
            assert_eq!(button_ink(ButtonVariant::Primary, &t), t.on_accent);
            assert_eq!(button_ink(ButtonVariant::Danger, &t), t.on_danger);
            assert!(p.on_accent.contrast_ratio(p.accent) >= 4.5);
            assert!(p.on_danger.contrast_ratio(p.danger) >= 4.5);
            assert!(p.ink.contrast_ratio(p.bg_raised) >= 4.5);
            assert!(p.ink.contrast_ratio(p.bg_hover) >= 4.5);
            assert!(p.ink_muted.contrast_ratio(p.bg_panel) >= 4.5);
        }
    }

    #[test]
    fn pill_tones_follow_the_semantic_colour() {
        for t in both() {
            assert_eq!(PillTone::from_color(t.success, &t), PillTone::Success);
            assert_eq!(PillTone::from_color(t.warning, &t), PillTone::Warning);
            assert_eq!(PillTone::from_color(t.danger, &t), PillTone::Danger);
            assert_eq!(PillTone::from_color(t.accent, &t), PillTone::Accent);
            assert_eq!(PillTone::from_color(t.ink_muted, &t), PillTone::Neutral);
        }
    }

    #[test]
    fn pill_and_banner_inks_meet_4_5_on_their_fills() {
        for t in both() {
            let p = t.palette;
            let pairs = [
                ("accent/accent-soft", p.accent, p.accent_soft),
                ("ink-muted/bg-raised", p.ink_muted, p.bg_raised),
                ("add-ink/add-bg", p.add_ink, p.add_bg),
                ("warning/warning-soft", p.warning, p.warning_soft),
                ("remove-ink/remove-bg", p.remove_ink, p.remove_bg),
                ("danger/remove-bg", p.danger, p.remove_bg),
            ];
            for (name, ink, fill) in pairs {
                let r = ink.contrast_ratio(fill);
                assert!(r >= 4.5, "{name} in {:?}: {r:.2}", t.theme_mode);
            }
        }
    }

    #[test]
    fn focus_ring_is_two_px_of_focus() {
        let t = ThemeTokens::light();
        let ring = focus_ring(&t);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].color, t.focus);
        assert_eq!(ring[0].spread_radius, px(2.0));
    }
}
