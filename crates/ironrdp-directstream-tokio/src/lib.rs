#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

mod connect;
mod data_channel;
mod dtls;
mod media;
mod rtp_channel;
mod signaling;
mod termination;

pub use connect::{
    ConnectFailure, ConnectOptions, DirectStreamConnection, PendingAnswer, SessionAnswer, Signaling,
    StartSessionRequest, connect_session,
};
pub use data_channel::{DataChannel, open_data_channel};
pub use dtls::{DatagramTransport, DtlsAssociation, DtlsIdentity, Role, SrtpKeys, establish};
pub use ironrdp_rdpeudp_tokio::IceServerConfig;
pub use media::{VideoDecoder, VideoStream, spawn_video_receiver};
pub use rtp_channel::{RtpDataParams, open_rtp_data_channel};
pub use signaling::{BoxFuture, Ic3Config, Ic3Signaling, StreamConnector, TokenSource, WebSocketStreamIo};
pub use termination::{SessionChannel, SessionTerminated, SessionTermination, SessionTerminator, session_termination};
