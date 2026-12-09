//! Remote Assistance session initialization over the `remdesk` static virtual channel ([MS-RA]).
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/

/// Static virtual channel name that carries Remote Assistance session initialization, from [MS-RA] 2.1 "Transport".
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub const CHANNEL_NAME: &str = "remdesk";

/// Name of the session initialization channel inside a Remote Assistance packet, from [MS-RA] 2.2.1.2 "REMOTEDESKTOP_CTL_PACKETHEADER".
///
/// Control messages carry this name in their packet header even when the static `remdesk` channel transports them.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub const CTL_CHANNEL_NAME: &str = "RC_CTL";

use ironrdp_svc::{ChannelFlags, SvcMessage};

pub mod client;
pub mod pdu;
pub mod server;

pub use client::{RemdeskClient, RemdeskClientConfig, RemdeskClientHandler, RemdeskClientState};
pub use pdu::{RaErrorCode, RaProtocolVersion, RemdeskPdu};
pub use server::{RemdeskServer, RemdeskServerHandler};

/// Wraps a control message for the channel.
///
/// Both ends define the channel with `CHANNEL_OPTION_SHOW_PROTOCOL`, as FreeRDP does, so every chunk carries
/// `CHANNEL_FLAG_SHOW_PROTOCOL` ([MS-RDPBCGR] 3.1.5.2.1).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn ctl_message(ctl: pdu::CtlPdu) -> SvcMessage {
    SvcMessage::from(RemdeskPdu::Ctl(ctl)).with_flags(ChannelFlags::SHOW_PROTOCOL)
}
