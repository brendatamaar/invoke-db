//! GPUI-ready design tokens for Invoke DB, built on the Invoke Git design
//! system in the `tokens` crate (`docs/design/tokens.json`).
//!
//! Every colour, size and text style here is read from `::tokens`; nothing
//! is a hand-picked literal. The palette-named fields (`bg_panel`, `ink`,
//! `line_control`, ...) follow `tokens.json` exactly. The older semantic
//! names (`bg_surface`, `text_primary`, `border_subtle`, ...) are kept as
//! aliases of palette tokens so existing views keep compiling while they
//! move to the palette names.

use ::tokens::{FontFamily, Palette, Rgba, TextStyle, Theme};
use gpui::{BoxShadow, Font, FontFeatures, FontStyle, Hsla, SharedString};

use crate::convert::{font_weight, hsla, hsla_alpha, shadows};
use crate::theme::UiTheme;
use crate::virtual_tree::TreeNodeKind;

/// Opacity of the primary/danger fill on hover, matching Invoke Git's
/// buttons (`opacity(0.9)` on hover).
const HOVER_FILL_ALPHA: f32 = 0.9;

/// Opacity of the modal scrim (the `shadow-overlay` colour) behind a
/// dialog: dims the window without hiding it. Light windows need less.
const SCRIM_ALPHA_DARK: f32 = 0.55;
const SCRIM_ALPHA_LIGHT: f32 = 0.3;

/// The Invoke Git design tokens as GPUI values, for one theme.
#[derive(Debug, Clone)]
pub struct ThemeTokens {
    /// Which palette these tokens were built from.
    pub theme_mode: Theme,
    /// The raw token palette, for code that needs `tokens::Rgba`.
    pub palette: &'static Palette,

    // ---- Palette surfaces -------------------------------------------------
    pub bg_app: Hsla,
    pub bg_panel: Hsla,
    pub bg_raised: Hsla,
    pub bg_hover: Hsla,
    pub line: Hsla,
    pub line_control: Hsla,
    pub ink: Hsla,
    pub ink_muted: Hsla,
    pub ink_faint: Hsla,
    pub focus: Hsla,

    // ---- Palette accent and states ---------------------------------------
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub on_accent: Hsla,
    pub add_bg: Hsla,
    pub add_bg_strong: Hsla,
    pub add_ink: Hsla,
    pub remove_bg: Hsla,
    pub remove_bg_strong: Hsla,
    pub remove_ink: Hsla,
    pub warning: Hsla,
    pub warning_soft: Hsla,
    pub danger: Hsla,
    pub on_danger: Hsla,
    /// `lane-1` to `lane-8`.
    pub lanes: [Hsla; 8],

    // ---- Legacy semantic aliases (all map to palette tokens) -------------
    /// `bg-panel`.
    pub bg_sidebar: Hsla,
    /// `bg-panel`.
    pub bg_surface: Hsla,
    /// `bg-raised`.
    pub bg_surface_elevated: Hsla,
    /// `bg-raised` (the selected row).
    pub bg_selected: Hsla,
    /// `bg-app`: inputs sit recessed below the panel they are on.
    pub bg_input: Hsla,
    /// `line`.
    pub border_subtle: Hsla,
    /// `line`.
    pub border_default: Hsla,
    /// `line-control`.
    pub border_strong: Hsla,
    /// `focus`.
    pub border_focus: Hsla,
    /// `ink`.
    pub text_primary: Hsla,
    /// `ink-muted`.
    pub text_secondary: Hsla,
    /// `ink-faint`.
    pub text_muted: Hsla,
    /// `line-control`: decorative only, never the sole carrier of meaning.
    pub text_disabled: Hsla,
    /// `accent` at the hover opacity Invoke Git uses for filled buttons.
    pub accent_hover: Hsla,
    /// `accent-soft`.
    pub accent_muted: Hsla,
    /// `add-ink`.
    pub success: Hsla,
    /// `lane-7` (blue).
    pub info: Hsla,
    pub badge_db: Hsla,
    pub badge_schema: Hsla,
    pub badge_table: Hsla,
    pub badge_view: Hsla,
    pub badge_function: Hsla,
    pub badge_column: Hsla,

