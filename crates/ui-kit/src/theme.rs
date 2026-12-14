//! The active theme as a GPUI global, and the font families it resolved at
//! start-up.

use ::tokens::{FontFamily, Palette, Theme};
use gpui::{App, Global, SharedString};

use crate::convert::resolve_family;
use crate::tokens::ThemeTokens;

/// The theme and the installed font families chosen for it.
#[derive(Clone, Debug)]
pub struct UiTheme {
    theme: Theme,
    sans: SharedString,
    mono: SharedString,
}

impl Global for UiTheme {}

impl UiTheme {
    /// A theme whose families are the first entry of each stack (the
    /// bundled Inter and JetBrains Mono), for code that runs without an
    /// `App`, such as headless tests.
    pub fn bundled(theme: Theme) -> Self {
        Self {
            theme,
            sans: SharedString::new_static(FontFamily::Sans.stack()[0]),
            mono: SharedString::new_static(FontFamily::Mono.stack()[0]),
        }
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    pub fn palette(&self) -> &'static Palette {
        self.theme.palette()
    }

    /// The installed family for a token font family.
    pub fn family(&self, family: FontFamily) -> SharedString {
        match family {
            FontFamily::Sans => self.sans.clone(),
            FontFamily::Mono => self.mono.clone(),
        }
    }

    /// The GPUI-ready token set for this theme and these families.
    pub fn tokens(&self) -> ThemeTokens {
        ThemeTokens::from_ui_theme(self)
    }
}

impl Default for UiTheme {
    fn default() -> Self {
        Self::bundled(Theme::default())
    }
}

/// Registers the bundled fonts and the theme global (dark, the default).
/// Call once at start-up, before the first window renders.
pub fn init(cx: &mut App) {
    // Bundled Inter and JetBrains Mono first, so the stacks find them.
    if let Err(error) = crate::fonts::register(cx) {
        eprintln!("ui-kit: could not register the bundled fonts: {error}");
    }
    let installed = cx.text_system().all_font_names();
    cx.set_global(UiTheme {
        theme: Theme::default(),
        sans: resolve_family(FontFamily::Sans.stack(), &installed),
        mono: resolve_family(FontFamily::Mono.stack(), &installed),
    });
}

/// Switches theme and repaints every window. Registers the global first if
/// [`init`] has not run.
pub fn set_theme(theme: Theme, cx: &mut App) {
    if cx.try_global::<UiTheme>().is_none() {
        cx.set_global(UiTheme::bundled(theme));
    } else {
        cx.global_mut::<UiTheme>().theme = theme;
    }
    cx.refresh_windows();
}

/// The other theme: dark to light and light to dark.
pub fn opposite(theme: Theme) -> Theme {
    match theme {
        Theme::Dark => Theme::Light,
        Theme::Light => Theme::Dark,
    }
}

/// Switches to the other theme (see [`set_theme`]) and returns it.
pub fn toggle_theme(cx: &mut App) -> Theme {
    let next = opposite(cx.ui_theme().theme());
    set_theme(next, cx);
    next
}

/// `cx.ui_theme()`, `cx.palette()` and `cx.theme_tokens()` in any render
/// function.
pub trait ThemeExt {
    /// The active theme. Falls back to the bundled dark theme when [`init`]
    /// has not run (tests, tools).
    fn ui_theme(&self) -> UiTheme;

    fn palette(&self) -> &'static Palette {
        self.ui_theme().palette()
    }

    fn theme_tokens(&self) -> ThemeTokens {
        ThemeTokens::from_ui_theme(&self.ui_theme())
    }
}

impl ThemeExt for App {
    fn ui_theme(&self) -> UiTheme {
        self.try_global::<UiTheme>().cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_theme_uses_the_first_family_of_each_stack() {
        let theme = UiTheme::default();
        assert_eq!(theme.theme(), Theme::Dark);
        assert_eq!(theme.family(FontFamily::Sans).as_ref(), "Inter");
        assert_eq!(theme.family(FontFamily::Mono).as_ref(), "JetBrains Mono");
        let light = UiTheme::bundled(Theme::Light);
        assert_eq!(light.palette(), &::tokens::LIGHT);
        assert_eq!(light.tokens().theme_mode, Theme::Light);
    }

    #[test]
    fn opposite_flips_between_the_two_themes() {
        for theme in Theme::ALL {
            assert_ne!(opposite(theme), theme);
            assert_eq!(opposite(opposite(theme)), theme);
        }
    }
}
