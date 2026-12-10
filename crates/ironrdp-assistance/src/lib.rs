#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

use ironrdp_pdu::gcc::ChannelOptions;
use ironrdp_svc::{ChannelFlags, SvcEncode, SvcMessage};

mod crypto;
pub mod encomsp;
pub mod invitation;
pub mod remdesk;

/// The options FreeRDP registers the `remdesk` and `encomsp` channels with, which the processors of both ends report.
const CHANNEL_OPTIONS: ChannelOptions = ChannelOptions::INITIALIZED
    .union(ChannelOptions::ENCRYPT_RDP)
    .union(ChannelOptions::COMPRESS_RDP)
    .union(ChannelOptions::SHOW_PROTOCOL);

/// Wraps a message for the `remdesk` or `encomsp` channel.
///
/// Both channels are defined with `CHANNEL_OPTION_SHOW_PROTOCOL` ([`CHANNEL_OPTIONS`]), so every chunk carries
/// `CHANNEL_FLAG_SHOW_PROTOCOL` ([MS-RDPBCGR] 3.1.5.2.1).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn channel_message<T: SvcEncode + 'static>(pdu: T) -> SvcMessage {
    SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL)
}
