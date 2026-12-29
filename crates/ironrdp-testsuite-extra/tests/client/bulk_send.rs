//! Bulk static virtual channel data sent between everything else by the active session loop.

use core::any::TypeId;
use core::time::Duration;
use std::borrow::Cow;

use ironrdp::cliprdr::CliprdrClient;
use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_connector::ConnectionResult;
use ironrdp_connector::connection_activation::ConnectionActivationFactory;
use ironrdp_core::{Decode as _, ReadCursor, decode, encode_vec};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_dvc::pdu::{
    CapabilitiesRequestPdu, CapsVersion, CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu,
    SoftSyncChannelList, SoftSyncRequestPdu, SoftSyncTunnelType,
};
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::mcs::{SendDataIndication, SendDataRequest};
use ironrdp_pdu::rdp::capability_sets::{DemandActive, InputFlags, MajorPlatformType, ServerDemandActive};
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::finalization_messages::FontPdu;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ServerDeactivateAll, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu,
    StreamPriority,
};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpeudp_tokio::{TunnelMessage, UdpTransport};
use ironrdp_session::SessionResult;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::sync::{mpsc, watch};

const USER_CHANNEL: u16 = 1002;
const IO_CHANNEL: u16 = 1003;
const DRDYNVC: u16 = 1004;
const CLIPRDR: u16 = 1005;
/// What the transport accepts before the server reads it.
const TRANSPORT_BUFFER: usize = 5000;

#[derive(Debug, PartialEq, Eq)]
enum Received {
    Input,
    /// A message of a static channel, once its last chunk arrived.
    Message(u16, Vec<u8>),
    /// A PDU of the I/O channel.
    Io,
}

/// The server's end of the connection.
struct Peer {
    stream: DuplexStream,
    buffer: Vec<u8>,
    read: usize,
    unfinished: Vec<(u16, Vec<u8>)>,
    received: Vec<Received>,
}

impl Peer {
    /// Reads at most `limit` bytes, and fails on anything that is not a sequence of whole PDUs whose channel chunks
    /// follow [MS-RDPBCGR] 3.1.5.2.2.1, "Reassembly of Virtual Channel Data".
    async fn read(&mut self, limit: usize) -> usize {
        let mut bytes = vec![0; limit];
        let count = self.stream.read(&mut bytes).await.unwrap();
        self.read += count;
        self.buffer.extend_from_slice(&bytes[..count]);
        while let Some(pdu) = ironrdp_pdu::find_size(&self.buffer).expect("the start of a PDU") {
            if self.buffer.len() < pdu.length {
                break;
            }
            let frame: Vec<u8> = self.buffer.drain(..pdu.length).collect();
            if pdu.action == Action::FastPath {
                self.received.push(Received::Input);
                continue;
            }
            let request = decode::<X224<SendDataRequest<'_>>>(&frame).unwrap().0;
            if request.channel_id == IO_CHANNEL {
                self.received.push(Received::Io);
                continue;
            }
            let mut src = ReadCursor::new(&request.user_data);
            let header = ChannelPduHeader::decode(&mut src).unwrap();
            let position = self.unfinished.iter().position(|(id, _)| *id == request.channel_id);
            assert_eq!(
                position.is_none(),
                header.flags.contains(ChannelControlFlags::FLAG_FIRST),
                "messages of channel {} are mixed",
                request.channel_id
            );
            let position = position.unwrap_or_else(|| {
                self.unfinished.push((request.channel_id, Vec::new()));
                self.unfinished.len() - 1
            });
            self.unfinished[position].1.extend_from_slice(src.remaining());
            if header.flags.contains(ChannelControlFlags::FLAG_LAST) {
                let (id, message) = self.unfinished.remove(position);
                assert_eq!(message.len(), usize::try_from(header.length).unwrap());
                self.received.push(Received::Message(id, message));
            }
        }
        count
    }

    fn messages(&self, channel: u16) -> Vec<&[u8]> {
        let messages = self.received.iter().filter_map(|received| match received {
            Received::Message(id, message) if *id == channel => Some(message.as_slice()),
            _ => None,
        });
        messages.collect()
    }

