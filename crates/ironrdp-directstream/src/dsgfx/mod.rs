//! Client side of `Microsoft::Windows::RDS::DsGfx`, the dynamic virtual channel that signals graphics streams delivered
//! over DirectStream media channels.
//!
//! The channel carries capability negotiation, stream lifetime, and geometry; the video of each stream arrives over the
//! media channel its stream create PDU names (see [`crate::media`]).

pub mod client;
pub mod pdu;

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::DsGfx";
