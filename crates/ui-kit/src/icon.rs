//! Minimal 16px monochrome outline vector icon set with a 1.5px stroke,
//! following the Invoke Git iconography rules (`docs/design/README.md`,
//! "Iconography"): one outline set, `ink-muted` at rest, `ink` on hover,
//! `accent` when active. No fills, no multicolour icons.
//!
//! Icons are defined as normalized `[0.0, 1.0]` stroke polylines and drawn
//! with GPUI's `PathBuilder::stroke`, so there are zero external asset
//! dependencies and every icon inherits any token colour cleanly.

use gpui::{
    App, Bounds, Hsla, IntoElement, PathBuilder, Pixels, RenderOnce, Styled, Window, canvas, point,
    px,
};

use crate::tokens::ThemeTokens;

/// Default outline icon size (16px, `space-4`).
pub const ICON_SIZE: f32 = ::tokens::SPACE_4;
/// Compact outline icon size (14px) for dense toolbars, tabs, and rows.
pub const ICON_SIZE_SM: f32 = 14.0;
/// Outline stroke width in logical pixels.
pub const ICON_STROKE: f32 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconName {
    Database,
    Play,
    PlayAll,
    Stop,
    Plus,
    Close,
    Search,
    History,
    Backup,
    Monitor,
    Diff,
    Diagram,
    Code,
    Format,
    FolderOpen,
    Save,
    Export,
    Explain,
    Edit,
    Trash,
    Plug,
    Unplug,
    Eye,
    Undo,
    Check,
    Table,
    Terminal,
    ChevronRight,
    ChevronDown,
    More,
    Sidebar,
    Layers,
    Folder,
    Function,
    Refresh,
    Copy,
    Filter,
    Import,
    /// Light theme (shown on the "switch to light" control).
    Sun,
    /// Dark theme (shown on the "switch to dark" control).
    Moon,
}

impl IconName {
    #[cfg(test)]
    pub const ALL: [IconName; 40] = [
        IconName::Database,
        IconName::Play,
        IconName::PlayAll,
        IconName::Stop,
        IconName::Plus,
        IconName::Close,
        IconName::Search,
        IconName::History,
        IconName::Backup,
        IconName::Monitor,
        IconName::Diff,
        IconName::Diagram,
        IconName::Code,
        IconName::Format,
        IconName::FolderOpen,
        IconName::Save,
        IconName::Export,
        IconName::Explain,
        IconName::Edit,
        IconName::Trash,
        IconName::Plug,
        IconName::Unplug,
        IconName::Eye,
        IconName::Undo,
        IconName::Check,
        IconName::Table,
        IconName::Terminal,
        IconName::ChevronRight,
        IconName::ChevronDown,
        IconName::More,
        IconName::Sidebar,
        IconName::Layers,
        IconName::Folder,
        IconName::Function,
        IconName::Refresh,
        IconName::Copy,
        IconName::Filter,
        IconName::Import,
        IconName::Sun,
        IconName::Moon,
    ];
}