    async fn send_dynamic(&mut self, pdu: DrdynvcServerPdu) {
        let pdu = encode_vec(&pdu).unwrap();
        let mut user_data = encode_vec(&ChannelPduHeader {
            length: u32::try_from(pdu.len()).unwrap(),
            flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        })
        .unwrap();
        user_data.extend(pdu);
        let frame = encode_vec(&X224(SendDataIndication {
            initiator_id: USER_CHANNEL,
            channel_id: DRDYNVC,
            user_data: Cow::Owned(user_data),
        }))
        .unwrap();
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn send(&mut self, share_control_pdu: ShareControlPdu) {
        let user_data = encode_vec(&ShareControlHeader {
            share_control_pdu,
            pdu_source: USER_CHANNEL,
            share_id: 0x103ea,
        })
        .unwrap();
        let frame = encode_vec(&X224(SendDataIndication {
            initiator_id: USER_CHANNEL,
            channel_id: IO_CHANNEL,
            user_data: Cow::Owned(user_data),
        }))
        .unwrap();
        self.stream.write_all(&frame).await.unwrap();
    }
}

fn connection() -> ConnectionResult {
    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("bulk.invalid", 3389))
        .with_username("user")
        .with_password(String::new())
        .with_client_build(1)
        .with_client_dir(r"C:\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .build()
        .unwrap();
    let mut connector = ironrdp_client::__test_build_connector_with_clipboard(
        &config,
        ironrdp_cliprdr_native::StubClipboard::new().backend_factory(),
    )
    .unwrap();
    let channels = &mut connector.static_channels;
    channels.attach_channel_id(TypeId::of::<DrdynvcClient>(), DRDYNVC);
    channels.attach_channel_id(TypeId::of::<CliprdrClient>(), CLIPRDR);
    ConnectionResult {
        selected_protocol: ironrdp_pdu::nego::SecurityProtocol::SSL,
        kerberos_authenticated: false,
        io_channel_id: IO_CHANNEL,
        user_channel_id: USER_CHANNEL,
        message_channel_id: None,
        share_id: 0x103ea,
        static_channels: connector.static_channels,
        desktop_size: ironrdp_connector::DesktopSize { width: 128, height: 96 },
        input_flags: InputFlags::FASTPATH_INPUT,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        refresh_rect_support: false,
        suppress_output_support: false,
        window_support_level: None,
        rail_support_level: None,
        drawing_orders_color_depth: None,
        monitor_layout: None,
        network_characteristics: None,
        activation_factory: ConnectionActivationFactory::new(connector.config, IO_CHANNEL, USER_CHANNEL),
        compression_type: None,
        server_rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
    }
}

/// Runs a session against `server`, and returns how the session ended if `server` did not end first.
async fn with_session(
    connection: ConnectionResult,
    server: impl AsyncFnOnce(Peer, RdpInputSender),
) -> Option<SessionResult<bool>> {
    with_tunneled_session(connection, async |peer, sender, _tunnel| server(peer, sender).await).await
}

/// The server's end of the UDP tunnel.
struct Tunnel {
    to_client: mpsc::Sender<TunnelMessage>,
    from_client: mpsc::Receiver<TunnelMessage>,
}

/// [`with_session`] with a UDP tunnel that Soft-Sync can move channels to.
async fn with_tunneled_session(
    connection: ConnectionResult,
    server: impl AsyncFnOnce(Peer, RdpInputSender, Tunnel),
) -> Option<SessionResult<bool>> {
    let (tcp, stream) = tokio::io::duplex(TRANSPORT_BUFFER);
    let (to_client, rx) = mpsc::channel(1);
    let (tx, from_client) = mpsc::channel(1);
    let (sender, input) = RdpInputSender::channel(8);
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let session = Box::pin(ironrdp_client::rdp::__test_active_session(
        connection,
        tcp,
        UdpTransport::from_channels(rx, tx),
        input,
        channel,
        close,
    ));
    let peer = Peer {
        stream,
        buffer: Vec::new(),
        read: 0,
        unfinished: Vec::new(),
        received: Vec::new(),
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            result = session => Some(result),
            () = server(peer, sender, Tunnel { to_client, from_client }) => None,
        }
    })
    .await
    .expect("the session keeps up with the server")
}

fn channel_data(channel: u16, data: Vec<u8>) -> RdpInputEvent {
    let name = if channel == CLIPRDR { b"cliprdr\0" } else { b"drdynvc\0" };
    RdpInputEvent::SendStaticChannelData {
        channel_name: ChannelName::from_static(name),
        data,
    }
}

fn key() -> RdpInputEvent {
    RdpInputEvent::FastPath(
        [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e)]
            .into_iter()
            .collect(),
    )
}

fn pattern(length: usize, step: usize) -> Vec<u8> {
    (0..length)
        .map(|index| u8::try_from(index * step % 251).unwrap())
        .collect()
}

/// Lets the session handle everything it was given, up to what the transport takes.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

