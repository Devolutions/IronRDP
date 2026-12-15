#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{ReadCursor, WriteCursor, ensure_size};
use tracing::warn;

pub mod enumerator;
pub mod input;
pub mod output;

/// Direction of an audio endpoint, as the `deviceType` fields carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDeviceType {
    /// A render endpoint, such as speakers or headphones.
    Playback,
    /// A capture endpoint, such as a microphone.
    Capture,
}

impl AudioDeviceType {
    const PLAYBACK: u32 = 1;
    const CAPTURE: u32 = 2;

    /// Returns the wire value.
    pub fn as_u32(self) -> u32 {
        match self {
            Self::Playback => Self::PLAYBACK,
            Self::Capture => Self::CAPTURE,
        }
    }

    /// Parses a wire value, returning `None` for a value Windows App rejects.
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            Self::PLAYBACK => Some(Self::Playback),
            Self::CAPTURE => Some(Self::Capture),
            _ => None,
        }
    }
}

/// A local audio endpoint that the client offers to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEndpoint {
    /// Identifier the embedder uses to open the endpoint, such as a Windows MMDevice endpoint ID.
    ///
    /// It never leaves the client: the server refers to endpoints by the device IDs the client assigns.
    pub endpoint_id: String,
    /// Name shown to the user in the remote session, such as the endpoint's friendly name.
    ///
    /// At most [`enumerator::MAX_NAME_CHARS`] UTF-16 code units.
    pub name: String,
    /// Identifier that stays the same across sessions for the same endpoint.
    ///
    /// Windows App sends an endpoint property, `{9637b4b9-11ee-4c35-b43c-7b2452c993cc},1`, or else the
    /// `{GUID}` part of the MMDevice endpoint ID.
    /// At most [`enumerator::MAX_PERSISTENT_ID_CHARS`] UTF-16 code units; Windows App skips endpoints without one.
    pub persistent_id: String,
    /// Whether the endpoint is the default one for its direction.
    pub is_default: bool,
}

/// Which audio endpoint redirection features the client enables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioEndpointConfig {
    /// Offer local playback endpoints.
    ///
    /// Windows App enables it when audio plays on the local computer (`audiomode:i:0`).
    pub playback: bool,
    /// Offer local capture endpoints.
    ///
    /// Windows App enables it with microphone redirection (`audiocapturemode:i:1`).
    pub capture: bool,
    /// Report the default device the server chooses, so the embedder can make it the default next time.
    ///
    /// Windows App reads it from the `SyncServerDefaultAudioDevice` setting and otherwise ignores the server's choice.
    pub sync_server_default_device: bool,
}

/// Host side of audio endpoint enumeration.
///
/// The processors call it from the session loop, so it must return promptly.
pub trait AudioEndpointProvider: Send {
    /// Lists the local endpoints of one direction, in the order the server should see them.
    ///
    /// Called once per [`AudioEndpointRedirection`], when the server first asks for the device list, and only for
    /// directions the configuration enables.
    /// Like Windows App, the client sends that snapshot for the rest of the session and does not report endpoints
    /// that appear or disappear later.
    ///
    /// When [`AudioEndpointConfig::sync_server_default_device`] is set, Windows App marks as default the endpoint
    /// the server chose in an earlier session, if it is still present, rather than the local default.
    fn endpoints(&mut self, device_type: AudioDeviceType) -> Vec<AudioEndpoint>;

    /// The server made `endpoint` its default device for `device_type`.
    ///
    /// Only called when [`AudioEndpointConfig::sync_server_default_device`] is set.
    /// Windows App records the endpoint ID under
    /// `HKCU\Software\Microsoft\Terminal Server Client\Default\AddIns\AudioDevice`, in `DefaultRemotePlaybackDevice`
    /// or `DefaultRemoteCaptureDevice`, and marks it as default in the next session's device list.
    fn server_default_changed(&mut self, device_type: AudioDeviceType, endpoint: &AudioEndpoint);
}

/// Audio endpoint redirection state shared by the three channels of one connection.
///
/// The device enumerator channel assigns device IDs to the endpoints the [`AudioEndpointProvider`] lists, and the
/// data channels resolve the IDs the server selects against that list.
/// Create one per connection and register the processors it hands out.
#[derive(Clone)]
pub struct AudioEndpointRedirection {
    shared: Arc<Mutex<Shared>>,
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
                provider,
                endpoints: None,
                negotiated: Directions::default(),
            })),
        }
    }

    /// Returns the configuration this redirection was created with.
    pub fn config(&self) -> AudioEndpointConfig {
        self.lock().config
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

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the endpoint the client listed under `device_id` for `device_type`.
    fn endpoint(&self, device_type: AudioDeviceType, device_id: u32) -> Option<AudioEndpoint> {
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

struct Shared {
    config: AudioEndpointConfig,
    provider: Box<dyn AudioEndpointProvider>,
    /// Endpoints with the device IDs they were listed under, or `None` until the server first asks for them.
    endpoints: Option<EndpointLists>,
    /// Directions negotiated by any capabilities exchange so far.
    ///
    /// Like Windows App, a later exchange adds directions and never removes one.
    negotiated: Directions,
}

#[derive(Debug, Clone, Copy, Default)]
struct Directions {
    playback: bool,
    capture: bool,
}

#[derive(Debug, Default)]
struct EndpointLists {
    playback: Vec<ListedEndpoint>,
    capture: Vec<ListedEndpoint>,
}

impl EndpointLists {
    fn list(&self, device_type: AudioDeviceType) -> &[ListedEndpoint] {
        match device_type {
            AudioDeviceType::Playback => &self.playback,
            AudioDeviceType::Capture => &self.capture,
        }
    }

    fn list_mut(&mut self, device_type: AudioDeviceType) -> &mut [ListedEndpoint] {
        match device_type {
            AudioDeviceType::Playback => &mut self.playback,
            AudioDeviceType::Capture => &mut self.capture,
        }
    }
}

#[derive(Debug)]
struct ListedEndpoint {
    device_id: u32,
    endpoint: AudioEndpoint,
}

/// Size of a NUL-terminated UTF-16 string with `chars` code units.
fn utf16z_size(chars: usize) -> usize {
    (chars + 1/* NUL */) * 2
}

/// Writes `value` as a NUL-terminated UTF-16LE string.
fn write_utf16z(dst: &mut WriteCursor<'_>, value: &str) {
    for unit in value.encode_utf16() {
        dst.write_u16(unit);
    }
    dst.write_u16(0);
}

/// Reads a NUL-terminated UTF-16LE string, replacing unpaired surrogates.
fn read_utf16z(src: &mut ReadCursor<'_>, context: &'static str) -> ironrdp_core::DecodeResult<String> {
    let mut units = Vec::new();
    loop {
        ensure_size!(ctx: context, in: src, size: 2);
        match src.read_u16() {
            0 => return Ok(String::from_utf16_lossy(&units)),
            unit => units.push(unit),
        }
    }
}
