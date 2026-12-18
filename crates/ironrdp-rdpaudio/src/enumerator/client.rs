//! The channel processor, which needs the standard library.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

use super::{
    AudioDeviceEntry, CAPS_CAPTURE, CAPS_PLAYBACK, CHANNEL_NAME, CLIENT_VERSION, Capabilities,
    ClientDeviceEnumeratorPdu, MAX_NAME_CHARS, MAX_PERSISTENT_ID_CHARS, ServerDeviceEnumeratorPdu, fits,
};
use crate::AudioDeviceType;
use crate::redirection::{AudioEndpointRedirection, Directions, EndpointLists, ListedEndpoint};

/// Client processor for `RDPAUDIO_DEVICE_ENUMERATOR`.
///
/// Created by [`AudioEndpointRedirection::device_enumerator_channel`].
#[derive(Debug)]
pub struct DeviceEnumeratorClient {
    redirection: AudioEndpointRedirection,
}

impl DeviceEnumeratorClient {
    pub(crate) fn new(redirection: AudioEndpointRedirection) -> Self {
        Self { redirection }
    }

    fn on_capabilities(&mut self, server: Capabilities) -> Vec<DvcMessage> {
        // The provider may take a while to list the endpoints, so it runs before the shared state is locked.
        let unlisted_directions = {
            let shared = self.redirection.lock();
            shared
                .endpoints
                .is_none()
                .then_some((shared.config.playback, shared.config.capture))
        };
        let enumerated = unlisted_directions
            .map(|(playback, capture)| enumerate(playback, capture, self.redirection.lock_provider().as_mut()));

        let mut shared = self.redirection.lock();
        let shared = &mut *shared;

        let playback = server.flags & CAPS_PLAYBACK != 0 && shared.config.playback;
        let capture = server.flags & CAPS_CAPTURE != 0 && shared.config.capture;
        debug!(
            version = server.version,
            flags = server.flags,
            playback,
            capture,
            "Audio device enumerator server capabilities"
        );
        shared.negotiated.playback |= playback;
        shared.negotiated.capture |= capture;

        // INVARIANT: `endpoints` is never cleared, so it is still unset only if it was unset above, where `enumerated`
        // was listed.
        let lists = shared
            .endpoints
            .get_or_insert_with(|| enumerated.expect("endpoints listed while none were recorded"));

        let Directions {
            playback: list_playback,
            capture: list_capture,
        } = shared.negotiated;
        let devices = lists
            .playback
            .iter()
            .filter(|_| list_playback)
            .map(|listed| entry(AudioDeviceType::Playback, listed))
            .chain(
                lists
                    .capture
                    .iter()
                    .filter(|_| list_capture)
                    .map(|listed| entry(AudioDeviceType::Capture, listed)),
            )
            .collect();

        // Windows App answers with the directions of this exchange, while the device list keeps every direction
        // negotiated so far (PROTOCOL.md, Capabilities).
        let mut flags = 0;
        if playback {
            flags |= CAPS_PLAYBACK;
        }
        if capture {
            flags |= CAPS_CAPTURE;
        }

        vec![
            Box::new(ClientDeviceEnumeratorPdu::Capabilities(Capabilities {
                version: CLIENT_VERSION,
                flags,
                reserved: 0,
            })),
            Box::new(ClientDeviceEnumeratorPdu::DeviceList(devices)),
        ]
    }

    fn on_set_default_device(&mut self, device_type: AudioDeviceType, device_id: u32) {
        let mut guard = self.redirection.lock();
        let shared = &mut *guard;

        if !shared.config.sync_server_default_device {
            debug!(?device_type, device_id, "Ignoring the server default audio device");
            return;
        }
        let Some(lists) = &mut shared.endpoints else {
            warn!(
                device_id,
                "Ignoring a server default audio device before the device list was sent"
            );
            return;
        };
        let list = lists.list_mut(device_type);
        let Some(matched) = list.iter().find(|listed| listed.device_id == device_id) else {
            warn!(
                ?device_type,
                device_id, "Ignoring an unknown server default audio device"
            );
            return;
        };

        let mut new_default = matched.endpoint.clone();
        new_default.is_default = true;
        for listed in list.iter_mut() {
            listed.endpoint.is_default = listed.device_id == device_id;
        }
        drop(guard);
        debug!(?device_type, device_id, "Server default audio device changed");
        // The provider is told outside the shared lock, as it is in `on_capabilities`.
        self.redirection
            .lock_provider()
            .server_default_changed(device_type, &new_default);
    }
}

/// Lists the endpoints of the enabled directions and numbers them from 1, playback first, as Windows App does.
fn enumerate(playback: bool, capture: bool, provider: &mut dyn crate::AudioEndpointProvider) -> EndpointLists {
    let mut next_id = 1u32;
    let mut list = |device_type: AudioDeviceType, enabled: bool| -> Vec<ListedEndpoint> {
        if !enabled {
            return Vec::new();
        }
        provider
            .endpoints(device_type)
            .into_iter()
            .filter(|endpoint| {
                let valid = !endpoint.persistent_id.is_empty()
                    && fits(&endpoint.name, MAX_NAME_CHARS)
                    && fits(&endpoint.persistent_id, MAX_PERSISTENT_ID_CHARS);
                if !valid {
                    warn!(
                        endpoint_id = endpoint.endpoint_id,
                        "Skipping an audio endpoint whose name or persistent ID cannot be sent"
                    );
                }
                valid
            })
            .map(|endpoint| {
                let device_id = next_id;
                next_id = next_id.wrapping_add(1);
                ListedEndpoint { device_id, endpoint }
            })
            .collect()
    };
    let playback = list(AudioDeviceType::Playback, playback);
    let capture = list(AudioDeviceType::Capture, capture);
    EndpointLists { playback, capture }
}

fn entry(device_type: AudioDeviceType, listed: &ListedEndpoint) -> AudioDeviceEntry {
    AudioDeviceEntry {
        device_id: listed.device_id,
        device_type,
        is_default: listed.endpoint.is_default,
        name: listed.endpoint.name.clone(),
        persistent_id: listed.endpoint.persistent_id.clone(),
    }
}

impl_as_any!(DeviceEnumeratorClient);

impl DvcProcessor for DeviceEnumeratorClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "Audio device enumerator channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu: ServerDeviceEnumeratorPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed audio device enumerator PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            ServerDeviceEnumeratorPdu::Capabilities(caps) => Ok(self.on_capabilities(caps)),
            ServerDeviceEnumeratorPdu::SetDefaultDevice { device_type, device_id } => {
                self.on_set_default_device(device_type, device_id);
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, channel_id: u32) {
        debug!(channel_id, "Audio device enumerator channel closed");
    }
}

impl DvcClientProcessor for DeviceEnumeratorClient {}