/// Normalized `[0.0, 1.0]` stroke polylines for `name`.
pub fn icon_polylines(name: IconName) -> &'static [&'static [(f32, f32)]] {
    match name {
        // Cylinder database icon
        IconName::Database => &[
            &[
                (0.20, 0.24),
                (0.32, 0.15),
                (0.68, 0.15),
                (0.80, 0.24),
                (0.68, 0.33),
                (0.32, 0.33),
                (0.20, 0.24),
            ],
            &[
                (0.20, 0.24),
                (0.20, 0.76),
                (0.32, 0.85),
                (0.68, 0.85),
                (0.80, 0.76),
                (0.80, 0.24),
            ],
            &[(0.20, 0.50), (0.32, 0.59), (0.68, 0.59), (0.80, 0.50)],
        ],
        // Play triangle
        IconName::Play => &[&[(0.28, 0.18), (0.80, 0.50), (0.28, 0.82), (0.28, 0.18)]],
        // Double play (Run All)
        IconName::PlayAll => &[
            &[(0.16, 0.22), (0.52, 0.50), (0.16, 0.78), (0.16, 0.22)],
            &[(0.52, 0.22), (0.88, 0.50), (0.52, 0.78)],
        ],
        // Stop square
        IconName::Stop => &[&[
            (0.22, 0.22),
            (0.78, 0.22),
            (0.78, 0.78),
            (0.22, 0.78),
            (0.22, 0.22),
        ]],
        // Plus sign
        IconName::Plus => &[&[(0.50, 0.18), (0.50, 0.82)], &[(0.18, 0.50), (0.82, 0.50)]],
        // Close X
        IconName::Close => &[&[(0.24, 0.24), (0.76, 0.76)], &[(0.76, 0.24), (0.24, 0.76)]],
        // Magnifying glass
        IconName::Search => &[
            &[
                (0.44, 0.16),
                (0.62, 0.22),
                (0.68, 0.42),
                (0.62, 0.62),
                (0.44, 0.68),
                (0.24, 0.62),
                (0.18, 0.42),
                (0.24, 0.22),
                (0.44, 0.16),
            ],
            &[(0.62, 0.62), (0.85, 0.85)],
        ],
        // Clock / History
        IconName::History => &[
            &[
                (0.20, 0.34),
                (0.32, 0.18),
                (0.56, 0.14),
                (0.78, 0.26),
                (0.86, 0.50),
                (0.78, 0.74),
                (0.56, 0.86),
                (0.32, 0.82),
                (0.18, 0.66),
            ],
            &[(0.14, 0.20), (0.20, 0.36), (0.36, 0.32)],
            &[(0.50, 0.30), (0.50, 0.52), (0.66, 0.60)],
        ],
        // Archive / Backup box
        IconName::Backup => &[
            &[
                (0.14, 0.20),
                (0.86, 0.20),
                (0.86, 0.38),
                (0.14, 0.38),
                (0.14, 0.20),
            ],
            &[(0.20, 0.38), (0.20, 0.82), (0.80, 0.82), (0.80, 0.38)],
            &[(0.40, 0.56), (0.60, 0.56)],
        ],
        // Pulse / Monitor
        IconName::Monitor => &[&[
            (0.10, 0.52),
            (0.28, 0.52),
            (0.40, 0.20),
            (0.58, 0.80),
            (0.70, 0.52),
            (0.90, 0.52),
        ]],
        // Split / Schema Diff
        IconName::Diff => &[
            &[
                (0.14, 0.18),
                (0.86, 0.18),
                (0.86, 0.82),
                (0.14, 0.82),
                (0.14, 0.18),
            ],
            &[(0.50, 0.18), (0.50, 0.82)],
            &[(0.24, 0.42), (0.40, 0.42)],
            &[(0.60, 0.58), (0.76, 0.58)],
        ],
        // Connected nodes / ER Diagram
        IconName::Diagram => &[
            &[
                (0.12, 0.16),
                (0.44, 0.16),
                (0.44, 0.44),
                (0.12, 0.44),
                (0.12, 0.16),
            ],
            &[
                (0.56, 0.56),
                (0.88, 0.56),
                (0.88, 0.84),
                (0.56, 0.84),
                (0.56, 0.56),
            ],
            &[(0.44, 0.30), (0.72, 0.30), (0.72, 0.56)],
        ],
        // Code brackets < >
        IconName::Code => &[
            &[(0.36, 0.24), (0.14, 0.50), (0.36, 0.76)],
            &[(0.64, 0.24), (0.86, 0.50), (0.64, 0.76)],
        ],
        // Format / Align lines
        IconName::Format => &[
            &[(0.16, 0.24), (0.84, 0.24)],
            &[(0.28, 0.50), (0.84, 0.50)],
            &[(0.28, 0.76), (0.68, 0.76)],
        ],
        // Open folder
        IconName::FolderOpen => &[&[
            (0.14, 0.24),
            (0.40, 0.24),
            (0.48, 0.34),
            (0.86, 0.34),
            (0.86, 0.78),
            (0.14, 0.78),
            (0.14, 0.24),
        ]],
        // Floppy / Save
        IconName::Save => &[
            &[
                (0.18, 0.16),
                (0.70, 0.16),
                (0.84, 0.30),
                (0.84, 0.84),
                (0.18, 0.84),
                (0.18, 0.16),
            ],
            &[(0.32, 0.16), (0.32, 0.40), (0.64, 0.40), (0.64, 0.16)],
            &[(0.30, 0.84), (0.30, 0.58), (0.70, 0.58), (0.70, 0.84)],
        ],
        // Export arrow out of tray
        IconName::Export => &[
            &[(0.50, 0.62), (0.50, 0.16)],
            &[(0.30, 0.36), (0.50, 0.16), (0.70, 0.36)],
            &[(0.18, 0.62), (0.18, 0.84), (0.82, 0.84), (0.82, 0.62)],
        ],
        // Explain / Tree branches
        IconName::Explain => &[
            &[(0.22, 0.20), (0.22, 0.80)],
            &[(0.22, 0.34), (0.54, 0.34)],
            &[(0.22, 0.66), (0.76, 0.66)],
            &[
                (0.54, 0.26),
                (0.82, 0.26),
                (0.82, 0.42),
                (0.54, 0.42),
                (0.54, 0.26),
            ],
        ],
        // Pencil / Edit
        IconName::Edit => &[
            &[
                (0.18, 0.82),
                (0.24, 0.60),
                (0.68, 0.16),
                (0.84, 0.32),
                (0.40, 0.76),
                (0.18, 0.82),
            ],
            &[(0.58, 0.26), (0.74, 0.42)],
        ],
        // Trash / Delete
        IconName::Trash => &[
            &[(0.18, 0.26), (0.82, 0.26)],
            &[(0.38, 0.26), (0.42, 0.16), (0.58, 0.16), (0.62, 0.26)],
            &[(0.26, 0.26), (0.30, 0.84), (0.70, 0.84), (0.74, 0.26)],
            &[(0.43, 0.42), (0.43, 0.70)],
            &[(0.57, 0.42), (0.57, 0.70)],
        ],
        // Plug / Connect
        IconName::Plug => &[
            &[(0.38, 0.16), (0.38, 0.36)],
            &[(0.62, 0.16), (0.62, 0.36)],
            &[
                (0.26, 0.36),
                (0.74, 0.36),
                (0.68, 0.62),
                (0.32, 0.62),
                (0.26, 0.36),
            ],
            &[(0.50, 0.62), (0.50, 0.86)],
        ],
        // Unplug / Disconnect
        IconName::Unplug => &[
            &[(0.20, 0.20), (0.80, 0.80)],
            &[(0.62, 0.20), (0.62, 0.38)],
            &[(0.26, 0.44), (0.36, 0.64), (0.56, 0.64)],
            &[(0.50, 0.64), (0.50, 0.86)],
        ],
        // Eye / Inspect Cell
        IconName::Eye => &[
            &[
                (0.12, 0.50),
                (0.30, 0.26),
                (0.70, 0.26),
                (0.88, 0.50),
                (0.70, 0.74),
                (0.30, 0.74),
                (0.12, 0.50),
            ],
            &[
                (0.42, 0.50),
                (0.50, 0.42),
                (0.58, 0.50),
                (0.50, 0.58),
                (0.42, 0.50),
            ],
        ],
        // Undo / Rollback
        IconName::Undo => &[
            &[(0.34, 0.20), (0.16, 0.38), (0.34, 0.56)],
            &[
                (0.18, 0.38),
                (0.64, 0.38),
                (0.82, 0.50),
                (0.82, 0.68),
                (0.64, 0.80),
                (0.32, 0.80),
            ],
        ],
        // Checkmark
        IconName::Check => &[&[(0.18, 0.52), (0.40, 0.74), (0.84, 0.26)]],
        // Table / Grid
        IconName::Table => &[
            &[
                (0.16, 0.18),
                (0.84, 0.18),
                (0.84, 0.82),
                (0.16, 0.82),
                (0.16, 0.18),
            ],
            &[(0.16, 0.40), (0.84, 0.40)],
            &[(0.44, 0.40), (0.44, 0.82)],
        ],
        // Terminal prompt >_
        IconName::Terminal => &[
            &[(0.18, 0.28), (0.44, 0.50), (0.18, 0.72)],
            &[(0.52, 0.72), (0.84, 0.72)],
        ],
        IconName::ChevronRight => &[&[(0.38, 0.22), (0.66, 0.50), (0.38, 0.78)]],
        IconName::ChevronDown => &[&[(0.22, 0.38), (0.50, 0.66), (0.78, 0.38)]],
        // Three dots
        IconName::More => &[
            &[(0.10, 0.50), (0.24, 0.50)],
            &[(0.43, 0.50), (0.57, 0.50)],
            &[(0.76, 0.50), (0.90, 0.50)],
        ],
        // Window with a left panel
        IconName::Sidebar => &[
            &[
                (0.14, 0.18),
                (0.86, 0.18),
                (0.86, 0.82),
                (0.14, 0.82),
                (0.14, 0.18),
            ],
            &[(0.38, 0.18), (0.38, 0.82)],
        ],
        // Stacked layers (schema)
        IconName::Layers => &[
            &[
                (0.50, 0.12),
                (0.88, 0.32),
                (0.50, 0.52),
                (0.12, 0.32),
                (0.50, 0.12),
            ],
            &[(0.12, 0.52), (0.50, 0.72), (0.88, 0.52)],
            &[(0.12, 0.68), (0.50, 0.88), (0.88, 0.68)],
        ],
        IconName::Folder => &[&[
            (0.12, 0.20),
            (0.40, 0.20),
            (0.50, 0.32),
            (0.88, 0.32),
            (0.88, 0.80),
            (0.12, 0.80),
            (0.12, 0.20),
        ]],
        // fx
        IconName::Function => &[
            &[
                (0.66, 0.14),
                (0.54, 0.14),
                (0.46, 0.26),
                (0.36, 0.76),
                (0.28, 0.86),
                (0.18, 0.86),
            ],
            &[(0.28, 0.44), (0.64, 0.44)],
            &[(0.58, 0.62), (0.84, 0.86)],
            &[(0.84, 0.62), (0.58, 0.86)],
        ],
        IconName::Refresh => &[
            &[
                (0.84, 0.40),
                (0.72, 0.22),
                (0.50, 0.14),
                (0.28, 0.22),
                (0.16, 0.40),
            ],
            &[(0.86, 0.18), (0.84, 0.40), (0.64, 0.38)],
            &[
                (0.16, 0.60),
                (0.28, 0.78),
                (0.50, 0.86),
                (0.72, 0.78),
                (0.84, 0.60),
            ],
            &[(0.14, 0.82), (0.16, 0.60), (0.36, 0.62)],
        ],
        IconName::Copy => &[
            &[
                (0.36, 0.36),
                (0.86, 0.36),
                (0.86, 0.86),
                (0.36, 0.86),
                (0.36, 0.36),
            ],
            &[
                (0.22, 0.64),
                (0.14, 0.64),
                (0.14, 0.14),
                (0.64, 0.14),
                (0.64, 0.22),
            ],
        ],
        IconName::Filter => &[&[
            (0.12, 0.18),
            (0.88, 0.18),
            (0.58, 0.52),
            (0.58, 0.80),
            (0.42, 0.88),
            (0.42, 0.52),
            (0.12, 0.18),
        ]],
        // Arrow into tray
        IconName::Import => &[
            &[(0.50, 0.14), (0.50, 0.60)],
            &[(0.30, 0.40), (0.50, 0.60), (0.70, 0.40)],
            &[(0.18, 0.62), (0.18, 0.84), (0.82, 0.84), (0.82, 0.62)],
        ],
        // Disc with eight rays
        IconName::Sun => &[
            &[
                (0.68, 0.50),
                (0.63, 0.63),
                (0.50, 0.68),
                (0.37, 0.63),
                (0.32, 0.50),
                (0.37, 0.37),
                (0.50, 0.32),
                (0.63, 0.37),
                (0.68, 0.50),
            ],
            &[(0.50, 0.22), (0.50, 0.10)],
            &[(0.50, 0.78), (0.50, 0.90)],
            &[(0.78, 0.50), (0.90, 0.50)],
            &[(0.22, 0.50), (0.10, 0.50)],
            &[(0.70, 0.30), (0.78, 0.22)],
            &[(0.30, 0.30), (0.22, 0.22)],
            &[(0.70, 0.70), (0.78, 0.78)],
            &[(0.30, 0.70), (0.22, 0.78)],
        ],
        // Crescent
        IconName::Moon => &[&[
            (0.65, 0.23),
            (0.48, 0.18),
            (0.24, 0.28),
            (0.14, 0.52),
            (0.24, 0.76),
            (0.48, 0.86),
            (0.72, 0.76),
            (0.80, 0.64),
            (0.66, 0.64),
            (0.54, 0.56),
            (0.48, 0.44),
            (0.52, 0.32),
            (0.65, 0.23),
        ]],
    }
}

