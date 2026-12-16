//! Placement of the session's video elements through [MS-RDPEGT] geometry tracking.
//!
//! The session names, in each video element's `notifyVisibilityChanged` call, the geometry mapping that places it.
//! The mapping's geometry arrives on the separate geometry tracking channel, which the integrator runs; it hands each
//! change to a [`VideoGeometry`], and the backends attach the geometry to the state of the elements bound to that
//! mapping.
//!
//! [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::media::ElementGeometry;

/// Reacts to a change of the geometry of one mapping.
pub(crate) trait MappingListener: Send + Sync {
    fn mapping_changed(&self, mapping_id: u64);
}

#[derive(Default)]
struct Inner {
    mappings: HashMap<u64, ElementGeometry>,
    listeners: Vec<Weak<dyn MappingListener>>,
}

/// The geometry of the session's mappings, shared by the integrator's geometry tracking channel and the WebRTC
/// backends.
///
/// Mappings are kept whether or not an element is bound to them yet, because the geometry may arrive before the call
/// that binds the element.
#[derive(Clone, Default)]
pub struct VideoGeometry {
    inner: Arc<Mutex<Inner>>,
}

impl VideoGeometry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the geometry of a mapping, or its removal, and updates the elements bound to it.
    pub fn update(&self, mapping_id: u64, geometry: Option<ElementGeometry>) {
        let listeners: Vec<Arc<dyn MappingListener>> = {
            let mut inner = self.lock();
            let changed = match geometry {
                Some(geometry) => inner.mappings.insert(mapping_id, geometry.clone()) != Some(geometry),
                None => inner.mappings.remove(&mapping_id).is_some(),
            };
            if !changed {
                return;
            }
            inner.listeners.retain(|listener| listener.strong_count() != 0);
            inner.listeners.iter().filter_map(Weak::upgrade).collect()
        };
        // The lock is released first: listeners read the geometry back while they update their elements.
        for listener in listeners {
            listener.mapping_changed(mapping_id);
        }
    }

    /// The current geometry of a mapping.
    pub fn get(&self, mapping_id: u64) -> Option<ElementGeometry> {
        self.lock().mappings.get(&mapping_id).cloned()
    }

    pub(crate) fn register(&self, listener: Weak<dyn MappingListener>) {
        let mut inner = self.lock();
        inner.listeners.retain(|listener| listener.strong_count() != 0);
        inner.listeners.push(listener);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl core::fmt::Debug for VideoGeometry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let inner = self.lock();
        f.debug_struct("VideoGeometry")
            .field("mappings", &inner.mappings)
            .finish_non_exhaustive()
    }
}
