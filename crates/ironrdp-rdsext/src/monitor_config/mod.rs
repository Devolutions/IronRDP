//! Monitor configuration channel.
//!
//! The client describes its physical monitors to the server: identity, supported modes, scale, physical size, and,
//! under the extended capability version, EDID and HDR properties.
//! This complements `Microsoft::Windows::RDS::DisplayControl` (MS-RDPEDISP), which only asks the server to resize
//! the session's monitor layout; Windows App opens both channels from the same plugin configuration.
//! The processor negotiates the capability version and frames the monitor records that a caller-supplied
//! [`MonitorConfigHandler`](client::MonitorConfigHandler) provides.

/// Dynamic virtual channel name of monitor configuration.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::MonitorConfiguration";

pub mod client;
pub mod pdu;
