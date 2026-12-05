use gpui::{Font, FontStyle, FontWeight, Hsla, SharedString, hsla};

use crate::virtual_tree::TreeNodeKind;

/// Linear-inspired dark design tokens derived from Invoke Git.
#[derive(Debug, Clone)]
pub struct ThemeTokens {
    pub bg_app: Hsla,
    pub bg_sidebar: Hsla,
    pub bg_surface: Hsla,
    pub bg_surface_elevated: Hsla,
    pub bg_hover: Hsla,
    pub bg_selected: Hsla,
    pub bg_input: Hsla,

    pub border_subtle: Hsla,
    pub border_default: Hsla,
    pub border_strong: Hsla,
    pub border_focus: Hsla,

    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub text_disabled: Hsla,

    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_muted: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub info: Hsla,

    pub badge_db: Hsla,
    pub badge_schema: Hsla,
    pub badge_table: Hsla,
    pub badge_view: Hsla,
    pub badge_function: Hsla,
    pub badge_column: Hsla,

    pub font_sans: SharedString,
    pub font_mono: SharedString,
    pub text_xs: f32,
    pub text_sm: f32,
    pub text_md: f32,
    pub text_lg: f32,

    pub row_height: f32,
    pub header_height: f32,
    pub sidebar_width: f32,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub spacing_xs: f32,
    pub spacing_sm: f32,
    pub spacing_md: f32,
    pub spacing_lg: f32,
}

impl ThemeTokens {
    /// Invoke Git-derived Linear dark palette with crisp 1px hairlines,
    /// stepped elevated surfaces, and subtle hover/selection contrast.
    pub fn dark() -> Self {
        Self {
            bg_app: hsla(226.0 / 360.0, 0.16, 0.075, 1.0),
            bg_sidebar: hsla(226.0 / 360.0, 0.15, 0.092, 1.0),
            bg_surface: hsla(226.0 / 360.0, 0.14, 0.115, 1.0),
            bg_surface_elevated: hsla(226.0 / 360.0, 0.14, 0.145, 1.0),
            bg_hover: hsla(226.0 / 360.0, 0.14, 0.168, 1.0),
            bg_selected: hsla(234.0 / 360.0, 0.42, 0.225, 1.0),
            bg_input: hsla(226.0 / 360.0, 0.18, 0.062, 1.0),

            border_subtle: hsla(226.0 / 360.0, 0.12, 0.155, 1.0),
            border_default: hsla(226.0 / 360.0, 0.12, 0.215, 1.0),
            border_strong: hsla(226.0 / 360.0, 0.14, 0.295, 1.0),
            border_focus: hsla(234.0 / 360.0, 0.76, 0.65, 1.0),

            text_primary: hsla(220.0 / 360.0, 0.18, 0.94, 1.0),
            text_secondary: hsla(220.0 / 360.0, 0.11, 0.73, 1.0),
            text_muted: hsla(220.0 / 360.0, 0.09, 0.53, 1.0),
            text_disabled: hsla(220.0 / 360.0, 0.07, 0.36, 1.0),

            accent: hsla(234.0 / 360.0, 0.76, 0.64, 1.0),
            accent_hover: hsla(234.0 / 360.0, 0.82, 0.71, 1.0),
            accent_muted: hsla(234.0 / 360.0, 0.42, 0.225, 1.0),
            success: hsla(152.0 / 360.0, 0.62, 0.50, 1.0),
            warning: hsla(38.0 / 360.0, 0.86, 0.58, 1.0),
            danger: hsla(0.0 / 360.0, 0.74, 0.60, 1.0),
            info: hsla(202.0 / 360.0, 0.80, 0.60, 1.0),

            badge_db: hsla(212.0 / 360.0, 0.76, 0.62, 1.0),
            badge_schema: hsla(268.0 / 360.0, 0.68, 0.68, 1.0),
            badge_table: hsla(152.0 / 360.0, 0.62, 0.54, 1.0),
            badge_view: hsla(188.0 / 360.0, 0.72, 0.56, 1.0),
            badge_function: hsla(38.0 / 360.0, 0.86, 0.60, 1.0),
            badge_column: hsla(220.0 / 360.0, 0.14, 0.62, 1.0),

            font_sans: SharedString::from("Segoe UI"),
            font_mono: SharedString::from("Cascadia Mono"),
            text_xs: 11.0,
            text_sm: 12.0,
            text_md: 13.0,
            text_lg: 15.0,

            row_height: 24.0,
            header_height: 36.0,
            sidebar_width: 280.0,
            radius_sm: 4.0,
            radius_md: 6.0,
            spacing_xs: 4.0,
            spacing_sm: 8.0,
            spacing_md: 12.0,
            spacing_lg: 16.0,
        }
    }

