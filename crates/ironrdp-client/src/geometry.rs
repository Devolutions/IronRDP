//! Geometry tracking ([MS-RDPEGT]), shared by the channels that draw over session windows.
//!
//! The server names a geometry mapping in the channel that carries the content: video optimized remoting in its
//! presentation requests, Teams WebRTC redirection in `notifyVisibilityChanged`.
//! One geometry tracking channel serves them all, so each subscribes here and the channel is registered once.
//!
//! [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/

use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpegt::{GeometryClient, GeometryEvent};

pub(crate) type Subscriber = Box<dyn FnMut(GeometryEvent<'_>) + Send>;

/// The subscribers of the geometry tracking channel.
#[derive(Default)]
pub(crate) struct GeometryHub {
    subscribers: Arc<Mutex<Vec<Subscriber>>>,
}

impl GeometryHub {
    /// Notifies `subscriber` of every mapping change.
    pub(crate) fn subscribe(&self, subscriber: Subscriber) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(subscriber);
    }

    /// Registers the geometry tracking channel when anything subscribed.
    ///
    /// Every subscriber sees every mapping change, and the channel is registered only here, after all subscriptions:
    /// a second registration under the same name would replace this one and starve the subscribers.
    pub(crate) fn attach(self, drdynvc: DrdynvcClient) -> DrdynvcClient {
        if self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
        {
            return drdynvc;
        }
        // The server may close and reopen the channel during a session, so each opening gets a new processor sharing
        // the subscribers.
        drdynvc.with_dynamic_channel_factory(ironrdp_rdpegt::CHANNEL_NAME, move || {
            let subscribers = Arc::clone(&self.subscribers);
            GeometryClient::new().with_observer(Box::new(move |event| {
                for subscriber in subscribers.lock().unwrap_or_else(PoisonError::into_inner).iter_mut() {
                    subscriber(event);
                }
            }))
        })
    }
}
