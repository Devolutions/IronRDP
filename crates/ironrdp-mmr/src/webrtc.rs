//! WebRTC redirection envelope (`MsRdcMmrWebRtcControl`).
//!
//! WebRTC calls share the channel: the session's browser extension mirrors its WebRTC objects (media devices,
//! peer connections, tracks, data channels, audio elements and nodes) on the client, which runs them with a local
//! WebRTC stack.
//! This module decodes the envelope; the payload messages are left undecoded, with their field number, because
//! their field names could not be recovered from the binary.
//! See [`PROTOCOL.md`] for the method lists.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-mmr/PROTOCOL.md#webrtc-redirection

use alloc::vec::Vec;

use ironrdp_core::DecodeResult;

use crate::pb::{self, Message, WireValue, Writer, impl_message_codec};

/// Kind of WebRTC object a message addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WebRtcObjectType(pub i32);

impl WebRtcObjectType {
    pub const MEDIA_DEVICES: Self = Self(0);
    pub const AUDIO_ELEMENT: Self = Self(1);
    pub const RTC_PEER_CONNECTION: Self = Self(2);
    pub const MEDIA_STREAM_TRACK: Self = Self(3);
    pub const RTC_DATA_CHANNEL: Self = Self(4);
    pub const VIDEO_ELEMENT: Self = Self(5);
    pub const AUDIO_NODE: Self = Self(6);
}

/// Method of a WebRTC message: the member of the envelope's method `oneof`, with its enum value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebRtcMethod {
    /// Field 4: `MediaDevices` method, such as `GET_USER_MEDIA` (2) or `ENUMERATE_DEVICES` (4).
    MediaDevices(i32),
    /// Field 5: media element method, such as `PLAY` (1) or `SET_ATTRIBUTE` (4).
    MediaElement(i32),
    /// Field 6: `RTCPeerConnection` method, 0 through 40.
    PeerConnection(i32),
    /// Field 27: `MediaStreamTrack` method, 0 through 6.
    MediaStreamTrack(i32),
    /// Field 30: `RTCDataChannel` method, 0 through 6.
    DataChannel(i32),
    /// Field 44: audio node method, 0 through 16.
    AudioNode(i32),
}

impl WebRtcMethod {
    fn field(self) -> u32 {
        match self {
            Self::MediaDevices(_) => 4,
            Self::MediaElement(_) => 5,
            Self::PeerConnection(_) => 6,
            Self::MediaStreamTrack(_) => 27,
            Self::DataChannel(_) => 30,
            Self::AudioNode(_) => 44,
        }
    }

    fn value(self) -> i32 {
        match self {
            Self::MediaDevices(v)
            | Self::MediaElement(v)
            | Self::PeerConnection(v)
            | Self::MediaStreamTrack(v)
            | Self::DataChannel(v)
            | Self::AudioNode(v) => v,
        }
    }
}

/// Payload of a WebRTC message: the member of the envelope's payload `oneof`.
#[derive(Debug, Clone, PartialEq)]
pub enum WebRtcPayload {
    /// A message (fields 7 to 25, 29, 33 to 38, 40 to 43, 45, 47 to 49 and 51 to 55) or a string (fields 28 and 31),
    /// left undecoded.
    Bytes { field: u32, value: Vec<u8> },
    /// A double (fields 32 and 50).
    Double { field: u32, value: f64 },
    /// A uint32 (fields 39, 46 and 52).
    Uint32 { field: u32, value: u32 },
}

impl WebRtcPayload {
    const DOUBLE_FIELDS: [u32; 2] = [32, 50];
    const UINT32_FIELDS: [u32; 3] = [39, 46, 52];
    const METHOD_FIELDS: [u32; 6] = [4, 5, 6, 27, 30, 44];

    fn is_payload_field(number: u32) -> bool {
        (7..=55).contains(&number) && number != 26 && !Self::METHOD_FIELDS.contains(&number)
    }

