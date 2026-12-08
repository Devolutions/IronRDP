#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

use ironrdp_pdu::gcc::ChannelName;

/// Static virtual channel name from [MS-RDPEMC] section 2.1.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"encomsp\0");

pub mod client;
pub mod pdu;
pub mod server;
