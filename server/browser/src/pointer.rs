//! A connection's pointer: the cursor shapes it sends the client, drawn at the client's scale and kept in the client's
//! pointer cache, so that showing a shape the client already has takes a Cached Pointer Update of a few bytes.

use ironrdp_server::{DisplayUpdate, RGBAPointer};
use tokio::time::Instant;

use crate::cursor::{BUSY_FRAME_INTERVAL, CursorShape, NamedCursor};

pub struct Pointer {
    shape: CursorShape,
    scale_percent: u32,
    max_size: u16,
    frame: usize,
    next_frame: Option<Instant>,
    cache: PointerCache,
}

impl Pointer {
    /// A pointer for a client with `cache_size` pointer cache entries that accepts pointers up to `max_size` pixels a
    /// side.
    pub fn new(cache_size: u16, max_size: u16) -> Self {
        Self {
            shape: CursorShape::Default,
            scale_percent: 100,
            max_size,
            frame: 0,
            next_frame: None,
            cache: PointerCache::new(cache_size),
        }
    }

    /// Shows `shape` at `scale_percent` of its size, returning the update that does so.
    pub fn show(&mut self, shape: CursorShape, scale_percent: u32) -> DisplayUpdate {
        if shape != self.shape {
            self.frame = 0;
        }
        self.shape = shape;
        self.scale_percent = scale_percent;
        self.next_frame = match self.shape {
            CursorShape::Named(cursor) if 1 < cursor.frames() => Some(Instant::now() + BUSY_FRAME_INTERVAL),
            _ => None,
        };
        self.update()
    }

    /// When an animated cursor shows its next frame.
    pub fn next_frame(&self) -> Option<Instant> {
        self.next_frame
    }

    /// Shows an animated cursor's next frame.
    pub fn advance(&mut self) -> DisplayUpdate {
        if let CursorShape::Named(cursor) = self.shape {
            self.frame = (self.frame + 1) % cursor.frames();
        }
        self.next_frame = self.next_frame.map(|due| due.max(Instant::now()) + BUSY_FRAME_INTERVAL);
        self.update()
    }