/// Stroke `name` into `bounds`. For custom elements that paint rows themselves.
pub fn paint_icon(name: IconName, bounds: Bounds<Pixels>, color: Hsla, window: &mut Window) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    for pts in icon_polylines(name) {
        if pts.len() < 2 {
            continue;
        }
        let mut path = PathBuilder::stroke(px(ICON_STROKE));
        path.move_to(point(
            bounds.origin.x + px(pts[0].0 * w),
            bounds.origin.y + px(pts[0].1 * h),
        ));
        for &(nx, ny) in &pts[1..] {
            path.line_to(point(
                bounds.origin.x + px(nx * w),
                bounds.origin.y + px(ny * h),
            ));
        }
        if let Ok(built) = path.build() {
            window.paint_path(built, color);
        }
    }
}

/// Crisp monochrome outline icon rendered directly with GPUI `PathBuilder`.
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: f32,
    color: Hsla,
}

impl Icon {
    pub fn new(name: IconName, color: Hsla) -> Self {
        Self {
            name,
            size: ICON_SIZE,
            color,
        }
    }

    /// An icon at rest: `ink-muted`.
    pub fn muted(name: IconName, tokens: &ThemeTokens) -> Self {
        Self::new(name, tokens.ink_muted)
    }

    /// A hovered or emphasised icon: `ink`.
    pub fn ink(name: IconName, tokens: &ThemeTokens) -> Self {
        Self::new(name, tokens.ink)
    }

    /// An active or selected icon: `accent`.
    pub fn active(name: IconName, tokens: &ThemeTokens) -> Self {
        Self::new(name, tokens.accent)
    }

    pub fn small(mut self) -> Self {
        self.size = ICON_SIZE_SM;
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let color = self.color;
        let name = self.name;
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| paint_icon(name, bounds, color, window),
        )
        .flex_none()
        .size(px(self.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_has_valid_normalized_strokes() {
        for name in IconName::ALL {
            let strokes = icon_polylines(name);
            assert!(!strokes.is_empty(), "{name:?} has no strokes");
            for stroke in strokes {
                assert!(stroke.len() >= 2, "{name:?} has a degenerate stroke");
                for &(x, y) in *stroke {
                    assert!(
                        (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y),
                        "{name:?} point ({x}, {y}) out of [0, 1]"
                    );
                }
            }
        }
    }
}
