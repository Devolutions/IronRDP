//! Expected bytes and behavior come from the Windows App 2.0.1747.0 client, the only implementation of the Nano
//! transport stack, as `crates/ironrdp-rdpnano/PROTOCOL.md` records it, and from RFC 3550 for the RTP framing, RFC 3711 and RFC 7714 for SRTP, and RFC 1071 for the stream checksum.

mod bridge;
mod close_and_integrity;
mod codecs;
mod conctrl;
mod connection;
mod loopback;
mod policy;
mod raw_udp;
mod rendezvous;
mod side_connection;
mod side_path;
mod side_transport;
mod srtp;
mod urcp;
