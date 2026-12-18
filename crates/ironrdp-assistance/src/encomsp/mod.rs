//! Multiparty Virtual Channel Extension over the `encomsp` static virtual channel ([MS-RDPEMC]).
//!
//! [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/

use ironrdp_pdu::gcc::ChannelName;

/// Static virtual channel name from [MS-RDPEMC] section 2.1.
///
/// [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/
pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"encomsp\0");

pub mod client;
pub mod pdu;
pub mod server;
