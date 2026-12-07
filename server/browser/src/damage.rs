//! Damaged areas of the composed desktop, so that only what changed is copied and encoded.

/// A rectangle of the desktop, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub const fn right(&self) -> u32 {
        self.x + self.width
    }

    pub const fn bottom(&self) -> u32 {
        self.y + self.height
    }

    pub const fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// The part of this rectangle inside a `width` x `height` desktop.
    pub fn clip(&self, width: u32, height: u32) -> Self {
        let right = self.right().min(width);
        let bottom = self.bottom().min(height);
        let x = self.x.min(right);
        let y = self.y.min(bottom);
        Self::new(x, y, right - x, bottom - y)
    }

    pub fn union(&self, other: &Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }

    pub fn contains(&self, other: &Self) -> bool {
        self.x <= other.x && self.y <= other.y && other.right() <= self.right() && other.bottom() <= self.bottom()
    }

    /// The overlap of two rectangles, empty when they do not overlap.
    pub fn intersect(&self, other: &Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right()).max(x);
        let bottom = self.bottom().min(other.bottom()).max(y);
        Self::new(x, y, right - x, bottom - y)
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.right() && other.x < self.right() && self.y < other.bottom() && other.y < self.bottom()
    }
}

/// Most rectangles a [`Damage`] keeps before it merges the closest ones.
const MAX_RECTS: usize = 24;

/// A set of damaged rectangles that stays small: rectangles that overlap or nearly touch are merged, and past
/// [`MAX_RECTS`] the pair whose merge adds the least area is merged.
#[derive(Debug, Default, Clone)]
pub struct Damage {
    rects: Vec<Rect>,
}

impl Damage {
    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() || self.rects.iter().any(|existing| existing.contains(&rect)) {
            return;
        }
        let mut rect = rect;
        // Absorb every rectangle the new one covers or nearly covers, repeating as it grows.
        loop {
            let before = self.rects.len();
            self.rects.retain(|existing| {
                let union = rect.union(existing);
                if union.area() <= (rect.area() + existing.area()) * 5 / 4 {
                    rect = union;
                    false
                } else {
                    true
                }
            });
            if self.rects.len() == before {
                break;
            }
        }
        self.rects.push(rect);
        while MAX_RECTS < self.rects.len() {
            self.merge_closest();
        }
    }

    pub fn extend(&mut self, rects: impl IntoIterator<Item = Rect>) {
        for rect in rects {
            self.add(rect);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    pub fn area(&self) -> u64 {
        self.rects.iter().map(Rect::area).sum()
    }

    pub fn take(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.rects)
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }

    /// Drops every rectangle that `covered` contains.
    pub fn remove_covered(&mut self, covered: &Rect) {
        self.rects.retain(|rect| !covered.contains(rect));
    }

    fn merge_closest(&mut self) {
        let mut best = (0, 1, u64::MAX);
        for i in 0..self.rects.len() {
            for j in i + 1..self.rects.len() {
                let growth = self.rects[i]
                    .union(&self.rects[j])
                    .area()
                    .saturating_sub(self.rects[i].area() + self.rects[j].area());
                if growth < best.2 {
                    best = (i, j, growth);
                }
            }
        }
        let (i, j, _) = best;
        let merged = self.rects[i].union(&self.rects[j]);
        self.rects.swap_remove(j);
        self.rects[i] = merged;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covers(damage: &Damage, rect: Rect) -> bool {
        // Every pixel of `rect` is in some damaged rectangle.
        (rect.y..rect.bottom())
            .all(|y| (rect.x..rect.right()).all(|x| damage.rects().iter().any(|r| r.contains(&Rect::new(x, y, 1, 1)))))
    }

    #[test]
    fn merges_overlapping_and_keeps_distant_rectangles_apart() {
        let mut damage = Damage::default();
        damage.add(Rect::new(0, 0, 10, 10));
        damage.add(Rect::new(5, 5, 10, 10));
        damage.add(Rect::new(500, 500, 4, 4));
        damage.add(Rect::new(1, 1, 2, 2));
        damage.add(Rect::new(0, 0, 0, 7));
        assert_eq!(damage.rects().len(), 2);
        assert!(covers(&damage, Rect::new(0, 0, 15, 15)));
        assert!(covers(&damage, Rect::new(500, 500, 4, 4)));
        assert!(damage.area() < 1000);
    }

    #[test]
    fn caps_the_number_of_rectangles_without_losing_coverage() {
        let mut damage = Damage::default();
        let rects: Vec<Rect> = (0..100)
            .map(|i| Rect::new((i % 10) * 100, (i / 10) * 100, 3, 3))
            .collect();
        damage.extend(rects.iter().copied());
        assert!(damage.rects().len() <= MAX_RECTS);
        for rect in rects {
            assert!(covers(&damage, rect));
        }
    }

    #[test]
    fn clips_to_the_desktop() {
        assert_eq!(Rect::new(10, 10, 100, 100).clip(50, 40), Rect::new(10, 10, 40, 30));
        assert!(Rect::new(60, 10, 5, 5).clip(50, 40).is_empty());
    }
}
