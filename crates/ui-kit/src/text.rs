//! Token text styles applied to GPUI elements.

use ::tokens::TextStyle;
use gpui::{Styled, px};

use crate::tokens::ThemeTokens;

pub trait TextStyleExt: Styled + Sized {
    /// Family, size, line height and weight of a token text style. Letter
    /// spacing is not applied: GPUI's text style has no tracking. Code
    /// styles turn font ligatures off so SQL shows `<>` and `!=` as typed
    /// (see [`ThemeTokens::font`]).
    fn text_style(self, style: &TextStyle, tokens: &ThemeTokens) -> Self {
        self.font(tokens.font(style))
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
    }
}

impl<T: Styled + Sized> TextStyleExt for T {}