    fn update(&mut self) -> DisplayUpdate {
        let key = match &self.shape {
            CursorShape::Default => return DisplayUpdate::DefaultPointer,
            CursorShape::Hidden => return DisplayUpdate::HidePointer,
            CursorShape::Named(cursor) => PointerKey::Named {
                cursor: *cursor,
                scale_percent: self.scale_percent,
                frame: self.frame,
            },
            bitmap @ CursorShape::Bitmap { .. } => PointerKey::Bitmap(bitmap.clone()),
        };
        let index = match self.cache.slot(key) {
            Slot::Cached(index) => return DisplayUpdate::CachedPointer(index),
            Slot::Fill(index) => index,
        };
        let drawn = match self.shape {
            CursorShape::Named(cursor) => match cursor.render(self.scale_percent, self.max_size, self.frame) {
                Ok(drawn) => drawn,
                Err(error) => {
                    tracing::warn!(%error, ?cursor, "Could not draw a cursor; showing the arrow");
                    self.cache.forget(index);
                    return DisplayUpdate::DefaultPointer;
                }
            },
            ref bitmap => bitmap.clone(),
        };
        let CursorShape::Bitmap {
            width,
            height,
            hot_x,
            hot_y,
            bottom_up_bgra,
        } = drawn
        else {
            self.cache.forget(index);
            return DisplayUpdate::DefaultPointer;
        };
        DisplayUpdate::RGBAPointer(RGBAPointer {
            cache_index: index,
            width,
            height,
            hot_x,
            hot_y,
            data: bottom_up_bgra.to_vec(),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum PointerKey {
    Named {
        cursor: NamedCursor,
        scale_percent: u32,
        frame: usize,
    },
    Bitmap(CursorShape),
}

enum Slot {
    /// The client holds the shape in this entry.
    Cached(u16),
    /// The shape goes into this entry, replacing the least recently shown one when the cache is full.
    Fill(u16),
}

/// What the client's pointer cache holds, by entry.
struct PointerCache {
    size: u16,
    /// The shape in each entry, if the client can reuse it, and when it was last shown.
    entries: Vec<(Option<PointerKey>, u64)>,
    clock: u64,
}

impl PointerCache {
    fn new(size: u16) -> Self {
        Self {
            size,
            entries: Vec::new(),
            clock: 0,
        }
    }

    fn slot(&mut self, key: PointerKey) -> Slot {
        self.clock += 1;
        if let Some(index) = self
            .entries
            .iter()
            .position(|(cached, _)| cached.as_ref() == Some(&key))
        {
            self.entries[index].1 = self.clock;
            return Slot::Cached(u16::try_from(index).expect("cache entries fit the client's u16 cache size"));
        }
        // Without a cache the client takes no New Pointer Update anyway.
        if self.size == 0 {
            return Slot::Fill(0);
        }
        let index = if self.entries.len() < usize::from(self.size) {
            self.entries.push((Some(key), self.clock));
            self.entries.len() - 1
        } else {
            let (index, _) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, shown))| *shown)
                .expect("a full cache has entries");
            self.entries[index] = (Some(key), self.clock);
            index
        };
        Slot::Fill(u16::try_from(index).expect("cache entries fit the client's u16 cache size"))
    }

    /// Marks entry `index` as holding nothing the client can reuse.
    fn forget(&mut self, index: u16) {
        if let Some(entry) = self.entries.get_mut(usize::from(index)) {
            *entry = (None, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(update: DisplayUpdate) -> RGBAPointer {
        match update {
            DisplayUpdate::RGBAPointer(pointer) => pointer,
            other => panic!("expected a pointer shape, got {other:?}"),
        }
    }

    // oracle: mutant resending a shape's whole bitmap each time it shows instead of its cache entry.
    #[test]
    fn a_shape_shown_again_comes_from_the_client_cache() {
        let mut pointer = Pointer::new(21, 96);
        let hand = filled(pointer.show(CursorShape::Named(NamedCursor::Hand), 100));
        assert_eq!(hand.cache_index, 0);
        assert!(matches!(
            pointer.show(CursorShape::Default, 100),
            DisplayUpdate::DefaultPointer
        ));
        let ibeam = filled(pointer.show(CursorShape::Named(NamedCursor::IBeam), 100));
        assert_eq!(ibeam.cache_index, 1);
        assert!(matches!(
            pointer.show(CursorShape::Named(NamedCursor::Hand), 100),
            DisplayUpdate::CachedPointer(0)
        ));
    }

    // oracle: mutant reusing a cached shape drawn at another scale after the client's scale changes.
    #[test]
    fn a_new_scale_draws_the_shape_again_at_its_size() {
        let mut pointer = Pointer::new(21, 96);
        let small = filled(pointer.show(CursorShape::Named(NamedCursor::Hand), 100));
        let large = filled(pointer.show(CursorShape::Named(NamedCursor::Hand), 200));
        assert_eq!((small.width, small.height), (25, 25));
        assert_eq!((large.width, large.height), (50, 50));
        assert_eq!((large.hot_x, large.hot_y), (18, 6));
        assert_ne!(small.cache_index, large.cache_index);
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4; a full cache replaces the least recently shown entry.
    #[test]
    fn a_full_cache_replaces_the_least_recently_shown_shape() {
        let mut pointer = Pointer::new(2, 96);
        let show = |pointer: &mut Pointer, cursor| pointer.show(CursorShape::Named(cursor), 100);
        assert_eq!(filled(show(&mut pointer, NamedCursor::Hand)).cache_index, 0);
        assert_eq!(filled(show(&mut pointer, NamedCursor::IBeam)).cache_index, 1);
        assert!(matches!(
            show(&mut pointer, NamedCursor::Hand),
            DisplayUpdate::CachedPointer(0)
        ));
        assert_eq!(filled(show(&mut pointer, NamedCursor::Crosshair)).cache_index, 1);
        assert_eq!(filled(show(&mut pointer, NamedCursor::IBeam)).cache_index, 0);
    }

    // oracle: spec MS-RDPBCGR §2.2.7.2.7; without large pointer support a client takes pointers up to 32x32.
    #[test]
    fn shapes_shrink_to_the_clients_largest_pointer() {
        let mut pointer = Pointer::new(21, 32);
        let hand = filled(pointer.show(CursorShape::Named(NamedCursor::Hand), 300));
        assert_eq!((hand.width, hand.height), (32, 32));
        assert_eq!((hand.hot_x, hand.hot_y), (11, 3));
    }

    // oracle: mutant showing a still busy cursor, or redrawing its frames after the first revolution.
    #[test]
    fn the_busy_cursor_spins_through_cached_frames() {
        let mut pointer = Pointer::new(21, 96);
        let first = filled(pointer.show(CursorShape::Named(NamedCursor::Busy), 100));
        assert!(pointer.next_frame().is_some());
        let second = filled(pointer.advance());
        assert_ne!(first.data, second.data);
        for _ in 2..NamedCursor::Busy.frames() {
            assert!(matches!(pointer.advance(), DisplayUpdate::RGBAPointer(_)));
        }
        assert!(matches!(
            pointer.advance(),
            DisplayUpdate::CachedPointer(index) if index == first.cache_index
        ));
        assert!(matches!(
            pointer.show(CursorShape::Default, 100),
            DisplayUpdate::DefaultPointer
        ));
        assert!(pointer.next_frame().is_none());
    }

    // oracle: spec MS-RDPBCGR §2.2.7.1.5; a client without a pointer cache gets no cache entry above 0.
    #[test]
    fn a_client_without_a_cache_gets_every_shape_whole() {
        let mut pointer = Pointer::new(0, 32);
        for _ in 0..2 {
            let hand = filled(pointer.show(CursorShape::Named(NamedCursor::Hand), 100));
            assert_eq!(hand.cache_index, 0);
        }
    }
}
