#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod bridge;
pub mod conctrl;
pub mod connection;
pub mod containment;
pub mod fec;
pub mod fin;
pub mod handshake;
pub mod heartbeat;
pub mod keepalive;
pub mod mux;
pub mod orchestration;
pub mod prober;
pub mod rate_controller;
pub mod rate_init;
pub mod raw_udp;
pub mod rendezvous;
pub mod rtp;
pub mod sequencer;
pub mod side_connection;
pub mod side_stream;
pub mod signaling;
pub mod smiles;
#[cfg(feature = "srtp")]
pub mod srtp_filter;
pub mod stream_header;
pub mod urcp;

#[cfg(feature = "srtp")]
pub use ironrdp_srtp as srtp;

pub use self::connection::{ChannelId, ConnectionConfig, Event, NanoConnection, NanoError, Role};
pub use self::rtp::PayloadType;
pub use self::sequencer::DeliveryMode;
