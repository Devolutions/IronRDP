#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

/// Dynamic virtual channel name from [2.1] Transport.
///
/// [2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpev/
pub const CHANNEL_NAME: &str = "TSMF";

pub mod client;
pub mod h264;
pub mod pdu;

pub use client::{
    AllocatorProperties, ChannelMessages, ClientCapabilities, MediaHandler, PendingMessages, TsmfClient, TsmfSession,
};
