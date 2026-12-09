//! Multiparty Virtual Channel Extension over the `encomsp` static virtual channel ([MS-RDPEMC]).
//!
//! [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/

use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_svc::{ChannelFlags, SvcEncode, SvcMessage};

/// Static virtual channel name from [MS-RDPEMC] section 2.1.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"encomsp\0");

pub mod client;
pub mod pdu;
pub mod server;

/// The options FreeRDP's client registers the channel with.
pub const CHANNEL_OPTIONS: ChannelOptions = ChannelOptions::INITIALIZED
    .union(ChannelOptions::ENCRYPT_RDP)
    .union(ChannelOptions::COMPRESS_RDP)
    .union(ChannelOptions::SHOW_PROTOCOL);

/// Wraps a message for the channel.
///
/// The channel is defined with `CHANNEL_OPTION_SHOW_PROTOCOL` ([`CHANNEL_OPTIONS`]), so every chunk carries
/// `CHANNEL_FLAG_SHOW_PROTOCOL` ([MS-RDPBCGR] 3.1.5.2.1).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn message<T: SvcEncode + 'static>(pdu: T) -> SvcMessage {
    SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL)
}