    // ---- Shadow -----------------------------------------------------------
    /// `shadow-overlay`: menus, popovers and dialogs only.
    pub shadow_overlay: Vec<BoxShadow>,
    /// The translucent backdrop behind a modal dialog: the `shadow-overlay`
    /// colour at the scrim opacity. Never an opaque surface.
    pub scrim: Hsla,

    // ---- Type -------------------------------------------------------------
    pub font_sans: SharedString,
    pub font_mono: SharedString,
    /// `label` (11px).
    pub text_xs: f32,
    /// `small` (12px).
    pub text_sm: f32,
    /// `body` (13px).
    pub text_md: f32,
    /// `title` (15px).
    pub text_lg: f32,
    /// `display` (24px).
    pub text_xl: f32,

    // ---- Sizes ------------------------------------------------------------
    /// `row-list` (28px): tree, list and menu rows.
    pub row_height: f32,
    /// `row-list` (28px): buttons, inputs and pickers.
    pub control_height: f32,
    /// `row-diff` + `space-1` (24px): compact buttons inside rows.
    pub control_height_compact: f32,
    /// `toolbar` (40px): panel headers and toolbars.
    pub header_height: f32,
    /// `toolbar` (40px).
    pub toolbar_height: f32,
    /// `sidebar` (240px).
    pub sidebar_width: f32,
    /// `dialog` (520px).
    pub dialog_width: f32,
    /// `row-diff` (20px): one code line.
    pub code_line_height: f32,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub radius_lg: f32,
    /// `space-1` (4px).
    pub spacing_xs: f32,
    /// `space-2` (8px).
    pub spacing_sm: f32,
    /// `space-3` (12px).
    pub spacing_md: f32,
    /// `space-4` (16px).
    pub spacing_lg: f32,
    /// `space-6` (24px).
    pub spacing_xl: f32,
    /// `space-8` (32px).
    pub spacing_2xl: f32,
}

impl ThemeTokens {
    /// The dark theme (the default), with the bundled font families.
    pub fn dark() -> Self {
        Self::from_theme(Theme::Dark)
    }

    /// The light theme, with the bundled font families.
    pub fn light() -> Self {
        Self::from_theme(Theme::Light)
    }

    /// `theme` with the bundled font families (Inter, JetBrains Mono). Use
    /// [`ThemeTokens::from_ui_theme`] inside the app, where the families
    /// were resolved against the installed fonts.
    pub fn from_theme(theme: Theme) -> Self {
        Self::from_ui_theme(&UiTheme::bundled(theme))
    }

