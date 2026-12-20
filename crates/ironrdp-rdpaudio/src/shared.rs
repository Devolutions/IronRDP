//! The endpoint handler a data channel's audio client and its device selection share.

use alloc::boxed::Box;
use alloc::vec::Vec;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_rdpsnd::pdu::AudioFormat;

/// Gives the audio client of a data channel and the channel's device selection access to the same handler.
pub(crate) struct Shared<E: ?Sized> {
    inner: Arc<Mutex<Box<E>>>,
    /// Snapshot of the handler's formats, because the handler traits lend them.
    pub(crate) formats: Vec<AudioFormat>,
}

impl<E: ?Sized> Shared<E> {
    pub(crate) fn new(handler: Box<E>, formats: Vec<AudioFormat>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(handler)),
            formats,
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Box<E>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<E: ?Sized> Clone for Shared<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            formats: self.formats.clone(),
        }
    }
}

impl<E: ?Sized> core::fmt::Debug for Shared<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Shared")
            .field("formats", &self.formats)
            .finish_non_exhaustive()
    }
}
