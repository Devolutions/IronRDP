//! Audio device enumeration channel.
//!
//! The server announces which directions it can redirect, and the client answers with the directions it enables
//! and the list of its local endpoints.
//! The server may then report which listed endpoint it made its default.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpaudio/PROTOCOL.md#device-enumerator-channel

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

use crate::{
    AudioDeviceType, AudioEndpointRedirection, Directions, EndpointLists, ListedEndpoint, read_utf16z, utf16z_size,
    write_utf16z,
};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "RDPAUDIO_DEVICE_ENUMERATOR";

/// Protocol version the client sends, whatever version the server announced.
pub const CLIENT_VERSION: u32 = 1;

/// Capabilities flag: playback endpoints are redirected.
pub const CAPS_PLAYBACK: u32 = 0x0000_0001;

/// Capabilities flag: capture endpoints are redirected.
pub const CAPS_CAPTURE: u32 = 0x0000_0002;

/// Longest device name Windows App sends, in UTF-16 code units, without the terminating NUL.
pub const MAX_NAME_CHARS: usize = 259;

/// Longest persistent ID Windows App sends, in UTF-16 code units, without the terminating NUL.
pub const MAX_PERSISTENT_ID_CHARS: usize = 255;

const MSG_CAPABILITIES: u8 = 0x01;
const MSG_DEVICE_LIST: u8 = 0x02;
const MSG_SET_DEFAULT_DEVICE: u8 = 0x06;

const CAPABILITIES_SIZE: usize = 1 /* msgType */ + 4 /* version */ + 4 /* flags */ + 4 /* reserved */;
const SET_DEFAULT_DEVICE_SIZE: usize = 1 /* msgType */ + 4 /* deviceType */ + 4 /* deviceId */;
const DEVICE_LIST_HEADER_SIZE: usize = 1 /* msgType */ + 4 /* deviceCount */;
const DEVICE_FIXED_SIZE: usize = 4 /* deviceId */ + 4 /* deviceType */ + 4 /* isDefault */;

/// Capabilities PDU body, the same in both directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub version: u32,
    /// [`CAPS_PLAYBACK`] and [`CAPS_CAPTURE`].
    pub flags: u32,
    /// Purpose unknown: Windows App only logs the server's value and sends zero.
    pub reserved: u32,
}

impl Capabilities {
    fn encode_body(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.version);
        dst.write_u32(self.flags);
        dst.write_u32(self.reserved);
    }

    fn decode_body(src: &mut ReadCursor<'_>) -> Self {
        Self {
            version: src.read_u32(),
            flags: src.read_u32(),
            reserved: src.read_u32(),
        }
    }
}

/// One entry of the device list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceEntry {
    /// Identifier the server uses to select the device on the data channels.
    pub device_id: u32,
    pub device_type: AudioDeviceType,
    pub is_default: bool,
    /// NUL-terminated UTF-16 on the wire, at most [`MAX_NAME_CHARS`] code units.
    pub name: String,
    /// NUL-terminated UTF-16 on the wire, at most [`MAX_PERSISTENT_ID_CHARS`] code units.
    pub persistent_id: String,
}

impl AudioDeviceEntry {
    const NAME: &'static str = "RDPAUDIO_DEVICE_ENTRY";

    fn size(&self) -> usize {
        DEVICE_FIXED_SIZE
            + utf16z_size(self.name.encode_utf16().count())
            + utf16z_size(self.persistent_id.encode_utf16().count())
    }

    fn check_strings(&self) -> EncodeResult<()> {
        if !fits(&self.name, MAX_NAME_CHARS) {
            return Err(invalid_field_err!(
                Self::NAME,
                "name",
                "device name too long or contains NUL"
            ));
        }
        if !fits(&self.persistent_id, MAX_PERSISTENT_ID_CHARS) {
            return Err(invalid_field_err!(
                Self::NAME,
                "persistentId",
                "persistent ID too long or contains NUL"
            ));
        }
        Ok(())
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.device_id);
        dst.write_u32(self.device_type.as_u32());
        dst.write_u32(u32::from(self.is_default));
        write_utf16z(dst, &self.name);
        write_utf16z(dst, &self.persistent_id);
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: DEVICE_FIXED_SIZE);
        let device_id = src.read_u32();
        let device_type = AudioDeviceType::from_u32(src.read_u32())
            .ok_or_else(|| invalid_field_err!(Self::NAME, "deviceType", "unknown audio device type", in: src))?;
        let is_default = src.read_u32() != 0;
        let name = read_utf16z(src, Self::NAME)?;
        let persistent_id = read_utf16z(src, Self::NAME)?;
        Ok(Self {
            device_id,
            device_type,
            is_default,
            name,
            persistent_id,
        })
    }
}

/// Returns whether `value` fits a NUL-terminated field of at most `max_chars` code units before the NUL.
pub(crate) fn fits(value: &str, max_chars: usize) -> bool {
    !value.contains('\0') && value.encode_utf16().count() <= max_chars
}

/// Server to client PDU on `RDPAUDIO_DEVICE_ENUMERATOR`.
///
/// Every PDU starts with an 8-bit message type and has no length field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerDeviceEnumeratorPdu {
    /// Type 1: the directions the server can redirect.
    Capabilities(Capabilities),
    /// Type 6: the server made a listed device its default for `device_type`.
    SetDefaultDevice {
        device_type: AudioDeviceType,
        device_id: u32,
    },
}

