//! Tiny pure 2D geometry used by the ER canvas (world & screen space math).
//!
//! Kept independent from `gpui::Pixels` so layout, transforms, hit-testing and
//! culling are deterministic and unit-testable without a window.

/// A 2D point (world units or window pixels depending on context).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ErPoint {
    pub x: f32,
    pub y: f32,
}

impl ErPoint {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn plus(self, other: ErPoint) -> ErPoint {
        ErPoint::new(self.x + other.x, self.y + other.y)
    }

    pub fn minus(self, other: ErPoint) -> ErPoint {
        ErPoint::new(self.x - other.x, self.y - other.y)
    }

    pub fn scale(self, s: f32) -> ErPoint {
        ErPoint::new(self.x * s, self.y * s)
    }

    pub fn length(self) -> f32 {
        (self.x * self.x + self.y * self.y).sqrt()
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// Axis-aligned rectangle (`x`,`y` = top-left corner).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ErRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl ErRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn origin(&self) -> ErPoint {
        ErPoint::new(self.x, self.y)
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn center(&self) -> ErPoint {
        ErPoint::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    pub fn is_empty(&self) -> bool {
        !(self.w > 0.0 && self.h > 0.0)
    }

    /// Inclusive point containment (edges count as inside).
    pub fn contains(&self, p: ErPoint) -> bool {
        p.x >= self.x && p.x <= self.right() && p.y >= self.y && p.y <= self.bottom()
    }

    /// Inclusive intersection (touching rectangles intersect). Used for culling.
    pub fn intersects(&self, other: &ErRect) -> bool {
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }

    /// Strict overlap with positive area (touching rectangles do not overlap).
    pub fn overlaps(&self, other: &ErRect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    pub fn union(&self, other: &ErRect) -> ErRect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        ErRect::new(x, y, r - x, b - y)
    }

    /// Intersection (zero-sized at the touching edge when disjoint).
    pub fn intersection(&self, o: &ErRect) -> ErRect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        ErRect::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }

    pub fn inflate(&self, margin: f32) -> ErRect {
        ErRect::new(
            self.x - margin,
            self.y - margin,
            self.w + margin * 2.0,
            self.h + margin * 2.0,
        )
    }

    /// Bounding box of a set of rectangles (`None` when empty).
    pub fn bounding<'a>(rects: impl IntoIterator<Item = &'a ErRect>) -> Option<ErRect> {
        let mut it = rects.into_iter();
        let first = *it.next()?;
        Some(it.fold(first, |acc, r| acc.union(r)))
    }
}
