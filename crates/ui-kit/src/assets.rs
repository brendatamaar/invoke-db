//! Embedded static SVG brand icons served via GPUI's `AssetSource` with zero
//! runtime disk I/O (Simple Icons CC0 official brand marks).

use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Result, SharedString, Styled, Svg, px, svg};

const POSTGRESQL_SVG: &[u8] = include_bytes!("../assets/icons/postgresql.svg");
const MYSQL_SVG: &[u8] = include_bytes!("../assets/icons/mysql.svg");
const SQLITE_SVG: &[u8] = include_bytes!("../assets/icons/sqlite.svg");

/// Official monochrome brand icons embedded in `ui-kit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrandIcon {
    Postgres,
    MySql,
    Sqlite,
}

impl BrandIcon {
    pub const fn asset_path(self) -> &'static str {
        match self {
            BrandIcon::Postgres => "icons/postgresql.svg",
            BrandIcon::MySql => "icons/mysql.svg",
            BrandIcon::Sqlite => "icons/sqlite.svg",
        }
    }
}

/// Renders an embedded official brand SVG at `size` logical pixels in `color`.
pub fn brand_icon(icon: BrandIcon, size: f32, color: Hsla) -> Svg {
    svg()
        .path(icon.asset_path())
        .size(px(size))
        .flex_none()
        .text_color(color)
}

/// In-memory `gpui::AssetSource` serving all embedded `ui-kit` SVG assets.
#[derive(Debug, Default, Clone, Copy)]
pub struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let bytes = match path {
            "icons/postgresql.svg" => Some(Cow::Borrowed(POSTGRESQL_SVG)),
            "icons/mysql.svg" => Some(Cow::Borrowed(MYSQL_SVG)),
            "icons/sqlite.svg" => Some(Cow::Borrowed(SQLITE_SVG)),
            _ => None,
        };
        Ok(bytes)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let all = [
            "icons/postgresql.svg",
            "icons/mysql.svg",
            "icons/sqlite.svg",
        ];
        Ok(all
            .into_iter()
            .filter(|entry| path.is_empty() || entry.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_brand_svgs_load_and_are_valid_svg() {
        let assets = EmbeddedAssets;
        for icon in [BrandIcon::Postgres, BrandIcon::MySql, BrandIcon::Sqlite] {
            let bytes = assets
                .load(icon.asset_path())
                .expect("asset lookup succeeds")
                .expect("brand icon exists");
            let text = std::str::from_utf8(&bytes).expect("utf-8 svg");
            assert!(text.contains("<svg"), "{icon:?} missing <svg>");
            assert!(text.contains("<path"), "{icon:?} missing <path>");
        }
        assert!(assets.load("icons/nonexistent.svg").unwrap().is_none());
        assert_eq!(assets.list("icons/").unwrap().len(), 3);
    }
}
