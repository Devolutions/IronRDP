//! Audio output data channel.
//!
//! Each `RDPAUDIO_OUTPUT_DATA` channel carries the audio output protocol of [MS-RDPEA] for one playback stream,
//! plus a message that routes the stream to one of the playback devices the client listed.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpaudio/PROTOCOL.md#output-data-channel

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "RDPAUDIO_OUTPUT_DATA";

/// `msgType` of [`SetPlaybackDevicePdu`], next to the [MS-RDPEA] message types.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
pub const MSG_SET_PLAYBACK_DEVICE: u8 = 0x0E;

const HEADER_SIZE: usize = 1 /* msgType */ + 1 /* bPad */ + 2 /* BodySize */;
const BODY_SIZE: u16 = 4 /* deviceId */;

/// Shortest payload Windows App processes on this channel.
#[cfg(feature = "std")]
const MIN_PAYLOAD_SIZE: usize = HEADER_SIZE;

/// Server to client: play this channel's audio on a listed playback device.
///
/// The PDU starts with the [MS-RDPEA] `SNDPROLOG` header.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetPlaybackDevicePdu {
    /// A playback `deviceId` from the client's device list.
    pub device_id: u32,
}

impl SetPlaybackDevicePdu {
    const NAME: &'static str = "RDPAUDIO_SET_PLAYBACK_DEVICE_PDU";
}

impl Encode for SetPlaybackDevicePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(MSG_SET_PLAYBACK_DEVICE);
        dst.write_u8(0);
        dst.write_u16(BODY_SIZE);
        dst.write_u32(self.device_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + usize::from(BODY_SIZE)
    }
}

impl<'de> Decode<'de> for SetPlaybackDevicePdu {
    /// Decodes one PDU and consumes `BodySize` bytes after the header.
    ///
    /// Like Windows App, the decoder ignores `bPad` and requires a body of at least 4 bytes.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let msg_type = src.read_u8();
        if msg_type != MSG_SET_PLAYBACK_DEVICE {
            return Err(invalid_field_err!(Self::NAME, "msgType", "not a set playback device PDU", in: src));
        }
        let _pad = src.read_u8();
        let body_size = usize::from(src.read_u16());
        if body_size < usize::from(BODY_SIZE) {
            return Err(invalid_field_err!(Self::NAME, "BodySize", "body too short for a device ID", in: src));
        }
        ensure_size!(ctx: Self::NAME, in: src, size: body_size);
        let mut body = ReadCursor::new(src.read_slice(body_size));
        Ok(Self {
            device_id: body.read_u32(),
        })
    }
}

impl DvcEncode for SetPlaybackDevicePdu {}

#[cfg(feature = "std")]
mod client;

#[cfg(feature = "std")]
pub use client::{AudioOutputDataClient, PlaybackEndpoint};