    /// The tokens for the active theme global and its resolved families.
    pub fn from_ui_theme(ui: &UiTheme) -> Self {
        let theme = ui.theme();
        let p = theme.palette();
        let c = hsla;
        Self {
            theme_mode: theme,
            palette: p,

            bg_app: c(p.bg_app),
            bg_panel: c(p.bg_panel),
            bg_raised: c(p.bg_raised),
            bg_hover: c(p.bg_hover),
            line: c(p.line),
            line_control: c(p.line_control),
            ink: c(p.ink),
            ink_muted: c(p.ink_muted),
            ink_faint: c(p.ink_faint),
            focus: c(p.focus),

            accent: c(p.accent),
            accent_soft: c(p.accent_soft),
            on_accent: c(p.on_accent),
            add_bg: c(p.add_bg),
            add_bg_strong: c(p.add_bg_strong),
            add_ink: c(p.add_ink),
            remove_bg: c(p.remove_bg),
            remove_bg_strong: c(p.remove_bg_strong),
            remove_ink: c(p.remove_ink),
            warning: c(p.warning),
            warning_soft: c(p.warning_soft),
            danger: c(p.danger),
            on_danger: c(p.on_danger),
            lanes: std::array::from_fn(|i| c(p.lane(i))),

            bg_sidebar: c(p.bg_panel),
            bg_surface: c(p.bg_panel),
            bg_surface_elevated: c(p.bg_raised),
            bg_selected: c(p.bg_raised),
            bg_input: c(p.bg_app),
            border_subtle: c(p.line),
            border_default: c(p.line),
            border_strong: c(p.line_control),
            border_focus: c(p.focus),
            text_primary: c(p.ink),
            text_secondary: c(p.ink_muted),
            text_muted: c(p.ink_faint),
            text_disabled: c(p.line_control),
            accent_hover: hsla_alpha(p.accent, HOVER_FILL_ALPHA),
            accent_muted: c(p.accent_soft),
            success: c(p.add_ink),
            info: c(p.lane_7),
            badge_db: c(badge_rgba(p, TreeNodeKind::Database)),
            badge_schema: c(badge_rgba(p, TreeNodeKind::Schema)),
            badge_table: c(badge_rgba(p, TreeNodeKind::Table)),
            badge_view: c(badge_rgba(p, TreeNodeKind::View)),
            badge_function: c(badge_rgba(p, TreeNodeKind::Function)),
            badge_column: c(badge_rgba(p, TreeNodeKind::Column)),

            shadow_overlay: shadows(p.shadow_overlay),
            scrim: scrim(p, theme),

            font_sans: ui.family(FontFamily::Sans),
            font_mono: ui.family(FontFamily::Mono),
            text_xs: ::tokens::TEXT_LABEL.font_size,
            text_sm: ::tokens::TEXT_SMALL.font_size,
            text_md: ::tokens::TEXT_BODY.font_size,
            text_lg: ::tokens::TEXT_TITLE.font_size,
            text_xl: ::tokens::TEXT_DISPLAY.font_size,

            row_height: ::tokens::ROW_LIST,
            control_height: ::tokens::ROW_LIST,
            control_height_compact: ::tokens::ROW_DIFF + ::tokens::SPACE_1,
            header_height: ::tokens::TOOLBAR,
            toolbar_height: ::tokens::TOOLBAR,
            sidebar_width: ::tokens::SIDEBAR,
            dialog_width: ::tokens::DIALOG,
            code_line_height: ::tokens::ROW_DIFF,
            radius_sm: ::tokens::RADIUS_SM,
            radius_md: ::tokens::RADIUS_MD,
            radius_lg: ::tokens::RADIUS_LG,
            spacing_xs: ::tokens::SPACE_1,
            spacing_sm: ::tokens::SPACE_2,
            spacing_md: ::tokens::SPACE_3,
            spacing_lg: ::tokens::SPACE_4,
            spacing_xl: ::tokens::SPACE_6,
            spacing_2xl: ::tokens::SPACE_8,
        }
    }

    /// Whether these are the light-theme tokens.
    pub fn is_light(&self) -> bool {
        self.theme_mode == Theme::Light
    }

    /// Graph-style lane colour for the `index`th series (0-based), rotating
    /// through `lane-1` to `lane-8`. Used for ER relationship lines and
    /// object badges.
    pub fn lane(&self, index: usize) -> Hsla {
        self.lanes[index % self.lanes.len()]
    }

    /// Semantic badge colour for a schema tree node kind. Every kind maps to
    /// a lane or ink token, which meet 3:1 on `bg-panel`, `bg-raised` and
    /// `bg-hover` in both themes.
    pub fn badge_color(&self, kind: TreeNodeKind) -> Hsla {
        hsla(badge_rgba(self.palette, kind))
    }

    /// A token colour at reduced opacity, for translucent overlays only.
    pub fn alpha(&self, color: Rgba, alpha: f32) -> Hsla {
        hsla_alpha(color, alpha)
    }

