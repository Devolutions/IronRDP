//! Audio input data channel.
//!
//! Each `RDPAUDIO_INPUT_DATA` channel carries the audio input protocol of [MS-RDPEAI] for one capture stream,
//! plus a message that binds the stream to one of the capture devices the client listed.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpaudio/PROTOCOL.md#input-data-channel

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "RDPAUDIO_INPUT_DATA";

/// `MessageId` of [`SetCaptureDevicePdu`], next to the [MS-RDPEAI] message IDs.
///
/// [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5
pub const MSG_SET_CAPTURE_DEVICE: u8 = 0x08;

const SET_CAPTURE_DEVICE_SIZE: usize = 1 /* MessageId */ + 4 /* deviceId */;

/// Server to client: capture this channel's audio from a listed capture device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetCaptureDevicePdu {
    /// A capture `deviceId` from the client's device list.
    pub device_id: u32,
}

impl SetCaptureDevicePdu {
    const NAME: &'static str = "RDPAUDIO_SET_CAPTURE_DEVICE_PDU";
}

impl Encode for SetCaptureDevicePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(MSG_SET_CAPTURE_DEVICE);
        dst.write_u32(self.device_id);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        SET_CAPTURE_DEVICE_SIZE
    }
}

impl<'de> Decode<'de> for SetCaptureDevicePdu {
    /// Decodes one PDU, ignoring bytes past the device ID as Windows App does.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: SET_CAPTURE_DEVICE_SIZE);
        if src.read_u8() != MSG_SET_CAPTURE_DEVICE {
            return Err(invalid_field_err!(Self::NAME, "MessageId", "not a set capture device PDU", in: src));
        }
        Ok(Self {
            device_id: src.read_u32(),
        })
    }
}

impl DvcEncode for SetCaptureDevicePdu {}

#[cfg(feature = "std")]
mod client;

#[cfg(feature = "std")]
pub use client::{AudioInputDataClient, CaptureEndpoint};
