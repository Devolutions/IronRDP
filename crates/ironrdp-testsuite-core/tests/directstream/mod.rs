//! Expected fields and behavior come from the Windows App 2.0.1747.0 client, as
//! `crates/ironrdp-directstream/PROTOCOL.md` records it.

mod dsgfx;
mod media;
mod ngc;
mod orchestration;
mod pin;
mod sdp;
mod session;
mod trouter;
mod video;
mod xdata;

/// Stand-in for a DER certificate: pinning compares bytes and never parses them.
const SERVER_CERTIFICATE: &[u8] = b"\x30\x82server-certificate";