// oracle: mutant writing a whole channel frame before anything else, so that keys wait for it.
#[tokio::test]
async fn other_traffic_overtakes_a_large_message() {
    let ended = with_session(connection(), async |mut peer, sender| {
        let paste = pattern(1 << 20, 7);
        sender.try_send(channel_data(CLIPRDR, paste.clone())).unwrap();
        settle().await;
        sender
            .try_send(channel_data(CLIPRDR, b"next clipboard message".to_vec()))
            .unwrap();
        sender
            .try_send(channel_data(DRDYNVC, b"acknowledgement".to_vec()))
            .unwrap();
        sender.try_send(key()).unwrap();
        settle().await;

        while !peer.received.contains(&Received::Input) {
            peer.read(1500).await;
        }
        // What was under way when the key was pressed, and nothing like the megabyte.
        assert!(peer.read < 64 * 1024, "the key waited for {} bytes", peer.read);
        assert_eq!(peer.messages(DRDYNVC), [b"acknowledgement"]);
        assert!(peer.messages(CLIPRDR).is_empty());

        while peer.messages(CLIPRDR).len() < 2 {
            peer.read(64 * 1024).await;
        }
        assert_eq!(peer.messages(CLIPRDR), [paste.as_slice(), b"next clipboard message"]);
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}

// oracle: spec MS-RDPBCGR §3.1.5.2.2.1. A transport that takes part of a PDU must get the rest of it before another
// one, wherever a key interrupts the turn. `Peer::read` checks the framing.
#[rstest]
#[case::byte_by_byte(&[1, 3, 2])]
#[case::less_than_a_pdu(&[700, 11, 1601])]
#[case::more_than_a_pdu(&[2500, 5000, 1])]
#[tokio::test]
async fn interrupted_turns_keep_pdus_and_messages_whole(#[case] reads: &[usize]) {
    let ended = with_session(connection(), async |mut peer, sender| {
        let clipboard = [pattern(60_000, 3), pattern(40_000, 5), pattern(10, 7)];
        let dynamic = [pattern(50_000, 11), pattern(20, 13)];
        for message in &clipboard {
            sender.try_send(channel_data(CLIPRDR, message.clone())).unwrap();
        }
        for message in &dynamic {
            sender.try_send(channel_data(DRDYNVC, message.clone())).unwrap();
        }
        let mut keys = 0;
        for (turn, limit) in reads.iter().cycle().enumerate() {
            peer.read(*limit).await;
            if turn % 5 == 0 && sender.try_send(key()).is_ok() {
                keys += 1;
            }
            tokio::task::yield_now().await;
            if peer.messages(CLIPRDR).len() == clipboard.len() && peer.messages(DRDYNVC).len() == dynamic.len() {
                break;
            }
        }
        while peer
            .received
            .iter()
            .filter(|received| **received == Received::Input)
            .count()
            < keys
        {
            peer.read(64).await;
        }
        assert_eq!(peer.messages(CLIPRDR), clipboard);
        assert_eq!(peer.messages(DRDYNVC), dynamic);
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}

// oracle: mutant that lets one channel finish its bulk data before another gets a turn.
#[tokio::test]
async fn channels_with_bulk_data_take_turns() {
    let ended = with_session(connection(), async |mut peer, sender| {
        sender.try_send(channel_data(CLIPRDR, pattern(1 << 20, 3))).unwrap();
        sender.try_send(channel_data(DRDYNVC, pattern(100_000, 5))).unwrap();
        while peer.messages(DRDYNVC).is_empty() {
            peer.read(4096).await;
        }
        assert!(peer.messages(CLIPRDR).is_empty());
        assert!(peer.read < 400_000, "the short message waited for {} bytes", peer.read);
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}

// oracle: spec MS-RDPBCGR §1.3.1.3. The Confirm Active PDU answers a Demand Active PDU without waiting for channel
// data, and static channels outlive the reactivation.
#[tokio::test]
async fn a_message_survives_a_reactivation_in_the_middle_of_it() {
    let ended = with_session(connection(), async |mut peer, sender| {
        let paste = pattern(1 << 20, 7);
        sender.try_send(channel_data(CLIPRDR, paste.clone())).unwrap();
        peer.read(3000).await;

        let font_map = ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::FontMap(FontPdu::default()),
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        });
        let demand_active = ShareControlPdu::ServerDemandActive(ServerDemandActive {
            pdu: DemandActive {
                source_descriptor: "RDP".to_owned(),
                capability_sets: Vec::new(),
            },
        });
        peer.send(ShareControlPdu::ServerDeactivateAll(ServerDeactivateAll))
            .await;
        peer.send(demand_active).await;
        while !peer.received.contains(&Received::Io) {
            peer.read(1500).await;
        }
        assert!(peer.messages(CLIPRDR).is_empty());
        peer.send(font_map).await;

        while peer.messages(CLIPRDR).is_empty() {
            peer.read(64 * 1024).await;
        }
        assert_eq!(peer.messages(CLIPRDR), [paste.as_slice()]);
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}

// oracle: spec MS-RDPBCGR §1.4.1. The client sends the Shutdown Request PDU as a whole, and waits for the server.
#[tokio::test]
async fn closing_the_window_abandons_a_message_between_pdus() {
    let ended = with_session(connection(), async |mut peer, sender| {
        sender.try_send(channel_data(CLIPRDR, pattern(1 << 20, 7))).unwrap();
        peer.read(3000).await;
        sender.try_send(RdpInputEvent::Close).unwrap();
        while !peer.received.contains(&Received::Io) {
            peer.read(1500).await;
        }
        assert!(peer.read < 64 * 1024, "the request waited for {} bytes", peer.read);
        settle().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), peer.read(1))
                .await
                .is_err(),
            "channel data followed the Shutdown Request PDU"
        );
        drop(peer);
        core::future::pending().await
    })
    .await;
    assert!(matches!(ended, Some(Ok(true))), "{ended:?}");
}

// oracle: contract of the session loop. Losing the connection is a transport failure, which the client reconnects
// after, and neither a user's close nor an error that ends the session.
#[tokio::test]
async fn losing_the_connection_in_the_middle_of_a_message_is_a_transport_failure() {
    let ended = with_session(connection(), async |mut peer, sender| {
        sender.try_send(channel_data(CLIPRDR, pattern(1 << 20, 7))).unwrap();
        peer.read(3000).await;
        drop(peer);
        core::future::pending().await
    })
    .await;
    assert!(matches!(ended, Some(Ok(false))), "{ended:?}");
}

// oracle: mutant that accepts bulk data without a limit while the server does not read any of it.
#[tokio::test]
async fn unsent_messages_are_bounded() {
    let ended = with_session(connection(), async |_peer, sender| {
        for _ in 0..5 {
            sender.try_send(channel_data(CLIPRDR, vec![0; 20 << 20])).unwrap();
        }
        settle().await;
        // The session waits for the server with the fifth message in hand, so it takes no more input.
        for _ in 0..8 {
            sender.try_send(key()).unwrap();
        }
        settle().await;
        assert!(sender.try_send(key()).is_err(), "the session still takes input");
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}

// oracle: spec MS-RDPEDYC §3.1.5.3 (a channel that moves to a tunnel leaves nothing behind on the static channel)
#[tokio::test]
async fn a_channel_moves_to_the_tunnel_after_its_queued_data_is_sent() {
    const ECHO: u32 = 5;

    let ended = with_tunneled_session(connection(), async |mut peer, sender, mut tunnel| {
        peer.send_dynamic(DrdynvcServerPdu::Capabilities(CapabilitiesRequestPdu::new(
            CapsVersion::V3,
            None,
        )))
        .await;
        peer.send_dynamic(DrdynvcServerPdu::Create(CreateRequestPdu::new(ECHO, "ECHO".to_owned())))
            .await;
        while peer.messages(DRDYNVC).len() < 2 {
            peer.read(1500).await;
        }

        let queued = pattern(1 << 20, 7);
        sender.try_send(channel_data(DRDYNVC, queued.clone())).unwrap();
        settle().await;
        let lists = vec![SoftSyncChannelList::new(SoftSyncTunnelType::RELIABLE_UDP, vec![ECHO])];
        peer.send_dynamic(DrdynvcServerPdu::SoftSyncRequest(SoftSyncRequestPdu::new(lists)))
            .await;
        let request = encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            ECHO,
            b"echo".to_vec(),
        ))))
        .unwrap();
        tunnel.to_client.send(request.into()).await.unwrap();

        let read_before_the_echo = loop {
            settle().await;
            if tunnel.from_client.try_recv().is_ok() {
                break peer.read;
            }
            peer.read(1500).await;
        };
        // The queued data, and the Soft-Sync response behind it.
        while peer.messages(DRDYNVC).len() < 4 {
            peer.read(1500).await;
        }
        assert_eq!(peer.messages(DRDYNVC)[2], queued);
        let overtaken = peer.read - read_before_the_echo;
        assert!(overtaken <= TRANSPORT_BUFFER, "the echo overtook {overtaken} bytes");
    })
    .await;
    assert!(ended.is_none(), "the session ended early: {ended:?}");
}