    /// Semantic badge color for a schema tree node kind.
    pub fn badge_color(&self, kind: TreeNodeKind) -> Hsla {
        match kind {
            TreeNodeKind::Connection => self.accent,
            TreeNodeKind::Database => self.badge_db,
            TreeNodeKind::Schema => self.badge_schema,
            TreeNodeKind::Folder => self.text_muted,
            TreeNodeKind::Table => self.badge_table,
            TreeNodeKind::View => self.badge_view,
            TreeNodeKind::MaterializedView => self.info,
            TreeNodeKind::Function => self.badge_function,
            TreeNodeKind::Procedure => self.warning,
            TreeNodeKind::Column => self.badge_column,
        }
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

    /// Primary UI sans-serif font.
    pub fn sans_font(&self) -> Font {
        Font {
            family: self.font_sans.clone(),
            features: Default::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        }
    }

    /// Monospace font for SQL identifiers, counts, badges, and column types.
    pub fn mono_font(&self) -> Font {
        Font {
            family: self.font_mono.clone(),
            features: Default::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        }
    }

    /// Subtle track color for custom virtualized scrollbars.
    pub fn scrollbar_track(&self) -> Hsla {
        hsla(self.bg_sidebar.h, self.bg_sidebar.s, self.bg_sidebar.l, 0.7)
    }

    /// Thumb color for custom virtualized scrollbars.
    pub fn scrollbar_thumb(&self) -> Hsla {
        hsla(
            self.border_strong.h,
            self.border_strong.s,
            (self.border_strong.l + 0.04).min(1.0),
            0.85,
        )
    }
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

pub fn theme() -> ThemeTokens {
    ThemeTokens::dark()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_tokens_have_ordered_surface_and_text_contrast() {
        let t = ThemeTokens::dark();
        assert!(t.bg_input.l < t.bg_app.l);
        assert!(t.bg_app.l < t.bg_sidebar.l);
        assert!(t.bg_sidebar.l < t.bg_surface.l);
        assert!(t.bg_surface.l < t.bg_surface_elevated.l);
        assert!(t.bg_surface_elevated.l < t.bg_hover.l);

        assert!(t.border_subtle.l < t.border_default.l);
        assert!(t.border_default.l < t.border_strong.l);

        assert!(t.text_disabled.l < t.text_muted.l);
        assert!(t.text_muted.l < t.text_secondary.l);
        assert!(t.text_secondary.l < t.text_primary.l);

        assert!(t.row_height >= 20.0);
        assert!(t.header_height >= t.row_height);
        assert!(t.text_xs < t.text_sm && t.text_sm < t.text_md && t.text_md < t.text_lg);
        assert!(t.spacing_xs < t.spacing_sm && t.spacing_sm < t.spacing_md && t.spacing_md < t.spacing_lg);
    }

    #[test]
    fn fonts_and_scrollbar_helpers_are_consistent() {
        let t = theme();
        let sans = t.sans_font();
        let mono = t.mono_font();
        assert_eq!(sans.family, t.font_sans);
        assert_eq!(mono.family, t.font_mono);
        assert_eq!(sans.weight, FontWeight::NORMAL);
        assert_eq!(mono.weight, FontWeight::NORMAL);

        let track = t.scrollbar_track();
        let thumb = t.scrollbar_thumb();
        assert!(thumb.l > track.l);
        assert!(thumb.a > 0.0 && thumb.a <= 1.0);
        assert!(track.a > 0.0 && track.a <= 1.0);
    }

    #[test]
    fn all_tree_node_kinds_map_to_distinct_labels_and_visible_colors() {
        let t = ThemeTokens::dark();
        let all_kinds = [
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

        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::Database), "DB");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::Schema), "S");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::Table), "T");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::View), "V");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::MaterializedView), "MV");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::Function), "fn");
        assert_eq!(ThemeTokens::badge_label(TreeNodeKind::Column), "C");

        for kind in all_kinds {
            let label = ThemeTokens::badge_label(kind);
            assert!(!label.is_empty());
            assert!(label.len() <= 3, "badge label {label:?} should stay compact");
            let color = t.badge_color(kind);
            assert!(color.a > 0.5);
            assert!(color.l > t.bg_sidebar.l + 0.25);
        }
    }
}