    /// Compact kind label displayed inside object badges.
    pub fn badge_label(kind: TreeNodeKind) -> &'static str {
        match kind {
            TreeNodeKind::Connection => "CN",
            TreeNodeKind::Database => "DB",
            TreeNodeKind::Schema => "S",
            TreeNodeKind::Folder => "DIR",
            TreeNodeKind::Table => "T",
            TreeNodeKind::View => "V",
            TreeNodeKind::MaterializedView => "MV",
            TreeNodeKind::Function => "fn",
            TreeNodeKind::Procedure => "pr",
            TreeNodeKind::Column => "C",
        }
    }

    /// The resolved family for a token font family.
    pub fn family(&self, family: FontFamily) -> SharedString {
        match family {
            FontFamily::Sans => self.font_sans.clone(),
            FontFamily::Mono => self.font_mono.clone(),
        }
    }

    /// The GPUI font for a token text style: family, weight, and ligatures
    /// off for code (SQL must show `<>`, `!=` and `->` as typed).
    pub fn font(&self, style: &TextStyle) -> Font {
        Font {
            family: self.family(style.family),
            features: match style.family {
                FontFamily::Mono => FontFeatures::disable_ligatures(),
                FontFamily::Sans => FontFeatures::default(),
            },
            fallbacks: None,
            weight: font_weight(style.font_weight),
            style: FontStyle::Normal,
        }
    }

    /// Primary UI sans-serif font (`body`).
    pub fn sans_font(&self) -> Font {
        self.font(&::tokens::TEXT_BODY)
    }

    /// Monospace font for SQL, identifiers, counts and column types (`code`).
    pub fn mono_font(&self) -> Font {
        self.font(&::tokens::TEXT_CODE)
    }

    /// Scrollbar track: the panel surface it sits on.
    pub fn scrollbar_track(&self) -> Hsla {
        self.bg_panel
    }

    /// Scrollbar thumb at rest (`line-control`, 3:1 on the panel).
    pub fn scrollbar_thumb(&self) -> Hsla {
        self.line_control
    }

    /// Scrollbar thumb while hovered or dragged (`ink-faint`).
    pub fn scrollbar_thumb_active(&self) -> Hsla {
        self.ink_faint
    }
}

/// The modal scrim: the (dark) `shadow-overlay` colour at the scrim opacity.
fn scrim(p: &Palette, theme: Theme) -> Hsla {
    let base = p
        .shadow_overlay
        .layers
        .first()
        .map(|layer| layer.color)
        .unwrap_or(p.bg_app);
    let alpha = match theme {
        Theme::Dark => SCRIM_ALPHA_DARK,
        Theme::Light => SCRIM_ALPHA_LIGHT,
    };
    hsla_alpha(base, alpha)
}

