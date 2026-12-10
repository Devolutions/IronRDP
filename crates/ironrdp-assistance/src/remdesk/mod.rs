//! Remote Assistance session initialization over the `remdesk` static virtual channel ([MS-RA]).
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/

use alloc::vec::Vec;

use ironrdp_core::{DecodeErrorKind, decode};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::{PduResult, decode_err};
use ironrdp_svc::SvcMessage;
use tracing::debug;

/// Static virtual channel name that carries Remote Assistance session initialization, from [MS-RA] 2.1 "Transport".
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"remdesk\0");

/// Name of the session initialization channel inside a Remote Assistance packet, from [MS-RA] 2.2.1.2 "REMOTEDESKTOP_CTL_PACKETHEADER".
///
/// Control messages carry this name in their packet header even when the static `remdesk` channel transports them.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub const CTL_CHANNEL_NAME: &str = "RC_CTL";

pub mod client;
pub mod pdu;
pub mod server;

pub use client::{RemdeskClient, RemdeskClientConfig, RemdeskClientHandler, RemdeskClientState};
pub use pdu::{RaErrorCode, RaProtocolVersion, RemdeskPdu};
pub use server::{RemdeskServer, RemdeskServerHandler};

/// Wraps a control message for the channel.
fn ctl_message(ctl: pdu::CtlPdu) -> SvcMessage {
    crate::channel_message(RemdeskPdu::Ctl(ctl))
}

/// Decodes a packet the peer sent.
///
/// A packet whose `msgType` this crate does not know is skipped, as the `encomsp` processors skip unknown orders,
/// and any other packet that does not decode fails.
fn decode_packet(payload: &[u8]) -> PduResult<Option<RemdeskPdu>> {
    match decode(payload) {
        Ok(pdu) => Ok(Some(pdu)),
        Err(error) if matches!(error.kind(), DecodeErrorKind::UnsupportedValue { name: "msgType", .. }) => {
            debug!(%error, "Ignoring an unknown Remote Assistance message");
            Ok(None)
        }
        Err(error) => Err(decode_err!(error)),
    }
}

/// One end of the channel, as [`process_packet`] drives it.
trait Endpoint {
    /// Handles a control message and returns the replies to send.
    fn on_ctl(&mut self, ctl: pdu::CtlPdu) -> Vec<pdu::CtlPdu>;

    /// Hands a packet of another Remote Assistance channel to the handler.
    fn on_other(&mut self, packet: &pdu::OtherChannelPacket);
}

/// Processes a packet the peer sent, as both ends do.
fn process_packet(endpoint: &mut impl Endpoint, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
    let Some(pdu) = decode_packet(payload)? else {
        return Ok(Vec::new());
    };
    let responses = match pdu {
        RemdeskPdu::Ctl(ctl) => endpoint.on_ctl(ctl),
        RemdeskPdu::Other(packet) => {
            endpoint.on_other(&packet);
            Vec::new()
        }
    };
    Ok(responses.into_iter().map(ctl_message).collect())
}
