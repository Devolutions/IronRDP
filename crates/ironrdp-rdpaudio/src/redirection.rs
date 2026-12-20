//! State the three channels of one connection share.

use alloc::boxed::Box;
use alloc::vec::Vec;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tracing::warn;

use crate::{AudioDeviceType, AudioEndpoint, AudioEndpointConfig, AudioEndpointProvider, enumerator, input, output};

/// Audio endpoint redirection state shared by the three channels of one connection.
///
/// The device enumerator channel assigns device IDs to the endpoints the [`AudioEndpointProvider`] lists, and the
/// data channels resolve the IDs the server selects against that list.
/// Create one per connection and register the processors it hands out.
#[derive(Clone)]
pub struct AudioEndpointRedirection {
    shared: Arc<Mutex<Shared>>,
    /// Locked apart from `shared`, so that listing endpoints does not hold up the data channels' device lookups when an
    /// embedder processes channels on several threads.
    ///
    /// INVARIANT: never locked while `shared` is held.
    provider: Arc<Mutex<Box<dyn AudioEndpointProvider>>>,
}

impl core::fmt::Debug for AudioEndpointRedirection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AudioEndpointRedirection").finish_non_exhaustive()
    }
}

impl AudioEndpointRedirection {
    pub fn new(config: AudioEndpointConfig, provider: Box<dyn AudioEndpointProvider>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared {
                config,
                endpoints: None,
                negotiated: Directions::default(),
            })),
            provider: Arc::new(Mutex::new(provider)),
        }
    }

    /// Returns a processor for `RDPAUDIO_DEVICE_ENUMERATOR`.
    pub fn device_enumerator_channel(&self) -> enumerator::DeviceEnumeratorClient {
        enumerator::DeviceEnumeratorClient::new(self.clone())
    }

    /// Returns a processor for one `RDPAUDIO_OUTPUT_DATA` channel.
    ///
    /// The server may open several of these channels; each needs a processor and an endpoint handler of its own.
    pub fn output_data_channel(&self, endpoint: Box<dyn output::PlaybackEndpoint>) -> output::AudioOutputDataClient {
        output::AudioOutputDataClient::new(self.clone(), endpoint)
    }

    /// Returns a processor for one `RDPAUDIO_INPUT_DATA` channel.
    ///
    /// `uplink` carries the capture data, as for [`ironrdp_rdpeai::client::RdpeaiClient::new`].
    /// The server may open several of these channels; each needs a processor and an endpoint handler of its own.
    pub fn input_data_channel(
        &self,
        endpoint: Box<dyn input::CaptureEndpoint>,
        uplink: ironrdp_rdpeai::client::DvcUplink,
    ) -> input::AudioInputDataClient {
        input::AudioInputDataClient::new(self.clone(), endpoint, uplink)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Locks the endpoint provider; never take it while holding [`Self::lock`].
    pub(crate) fn lock_provider(&self) -> MutexGuard<'_, Box<dyn AudioEndpointProvider>> {
        self.provider.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the endpoint the client listed under `device_id` for `device_type`.
    pub(crate) fn endpoint(&self, device_type: AudioDeviceType, device_id: u32) -> Option<AudioEndpoint> {
        let shared = self.lock();
        let Some(lists) = &shared.endpoints else {
            warn!(device_id, "Ignoring a device selection before the device list was sent");
            return None;
        };
        let endpoint = lists
            .list(device_type)
            .iter()
            .find(|listed| listed.device_id == device_id)
            .map(|listed| listed.endpoint.clone());
        if endpoint.is_none() {
            warn!(
                device_id,
                ?device_type,
                "Ignoring a selection of an unknown audio device"
            );
        }
        endpoint
    }
}

pub(crate) struct Shared {
    pub(crate) config: AudioEndpointConfig,
    /// Endpoints with the device IDs they were listed under, or `None` until the server first asks for them.
    pub(crate) endpoints: Option<EndpointLists>,
    /// Directions negotiated by any capabilities exchange so far.
    ///
    /// Like Windows App, a later exchange adds directions and never removes one.
    pub(crate) negotiated: Directions,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Directions {
    pub(crate) playback: bool,
    pub(crate) capture: bool,
}

#[derive(Debug, Default)]
pub(crate) struct EndpointLists {
    pub(crate) playback: Vec<ListedEndpoint>,
    pub(crate) capture: Vec<ListedEndpoint>,
}

impl EndpointLists {
    pub(crate) fn list(&self, device_type: AudioDeviceType) -> &[ListedEndpoint] {
        match device_type {
            AudioDeviceType::Playback => &self.playback,
            AudioDeviceType::Capture => &self.capture,
        }
    }

    pub(crate) fn list_mut(&mut self, device_type: AudioDeviceType) -> &mut [ListedEndpoint] {
        match device_type {
            AudioDeviceType::Playback => &mut self.playback,
            AudioDeviceType::Capture => &mut self.capture,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ListedEndpoint {
    pub(crate) device_id: u32,
    pub(crate) endpoint: AudioEndpoint,
}
