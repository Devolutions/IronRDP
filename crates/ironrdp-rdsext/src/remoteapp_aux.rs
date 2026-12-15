//! RemoteApp auxiliary redirection channel.
//!
//! A companion of the RemoteApp graphics redirection channel, through which the session host asks the client to
//! raise the priority of desktop composition and describes ink surfaces and window DPI for redirected RemoteApp
//! windows.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#remoteapp-auxiliary-redirection

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::RemoteAppAuxRedirection";

/// The only capabilities version the client sends and the server accepts.
pub const CAPS_VERSION_1: u16 = 1;

/// Size of the opaque parameters of a create super wet ink PDU.
pub const SUPER_WET_INK_PARAMETERS_SIZE: usize = 56;

const HEADER_SIZE: usize = 4 /* PduType */ + 4 /* PduLength */;
const CAPS_SIZE: usize = 2 /* Version */;
const ERROR_SIZE: usize = 4 /* ErrorCode */;
const WINDOW_SIZE: usize = 8 /* Window */;
const DPI_SIZE: usize = 4 /* Dpi */;
const ENABLE_MMCSS_SIZE: usize = 4 /* Enable */;

const PDU_TYPE_CAPS: u32 = 0x0000_0001;
const PDU_TYPE_ERROR: u32 = 0x0000_0002;
const PDU_TYPE_CREATE_SUPER_WET_INK: u32 = 0x0000_0003;
const PDU_TYPE_DESTROY_SUPER_WET_INK: u32 = 0x0000_0004;
const PDU_TYPE_COMPOSITION_WINDOW_DPI: u32 = 0x0000_0005;
const PDU_TYPE_ENABLE_MMCSS: u32 = 0x0000_0006;

/// RemoteApp auxiliary redirection PDU.
///
/// Every PDU starts with a 32-bit type and a 32-bit length that counts the whole PDU, header included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAppAuxPdu {
    /// Client to server: the client's capabilities version, sent when the channel opens.
    Caps { version: u16 },
    /// Server to client: an HRESULT describing a failure on the server.
    Error { error_code: u32 },
    /// Server to client: an ink surface to create for a redirected window.
    ///
    /// `window` is the server's handle of the window.
    /// The parameters are two GUIDs and six 32-bit values whose meanings were not determined; see `PROTOCOL.md`.
    CreateSuperWetInk {
        window: u64,
        parameters: [u8; SUPER_WET_INK_PARAMETERS_SIZE],
    },
    /// Server to client: the ink surface of a redirected window is gone.
    DestroySuperWetInk { window: u64 },
    /// Server to client: the DPI of a redirected window's composition.
    CompositionWindowDpi { window: u64, dpi: u32 },
    /// Server to client: whether the client raises the priority of desktop composition.
    ///
    /// Windows enables it only for the value 1.
    EnableMmcss { enable: u32 },
}

impl RemoteAppAuxPdu {
    const NAME: &'static str = "RDPXREMOTEAPPAUXREDIRECTION_PDU";

    /// Creates the capabilities PDU the Windows client sends.
    pub fn caps() -> Self {
        Self::Caps {
            version: CAPS_VERSION_1,
        }
    }

    fn pdu_type(&self) -> u32 {
        match self {
            Self::Caps { .. } => PDU_TYPE_CAPS,
            Self::Error { .. } => PDU_TYPE_ERROR,
            Self::CreateSuperWetInk { .. } => PDU_TYPE_CREATE_SUPER_WET_INK,
            Self::DestroySuperWetInk { .. } => PDU_TYPE_DESTROY_SUPER_WET_INK,
            Self::CompositionWindowDpi { .. } => PDU_TYPE_COMPOSITION_WINDOW_DPI,
            Self::EnableMmcss { .. } => PDU_TYPE_ENABLE_MMCSS,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::Caps { .. } => CAPS_SIZE,
            Self::Error { .. } => ERROR_SIZE,
            Self::CreateSuperWetInk { .. } => WINDOW_SIZE + SUPER_WET_INK_PARAMETERS_SIZE,
            Self::DestroySuperWetInk { .. } => WINDOW_SIZE,
            Self::CompositionWindowDpi { .. } => WINDOW_SIZE + DPI_SIZE,
            Self::EnableMmcss { .. } => ENABLE_MMCSS_SIZE,
        }
    }
}

impl Encode for RemoteAppAuxPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.pdu_type());
        dst.write_u32(cast_length!("pduLength", self.size())?);
        match self {
            Self::Caps { version } => dst.write_u16(*version),
            Self::Error { error_code } => dst.write_u32(*error_code),
            Self::CreateSuperWetInk { window, parameters } => {
                dst.write_u64(*window);
                dst.write_slice(parameters);
            }
            Self::DestroySuperWetInk { window } => dst.write_u64(*window),
            Self::CompositionWindowDpi { window, dpi } => {
                dst.write_u64(*window);
                dst.write_u32(*dpi);
            }
            Self::EnableMmcss { enable } => dst.write_u32(*enable),
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + self.body_size()
    }
}