/// The palette colour of a schema-tree badge.
fn badge_rgba(p: &Palette, kind: TreeNodeKind) -> Rgba {
    match kind {
        TreeNodeKind::Connection => p.accent,
        TreeNodeKind::Database => p.lane_7,
        TreeNodeKind::Schema => p.lane_8,
        TreeNodeKind::Folder => p.ink_faint,
        // Tables and views share their lanes with the SQL editor's
        // highlight colours (`editor::highlight::highlight_rgba`).
        TreeNodeKind::Table => p.lane_2,
        TreeNodeKind::View => p.lane_6,
        TreeNodeKind::MaterializedView => p.lane_5,
        TreeNodeKind::Function => p.lane_3,
        TreeNodeKind::Procedure => p.lane_4,
        TreeNodeKind::Column => p.ink_muted,
    }
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

/// The default (dark) tokens with the bundled font families. Views with an
/// `App` should prefer `cx.theme_tokens()` (see [`crate::theme::ThemeExt`]),
/// which follows the active theme.
pub fn theme() -> ThemeTokens {
    ThemeTokens::dark()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_KINDS: [TreeNodeKind; 10] = [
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
    ];

    fn both() -> [ThemeTokens; 2] {
        [ThemeTokens::dark(), ThemeTokens::light()]
    }

    #[test]
    fn every_colour_field_comes_from_the_palette() {
        for t in both() {
            let p = t.palette;
            assert_eq!(t.bg_app, hsla(p.bg_app));
            assert_eq!(t.bg_panel, hsla(p.bg_panel));
            assert_eq!(t.bg_surface, hsla(p.bg_panel));
            assert_eq!(t.bg_surface_elevated, hsla(p.bg_raised));
            assert_eq!(t.bg_selected, hsla(p.bg_raised));
            assert_eq!(t.border_subtle, hsla(p.line));
            assert_eq!(t.border_strong, hsla(p.line_control));
            assert_eq!(t.border_focus, hsla(p.accent));
            assert_eq!(t.text_primary, hsla(p.ink));
            assert_eq!(t.text_secondary, hsla(p.ink_muted));
            assert_eq!(t.text_muted, hsla(p.ink_faint));
            assert_eq!(t.on_accent, hsla(p.on_accent));
            assert_eq!(t.on_danger, hsla(p.on_danger));
            assert_eq!(t.success, hsla(p.add_ink));
            for i in 0..16 {
                assert_eq!(t.lane(i), hsla(p.lane(i)));
            }
            assert_eq!(t.shadow_overlay.len(), p.shadow_overlay.layers.len());
        }
    }

    #[test]
    fn dark_and_light_differ_and_follow_the_theme_mode() {
        let (d, l) = (ThemeTokens::dark(), ThemeTokens::light());
        assert_eq!(d.theme_mode, Theme::Dark);
        assert_eq!(l.theme_mode, Theme::Light);
        assert!(!d.is_light() && l.is_light());
        assert_ne!(d.bg_app, l.bg_app);
        assert_ne!(d.ink, l.ink);
        assert_eq!(ThemeTokens::default().theme_mode, Theme::Dark);
        assert_eq!(theme().theme_mode, Theme::Dark);
    }

    #[test]
    fn surfaces_step_away_from_the_app_background_in_both_themes() {
        // Dark surfaces get lighter as they rise; light ones get darker
        // (bg-panel is the white sheet on a grey window).
        let d = Theme::Dark.palette();
        let lum = |c: Rgba| c.relative_luminance();
        assert!(lum(d.bg_app) < lum(d.bg_panel));
        assert!(lum(d.bg_panel) < lum(d.bg_raised));
        assert!(lum(d.bg_raised) < lum(d.bg_hover));
        let l = Theme::Light.palette();
        assert!(lum(l.bg_panel) > lum(l.bg_raised));
        assert!(lum(l.bg_raised) > lum(l.bg_hover));
        for t in both() {
            let p = t.palette;
            // ink > ink-muted > ink-faint in contrast against the panel.
            let on = |c: Rgba| c.contrast_ratio(p.bg_panel);
            assert!(on(p.ink) > on(p.ink_muted));
            assert!(on(p.ink_muted) >= on(p.ink_faint));
        }
    }

    #[test]
    fn text_tokens_meet_wcag_aa_on_their_surfaces() {
        for t in both() {
            let p = t.palette;
            for bg in [p.bg_app, p.bg_panel, p.bg_raised, p.bg_hover] {
                for ink in [p.ink, p.ink_muted] {
                    assert!(ink.contrast_ratio(bg) >= 4.5, "{:?}", t.theme_mode);
                }
            }
            assert!(p.ink_faint.contrast_ratio(p.bg_panel) >= 4.5);
            assert!(p.on_accent.contrast_ratio(p.accent) >= 4.5);
            assert!(p.on_danger.contrast_ratio(p.danger) >= 4.5);
            for edit_bg in [p.add_bg, p.remove_bg, p.warning_soft] {
                assert!(p.ink.contrast_ratio(edit_bg) >= 4.5);
            }
            // Control borders and the scrollbar thumb: 3:1 non-text contrast.
            assert!(p.line_control.contrast_ratio(p.bg_panel) >= 3.0);
            assert!(p.focus.contrast_ratio(p.bg_panel) >= 3.0);
        }
    }

    #[test]
    fn sizes_and_type_come_from_the_tokens() {
        let t = ThemeTokens::dark();
        assert_eq!(t.row_height, 28.0);
        assert_eq!(t.control_height, 28.0);
        assert_eq!(t.control_height_compact, 24.0);
        assert_eq!(t.toolbar_height, 40.0);
        assert_eq!(t.header_height, t.toolbar_height);
        assert_eq!(t.sidebar_width, 240.0);
        assert_eq!(t.dialog_width, 520.0);
        assert_eq!(t.code_line_height, ::tokens::TEXT_CODE.line_height);
        assert_eq!((t.radius_sm, t.radius_md, t.radius_lg), (4.0, 6.0, 10.0));
        assert!(t.header_height >= t.row_height);
        assert!(t.text_xs < t.text_sm && t.text_sm < t.text_md && t.text_md < t.text_lg);
        assert!(t.text_lg < t.text_xl);
        let spacing = [
            t.spacing_xs,
            t.spacing_sm,
            t.spacing_md,
            t.spacing_lg,
            t.spacing_xl,
            t.spacing_2xl,
        ];
        assert!(spacing.windows(2).all(|w| w[0] < w[1]));
        assert!(spacing.iter().all(|s| s % 4.0 == 0.0));
    }

    #[test]
    fn fonts_follow_the_text_styles() {
        let t = theme();
        let sans = t.sans_font();
        let mono = t.mono_font();
        assert_eq!(sans.family.as_ref(), "Inter");
        assert_eq!(mono.family.as_ref(), "JetBrains Mono");
        assert_eq!(sans.weight, gpui::FontWeight::NORMAL);
        assert_eq!(
            t.font(&::tokens::TEXT_BODY_MEDIUM).weight,
            gpui::FontWeight::MEDIUM
        );
        assert_eq!(
            t.font(&::tokens::TEXT_TITLE).weight,
            gpui::FontWeight::SEMIBOLD
        );
        assert_eq!(mono.features, FontFeatures::disable_ligatures());
    }

    #[test]
    fn scrollbar_thumb_stands_out_from_its_track() {
        for t in both() {
            let p = t.palette;
            assert_eq!(t.scrollbar_track(), hsla(p.bg_panel));
            assert_eq!(t.scrollbar_thumb(), hsla(p.line_control));
            assert!(p.line_control.contrast_ratio(p.bg_panel) >= 3.0);
            assert!(
                p.ink_faint.contrast_ratio(p.bg_panel) > p.line_control.contrast_ratio(p.bg_panel)
            );
        }
    }

    #[test]
    fn badges_have_distinct_labels_and_3_to_1_colours_in_both_themes() {
        let labels: Vec<&str> = ALL_KINDS
            .iter()
            .map(|k| ThemeTokens::badge_label(*k))
            .collect();
        for (i, label) in labels.iter().enumerate() {
            assert!(!label.is_empty() && label.len() <= 3, "{label:?}");
            assert!(
                !labels[i + 1..].contains(label),
                "duplicate badge label {label}"
            );
        }
        for t in both() {
            let p = t.palette;
            for kind in ALL_KINDS {
                let color = badge_rgba(p, kind);
                assert_eq!(t.badge_color(kind), hsla(color));
                for (name, bg) in [
                    ("panel", p.bg_panel),
                    ("raised", p.bg_raised),
                    ("hover", p.bg_hover),
                ] {
                    let r = color.contrast_ratio(bg);
                    assert!(
                        r >= 3.0,
                        "{kind:?} on bg-{name} in {:?}: {r:.2}",
                        t.theme_mode
                    );
                }
            }
            // Object kinds that carry a lane colour are all different.
            let lanes: Vec<Rgba> = ALL_KINDS
                .iter()
                .filter(|k| !matches!(k, TreeNodeKind::Folder | TreeNodeKind::Column))
                .map(|k| badge_rgba(p, *k))
                .collect();
            for (i, c) in lanes.iter().enumerate() {
                assert!(!lanes[i + 1..].contains(c), "duplicate badge colour");
            }
        }
    }

    #[test]
    fn scrim_is_a_translucent_shadow_colour_lighter_in_light_theme() {
        let (d, l) = (ThemeTokens::dark(), ThemeTokens::light());
        assert!(d.scrim.a > 0.0 && d.scrim.a < 1.0);
        assert!(l.scrim.a > 0.0 && l.scrim.a < d.scrim.a);
        let shade = hsla(d.palette.shadow_overlay.layers[0].color);
        assert!((d.scrim.l - shade.l).abs() < 1e-6);
    }

    #[test]
    fn accent_hover_is_the_accent_at_hover_opacity() {
        for t in both() {
            assert_eq!(
                t.accent_hover,
                hsla_alpha(t.palette.accent, HOVER_FILL_ALPHA)
            );
            assert!((t.accent_hover.h - t.accent.h).abs() < 1e-6);
        }
    }
}