impl ServerDeviceEnumeratorPdu {
    const NAME: &'static str = "RDPAUDIO_SERVER_DEVICE_ENUMERATOR_PDU";
}

impl Encode for ServerDeviceEnumeratorPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::Capabilities(caps) => {
                dst.write_u8(MSG_CAPABILITIES);
                caps.encode_body(dst);
            }
            Self::SetDefaultDevice { device_type, device_id } => {
                dst.write_u8(MSG_SET_DEFAULT_DEVICE);
                dst.write_u32(device_type.as_u32());
                dst.write_u32(*device_id);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        match self {
            Self::Capabilities(_) => CAPABILITIES_SIZE,
            Self::SetDefaultDevice { .. } => SET_DEFAULT_DEVICE_SIZE,
        }
    }
}

impl<'de> Decode<'de> for ServerDeviceEnumeratorPdu {
    /// Decodes one PDU.
    ///
    /// Like Windows App, the decoder checks each type against a minimum length and ignores bytes past the fields
    /// it knows.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 1);
        match src.read_u8() {
            MSG_CAPABILITIES => {
                ensure_size!(ctx: Self::NAME, in: src, size: CAPABILITIES_SIZE - 1);
                Ok(Self::Capabilities(Capabilities::decode_body(src)))
            }
            MSG_SET_DEFAULT_DEVICE => {
                ensure_size!(ctx: Self::NAME, in: src, size: SET_DEFAULT_DEVICE_SIZE - 1);
                let device_type = AudioDeviceType::from_u32(src.read_u32()).ok_or_else(
                    || invalid_field_err!(Self::NAME, "deviceType", "unknown audio device type", in: src),
                )?;
                Ok(Self::SetDefaultDevice {
                    device_type,
                    device_id: src.read_u32(),
                })
            }
            _ => Err(invalid_field_err!(Self::NAME, "msgType", "unknown device enumerator message type", in: src)),
        }
    }
}

impl DvcEncode for ServerDeviceEnumeratorPdu {}

/// Client to server PDU on `RDPAUDIO_DEVICE_ENUMERATOR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientDeviceEnumeratorPdu {
    /// Type 1: the directions the client enables.
    Capabilities(Capabilities),
    /// Type 2: the local devices, playback devices first.
    DeviceList(Vec<AudioDeviceEntry>),
}

impl ClientDeviceEnumeratorPdu {
    const NAME: &'static str = "RDPAUDIO_CLIENT_DEVICE_ENUMERATOR_PDU";
}

impl Encode for ClientDeviceEnumeratorPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if let Self::DeviceList(devices) = self {
            devices.iter().try_for_each(AudioDeviceEntry::check_strings)?;
        }
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::Capabilities(caps) => {
                dst.write_u8(MSG_CAPABILITIES);
                caps.encode_body(dst);
            }
            Self::DeviceList(devices) => {
                dst.write_u8(MSG_DEVICE_LIST);
                dst.write_u32(cast_length!("deviceCount", devices.len())?);
                devices.iter().for_each(|device| device.encode(dst));
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        match self {
            Self::Capabilities(_) => CAPABILITIES_SIZE,
            Self::DeviceList(devices) => {
                DEVICE_LIST_HEADER_SIZE + devices.iter().map(AudioDeviceEntry::size).sum::<usize>()
            }
        }
    }
}

impl<'de> Decode<'de> for ClientDeviceEnumeratorPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 1);
        match src.read_u8() {
            MSG_CAPABILITIES => {
                ensure_size!(ctx: Self::NAME, in: src, size: CAPABILITIES_SIZE - 1);
                Ok(Self::Capabilities(Capabilities::decode_body(src)))
            }
            MSG_DEVICE_LIST => {
                ensure_size!(ctx: Self::NAME, in: src, size: DEVICE_LIST_HEADER_SIZE - 1);
                let count = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
                // The smallest entry has two empty strings, so the count cannot exceed what the buffer holds.
                let smallest_entry = DEVICE_FIXED_SIZE + utf16z_size(0) + utf16z_size(0);
                let mut devices = Vec::with_capacity(count.min(src.len() / smallest_entry));
                for _ in 0..count {
                    devices.push(AudioDeviceEntry::decode(src)?);
                }
                Ok(Self::DeviceList(devices))
            }
            _ => Err(invalid_field_err!(Self::NAME, "msgType", "unknown device enumerator message type", in: src)),
        }
    }
}

impl DvcEncode for ClientDeviceEnumeratorPdu {}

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

        let lists = shared
            .endpoints
            .get_or_insert_with(|| enumerate(shared.config.playback, shared.config.capture, shared.provider.as_mut()));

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
        let mut shared = self.redirection.lock();
        let shared = &mut *shared;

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
        if !list.iter().any(|listed| listed.device_id == device_id) {
            warn!(
                ?device_type,
                device_id, "Ignoring an unknown server default audio device"
            );
            return;
        }

        for listed in list.iter_mut() {
            listed.endpoint.is_default = listed.device_id == device_id;
            if listed.endpoint.is_default {
                debug!(?device_type, device_id, "Server default audio device changed");
                shared.provider.server_default_changed(device_type, &listed.endpoint);
            }
        }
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