impl<'de> Decode<'de> for RemoteAppAuxPdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like the Windows client and server, the decoder checks each PDU type against a minimum length and ignores bytes
    /// past the fields it knows.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: HEADER_SIZE);
        let pdu_type = src.read_u32();
        let pdu_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        if !(HEADER_SIZE <= pdu_length && pdu_length - HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                Self::NAME,
                "pduLength",
                "PDU length does not fit its payload",
                in: src
            ));
        }
        let mut body = ReadCursor::new(src.read_slice(pdu_length - HEADER_SIZE));

        match pdu_type {
            PDU_TYPE_CAPS => {
                ensure_size!(ctx: Self::NAME, in: body, size: CAPS_SIZE);
                Ok(Self::Caps {
                    version: body.read_u16(),
                })
            }
            PDU_TYPE_ERROR => {
                ensure_size!(ctx: Self::NAME, in: body, size: ERROR_SIZE);
                Ok(Self::Error {
                    error_code: body.read_u32(),
                })
            }
            PDU_TYPE_CREATE_SUPER_WET_INK => {
                ensure_size!(ctx: Self::NAME, in: body, size: WINDOW_SIZE + SUPER_WET_INK_PARAMETERS_SIZE);
                Ok(Self::CreateSuperWetInk {
                    window: body.read_u64(),
                    parameters: body.read_array(),
                })
            }
            PDU_TYPE_DESTROY_SUPER_WET_INK => {
                ensure_size!(ctx: Self::NAME, in: body, size: WINDOW_SIZE);
                Ok(Self::DestroySuperWetInk {
                    window: body.read_u64(),
                })
            }
            PDU_TYPE_COMPOSITION_WINDOW_DPI => {
                ensure_size!(ctx: Self::NAME, in: body, size: WINDOW_SIZE + DPI_SIZE);
                Ok(Self::CompositionWindowDpi {
                    window: body.read_u64(),
                    dpi: body.read_u32(),
                })
            }
            PDU_TYPE_ENABLE_MMCSS => {
                ensure_size!(ctx: Self::NAME, in: body, size: ENABLE_MMCSS_SIZE);
                Ok(Self::EnableMmcss {
                    enable: body.read_u32(),
                })
            }
            _ => Err(invalid_field_err!(
                Self::NAME,
                "pduType",
                "unknown RemoteApp auxiliary redirection PDU type",
                in: src
            )),
        }
    }
}

impl DvcEncode for RemoteAppAuxPdu {}

/// Host behavior for the RemoteApp auxiliary redirection channel.
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait RemoteAppAuxHandler: Send {
    /// The session host asks the client to raise (`true`) or restore (`false`) the priority of desktop composition.
    ///
    /// On Windows, the Windows client calls `DwmEnableMMCSS`.
    /// Closing the channel while raised reports `false`.
    fn set_mmcss(&mut self, enabled: bool);

    /// The session host created an ink surface for the redirected window `window`.
    ///
    /// The Windows client does not handle this PDU; the parameters are kept as bytes because their meanings were not
    /// determined.
    fn super_wet_ink_created(&mut self, window: u64, parameters: &[u8; SUPER_WET_INK_PARAMETERS_SIZE]) {
        let _ = (window, parameters);
    }

    /// The session host destroyed the ink surface of the redirected window `window`.
    ///
    /// The Windows client does not handle this PDU.
    fn super_wet_ink_destroyed(&mut self, window: u64) {
        let _ = window;
    }
}

/// Client processor for `Microsoft::Windows::RDS::RemoteAppAuxRedirection`.
///
/// The Windows client accepts the channel only in RemoteApp sessions that use RemoteApp graphics redirection, so an
/// embedder registers it only for those sessions.
pub struct RemoteAppAuxClient {
    handler: Box<dyn RemoteAppAuxHandler>,
    /// Whether the handler was last told to raise the priority of desktop composition.
    mmcss: bool,
}

impl core::fmt::Debug for RemoteAppAuxClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RemoteAppAuxClient")
            .field("mmcss", &self.mmcss)
            .finish_non_exhaustive()
    }
}

impl RemoteAppAuxClient {
    pub fn new(handler: Box<dyn RemoteAppAuxHandler>) -> Self {
        Self { handler, mmcss: false }
    }

    fn restore_mmcss(&mut self) {
        if self.mmcss {
            self.mmcss = false;
            self.handler.set_mmcss(false);
        }
    }
}

impl_as_any!(RemoteAppAuxClient);

impl DvcProcessor for RemoteAppAuxClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "RemoteApp auxiliary redirection channel started");
        Ok(vec![Box::new(RemoteAppAuxPdu::caps())])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // The Windows client drops the connection on a malformed PDU and on any PDU other than enable MMCSS;
        // this processor ignores them instead.
        let pdu: RemoteAppAuxPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed RemoteApp auxiliary redirection PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            RemoteAppAuxPdu::EnableMmcss { enable } => {
                let enabled = enable == 1;
                debug!(enabled, "Session host changed the desktop composition priority");
                self.mmcss = enabled;
                self.handler.set_mmcss(enabled);
            }
            RemoteAppAuxPdu::CreateSuperWetInk { window, parameters } => {
                self.handler.super_wet_ink_created(window, &parameters);
            }
            RemoteAppAuxPdu::DestroySuperWetInk { window } => {
                self.handler.super_wet_ink_destroyed(window);
            }
            RemoteAppAuxPdu::Error { error_code } => {
                warn!(
                    error_code = format_args!("{error_code:#010X}"),
                    "RemoteApp auxiliary redirection server error"
                );
            }
            other => {
                debug!(pdu = ?other, "Ignoring an unsupported RemoteApp auxiliary redirection PDU");
            }
        }
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("RemoteApp auxiliary redirection channel closed");
        self.restore_mmcss();
    }
}

impl DvcClientProcessor for RemoteAppAuxClient {}