    fn field(&self) -> u32 {
        match self {
            Self::Bytes { field, .. } | Self::Double { field, .. } | Self::Uint32 { field, .. } => *field,
        }
    }
}

/// WebRTC redirection message (`MsRdcMmrWebRtcControl`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WebRtcControl {
    pub object_type: Option<WebRtcObjectType>,
    /// Field 2: the client echoes it unchanged in its answer; its meaning beyond that was not recovered.
    pub field_2: Option<i64>,
    /// Field 3: status of an answer, 0 for success.
    pub status: Option<i32>,
    pub method: Option<WebRtcMethod>,
    pub payload: Option<WebRtcPayload>,
    /// Field 26: a string whose meaning was not recovered.
    pub field_26: Option<Vec<u8>>,
}

impl Message for WebRtcControl {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.object_type.map(|v| v.0));
        w.int64(2, self.field_2);
        w.int32(3, self.status);
        // Protobuf writes fields in number order; the method and payload `oneof`s interleave with field 26.
        // The sort is stable, so a payload numbered as the method or as field 26 comes after it.
        // A payload numbered outside the envelope's fields 4 to 55 is not written.
        let mut slots = [
            self.method.map(|m| (m.field(), Slot::Method(m.value()))),
            self.field_26.as_deref().map(|value| (26, Slot::Field26(value))),
            self.payload
                .as_ref()
                .filter(|payload| (4..=55).contains(&payload.field()))
                .map(|payload| (payload.field(), Slot::Payload(payload))),
        ];
        slots.sort_by_key(|slot| slot.as_ref().map(|(number, _)| *number));
        for (number, slot) in slots.into_iter().flatten() {
            match slot {
                Slot::Method(value) => w.int32(number, Some(value)),
                Slot::Field26(value) => w.bytes(number, Some(value)),
                Slot::Payload(WebRtcPayload::Bytes { value, .. }) => w.bytes(number, Some(value)),
                Slot::Payload(WebRtcPayload::Double { value, .. }) => w.double(number, Some(*value)),
                Slot::Payload(WebRtcPayload::Uint32 { value, .. }) => w.uint32(number, Some(*value)),
            }
        }

        enum Slot<'a> {
            Method(i32),
            Field26(&'a [u8]),
            Payload(&'a WebRtcPayload),
        }
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.object_type = Some(WebRtcObjectType(value.as_i32("object_type")?)),
            2 => self.field_2 = Some(value.as_i64("field_2")?),
            3 => self.status = Some(value.as_i32("status")?),
            4 => self.method = Some(WebRtcMethod::MediaDevices(value.as_i32("method")?)),
            5 => self.method = Some(WebRtcMethod::MediaElement(value.as_i32("method")?)),
            6 => self.method = Some(WebRtcMethod::PeerConnection(value.as_i32("method")?)),
            27 => self.method = Some(WebRtcMethod::MediaStreamTrack(value.as_i32("method")?)),
            30 => self.method = Some(WebRtcMethod::DataChannel(value.as_i32("method")?)),
            44 => self.method = Some(WebRtcMethod::AudioNode(value.as_i32("method")?)),
            26 => self.field_26 = Some(pb::raw_field(value, "field_26")?),
            n if WebRtcPayload::DOUBLE_FIELDS.contains(&n) => {
                self.payload = Some(WebRtcPayload::Double {
                    field: n,
                    value: value.as_f64("payload")?,
                });
            }
            n if WebRtcPayload::UINT32_FIELDS.contains(&n) => {
                self.payload = Some(WebRtcPayload::Uint32 {
                    field: n,
                    value: value.as_u32("payload")?,
                });
            }
            n if WebRtcPayload::is_payload_field(n) => {
                self.payload = Some(WebRtcPayload::Bytes {
                    field: n,
                    value: pb::raw_field(value, "payload")?,
                });
            }
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(WebRtcControl, "MMR_WEBRTC_CONTROL");
