//! The composed desktop, shared between the browser thread that composes it and the RDP side that sends it.
//!
//! The browser thread composes changes in place and records where they landed. Each consumer, the EGFX encoder and the
//! bitmap fallback, takes the damage it has not sent yet and copies just those pixels out, so neither the composition
//! nor the encoding ever touches the whole desktop for a small change.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::damage::{Damage, Rect};

/// Who takes damage from the store; each keeps its own record of what it has not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Consumer {
    Egfx = 0,
    Bitmap = 1,
}

pub(crate) struct FrameState {
    pub width: u16,
    pub height: u16,
    /// BGRA rows of the whole desktop.
    pub pixels: Vec<u8>,
    damage: [Damage; 2],
    /// Counts publications and wakes, so a waiter can tell whether anything happened since it last looked.
    wakes: u64,
}

impl FrameState {
    /// Records areas that changed in `pixels`.
    pub fn publish(&mut self, rects: &[Rect]) {
        for damage in &mut self.damage {
            for rect in rects {
                damage.add(rect.clip(u32::from(self.width), u32::from(self.height)));
            }
        }
        self.wakes = self.wakes.wrapping_add(1);
    }

    /// Takes the areas that changed since `consumer` last took them.
    pub fn take(&mut self, consumer: Consumer) -> Vec<Rect> {
        self.damage[consumer as usize].take()
    }

    /// Marks the whole desktop as changed for `consumer`.
    pub fn mark_full(&mut self, consumer: Consumer) {
        let full = Rect::new(0, 0, u32::from(self.width), u32::from(self.height));
        let damage = &mut self.damage[consumer as usize];
        damage.clear();
        damage.add(full);
    }

    /// Copies `rect` of the desktop into the same place of `target`, a buffer of the desktop's size.
    pub fn copy_rect(&self, target: &mut [u8], rect: Rect) {
        let stride = usize::from(self.width) * 4;
        let length = rect.width as usize * 4;
        for y in rect.y..rect.bottom() {
            let start = y as usize * stride + rect.x as usize * 4;
            target[start..start + length].copy_from_slice(&self.pixels[start..start + length]);
        }
    }

    /// The BGRA rows of `rect`, tightly packed.
    pub fn extract(&self, rect: Rect) -> Vec<u8> {
        extract(&self.pixels, usize::from(self.width), rect)
    }
}

/// The BGRA rows of `rect` of a `width`-pixel-wide image, tightly packed.
pub(crate) fn extract(pixels: &[u8], width: usize, rect: Rect) -> Vec<u8> {
    let stride = width * 4;
    let length = rect.width as usize * 4;
    let mut packed = Vec::with_capacity(length * rect.height as usize);
    for y in rect.y..rect.bottom() {
        let start = y as usize * stride + rect.x as usize * 4;
        packed.extend_from_slice(&pixels[start..start + length]);
    }
    packed
}

pub(crate) struct FrameStore {
    state: Mutex<FrameState>,
    changed: Condvar,
}

impl FrameStore {
    pub fn new(width: u16, height: u16, pixels: Vec<u8>) -> Self {
        let mut state = FrameState {
            width,
            height,
            pixels,
            damage: Default::default(),
            wakes: 0,
        };
        state.mark_full(Consumer::Egfx);
        state.mark_full(Consumer::Bitmap);
        Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, FrameState> {
        self.state.lock().expect("frame store poisoned")
    }

    /// Wakes the waiters after a publication.
    pub fn notify(&self) {
        self.changed.notify_all();
    }

    /// Wakes the waiters without new damage, such as when the client acknowledged a frame.
    pub fn wake(&self) {
        let mut state = self.lock();
        state.wakes = state.wakes.wrapping_add(1);
        drop(state);
        self.changed.notify_all();
    }

    pub fn wakes(&self) -> u64 {
        self.lock().wakes
    }

    /// Waits until something happened after `seen` was read from [`FrameState::wakes`], or `timeout` passed.
    pub fn wait(&self, seen: u64, timeout: Duration) {
        let state = self.lock();
        let _ = self
            .changed
            .wait_timeout_while(state, timeout, |state| state.wakes == seen)
            .expect("frame store poisoned");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_consumer_takes_its_own_damage() {
        let store = FrameStore::new(8, 4, vec![0; 8 * 4 * 4]);
        let mut state = store.lock();
        assert_eq!(state.take(Consumer::Egfx), [Rect::new(0, 0, 8, 4)]);
        assert!(state.take(Consumer::Egfx).is_empty());
        state.publish(&[Rect::new(1, 1, 2, 2), Rect::new(6, 0, 4, 9)]);
        assert_eq!(
            state.take(Consumer::Egfx),
            [Rect::new(1, 1, 2, 2), Rect::new(6, 0, 2, 4)]
        );
        assert_eq!(state.take(Consumer::Bitmap), [Rect::new(0, 0, 8, 4)]);
    }

    #[test]
    fn copies_and_extracts_rectangles() {
        let pixels: Vec<u8> = (0..4 * 3 * 4).map(|value| value as u8).collect();
        let store = FrameStore::new(4, 3, pixels.clone());
        let state = store.lock();
        let rect = Rect::new(1, 1, 2, 2);
        assert_eq!(state.extract(rect), [&pixels[20..28], &pixels[36..44]].concat());
        let mut target = vec![0; pixels.len()];
        state.copy_rect(&mut target, rect);
        assert_eq!(&target[20..28], &pixels[20..28]);
        assert_eq!(&target[16..20], &[0; 4]);
    }
}
