use std::io;

use ironrdp_core::decode;
use ironrdp_rdpnano::raw_udp::{self, MTU, cookie_hash_property};
use ironrdp_rdpnano::side_connection::{
    SideCloseReason, SideTransportConfig, SideTransportConnection, SideTransportEvent, SmilesFraming,
};
use ironrdp_rdpnano::smiles::{FLAG_DATA, SmilesHeader};
use ironrdp_rdpnano_tokio::bridge::BridgeDatagrams;
use ironrdp_rdpnano_tokio::side_transport::{accept_side_transport, connect_side_transport};
use proptest::prelude::*;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Duration, timeout};

/// Security cookie of the MS-RDPEMT §4.1 example.
const COOKIE: [u8; 16] = [
    0xE2, 0xF0, 0xD1, 0x08, 0x56, 0x7F, 0xB4, 0x3A, 0xDC, 0xF4, 0xB3, 0xDC, 0x16, 0x92, 0x1E, 0x3A,
];

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn client_config() -> SideTransportConfig {
    SideTransportConfig::client(cookie_hash_property(&COOKIE), [0x11; 16], 0x0102_0304)
}

fn server_config() -> SideTransportConfig {
    SideTransportConfig::server(cookie_hash_property(&COOKIE), 0x0A0B_0C0D)
}

/// Moves every packet `from` sends to `to`.
fn deliver(now_ms: u64, from: &mut SideTransportConnection, to: &mut SideTransportConnection) -> usize {
    let mut count = 0;
    while let Some(packet) = from.poll_transmit(now_ms).unwrap() {
        to.handle_link_packet(now_ms, &packet).unwrap();
        count += 1;
    }
    count
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake and §SMILES V3 link rules
#[test]
fn client_opens_with_a_smiles_packet_carrying_the_padded_syn() {
    let mut client = SideTransportConnection::new(client_config(), 0);
    client.start(0).unwrap();
    let packet = client.poll_transmit(0).unwrap().unwrap();

    let header = decode::<SmilesHeader>(&packet[..5]).unwrap();
    assert_eq!(header.flags, FLAG_DATA);
    assert_eq!(header.counter, 1);
    let syn = &packet[5..];
    assert_eq!(syn.len(), usize::from(MTU));
    assert_eq!(syn[..8], [0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x40, 0x18, 0x01]);
    assert_eq!(syn[8..12], 0x0102_0304u32.to_be_bytes());
    assert_eq!(
        syn[52..84],
        raw_udp::cookie_hash_from_property(cookie_hash_property(&COOKIE))
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    // oracle: property round-trip (bytes written on one side are read unchanged on the other once the handshake completed)
    #[test]
    fn handshake_then_stream_bytes_cross_both_ways(
        request in prop::collection::vec(any::<u8>(), 1..6000),
        reply in prop::collection::vec(any::<u8>(), 1..1500),
    ) {
        let mut client = SideTransportConnection::new(client_config(), 0);
        let mut server = SideTransportConnection::new(server_config(), 0);
        client.start(0).unwrap();
        prop_assert_eq!(deliver(0, &mut client, &mut server), 1);
        prop_assert_eq!(server.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
        prop_assert_eq!(deliver(0, &mut server, &mut client), 1);
        prop_assert_eq!(client.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));

        client.write(&request).unwrap();
        server.write(&reply).unwrap();
        for now in 1..10 {
            deliver(now, &mut client, &mut server);
            deliver(now, &mut server, &mut client);
        }

        let received: Vec<u8> = core::iter::from_fn(|| server.read()).flatten().collect();
        prop_assert_eq!(received, request);
        let received: Vec<u8> = core::iter::from_fn(|| client.read()).flatten().collect();
        prop_assert_eq!(received, reply);
    }
}

fn with_framing(config: SideTransportConfig, smiles_framing: SmilesFraming) -> SideTransportConfig {
    SideTransportConfig {
        smiles_framing,
        ..config
    }
}

/// Opens a client and a server that put no SMILES header on their packets.
fn open_bare_pair() -> (SideTransportConnection, SideTransportConnection) {
    let mut client = SideTransportConnection::new(with_framing(client_config(), SmilesFraming::None), 0);
    let mut server = SideTransportConnection::new(with_framing(server_config(), SmilesFraming::None), 0);
    client.start(0).unwrap();
    deliver(0, &mut client, &mut server);
    deliver(0, &mut server, &mut client);
    assert_eq!(client.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
    assert_eq!(server.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
    (client, server)
}

// oracle: mutant a detecting client that sends every SYN in the same framing
#[test]
fn detecting_client_alternates_the_syn_framing() {
    let mut client = SideTransportConnection::new(with_framing(client_config(), SmilesFraming::Detect), 0);
    client.start(0).unwrap();
    let bare = client.poll_transmit(0).unwrap().unwrap();
    assert_eq!(bare.len(), usize::from(MTU));
    assert_eq!(bare[..8], [0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x40, 0x18, 0x01]);

    assert_eq!(client.poll_timeout(), Some(500));
    client.handle_timeout(500).unwrap();
    let framed = client.poll_transmit(500).unwrap().unwrap();
    assert_eq!(framed[5..], bare[..]);
    assert_eq!(decode::<SmilesHeader>(&framed[..5]).unwrap().flags, FLAG_DATA);

    client.handle_timeout(1000).unwrap();
    assert_eq!(client.poll_transmit(1000).unwrap().unwrap(), bare);
}

// oracle: mutant a detecting client that does not keep the framing of the server's SYN+ACK
#[rstest]
#[case::bare_server(SmilesFraming::None, 0)]
#[case::header_server(SmilesFraming::Header, 5)]
fn detecting_client_follows_the_server_framing(#[case] server_framing: SmilesFraming, #[case] header_length: usize) {
    let mut client = SideTransportConnection::new(with_framing(client_config(), SmilesFraming::Detect), 0);
    let mut server = SideTransportConnection::new(with_framing(server_config(), server_framing), 0);
    client.start(0).unwrap();
    deliver(0, &mut client, &mut server);
    client.handle_timeout(500).unwrap();
    deliver(500, &mut client, &mut server);
    assert_eq!(server.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
    deliver(500, &mut server, &mut client);
    assert_eq!(client.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));

    client.write(b"after the handshake").unwrap();
    let packet = client.poll_transmit(501).unwrap().unwrap();
    // The raw UDP flag byte of a payload type 35 packet, after the SMILES framing.
    assert_eq!(packet[header_length + 7] & 0x1F, 0);
    server.handle_link_packet(501, &packet).unwrap();
    let received: Vec<u8> = core::iter::from_fn(|| server.read()).flatten().collect();
    assert_eq!(received, b"after the handshake");
}

// oracle: reference rdpnanoTransport.dll 3.2503.11002.47a90a1 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Host stack over ICE
#[test]
fn open_transport_sends_the_host_keepalive_every_four_seconds() {
    let (mut client, _server) = open_bare_pair();
    assert_eq!(client.poll_transmit(1).unwrap(), None);
    assert_eq!(client.poll_timeout(), Some(4000));

    client.handle_timeout(4000).unwrap();
    let keepalive = client.poll_transmit(4000).unwrap().unwrap();
    assert_eq!(keepalive, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x90]);
    assert_eq!(client.poll_timeout(), Some(8000));
}

// oracle: reference rdpnanoTransport.dll 3.2503.11002.47a90a1 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Host stack over ICE
#[test]
fn host_close_steps_are_answered_and_close_the_transport() {
    let (mut client, mut server) = open_bare_pair();
    client.close(10);
    assert_eq!(
        client.poll_event(),
        Some(SideTransportEvent::Closed(SideCloseReason::Local))
    );
    let fin = client.poll_transmit(10).unwrap().unwrap();
    assert_eq!(fin, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00, 0x01]);

    server.handle_link_packet(10, &fin).unwrap();
    assert_eq!(
        server.poll_event(),
        Some(SideTransportEvent::Closed(SideCloseReason::Peer))
    );
    let fin_ack = server.poll_transmit(10).unwrap().unwrap();
    assert_eq!(fin_ack, [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00, 0x02]);
    assert_eq!(server.poll_transmit(10).unwrap(), None);
}

// oracle: reference rdpnanoTransport.dll 3.2503.11002.47a90a1 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Host stack over ICE
#[test]
fn host_fin_ack_is_confirmed_and_keepalive_is_not_a_close_step() {
    let (mut client, _server) = open_bare_pair();
    client
        .handle_link_packet(1, &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x90])
        .unwrap();
    assert!(client.is_open());

    client
        .handle_link_packet(2, &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00, 0x02])
        .unwrap();
    assert_eq!(
        client.poll_event(),
        Some(SideTransportEvent::Closed(SideCloseReason::Peer))
    );
    assert_eq!(
        client.poll_transmit(2).unwrap().unwrap(),
        [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00, 0x03]
    );
}

/// A detecting client, whose first SYN is bare and whose retransmissions alternate the framing, and a server of
/// the given framing; the client has started.
fn detecting_client_and_server(server_framing: SmilesFraming) -> (SideTransportConnection, SideTransportConnection) {
    let mut client = SideTransportConnection::new(with_framing(client_config(), SmilesFraming::Detect), 0);
    let server = SideTransportConnection::new(with_framing(server_config(), server_framing), 0);
    client.start(0).unwrap();
    (client, server)
}

/// Delivers the client's pending SYN at 500 ms, which the server must drop without an answer, then the next
/// retransmission at 1000 ms, on which both sides must open.
fn server_drops_the_pending_syn_and_opens_on_the_next(
    client: &mut SideTransportConnection,
    server: &mut SideTransportConnection,
) {
    deliver(500, client, server);
    assert_eq!(server.poll_event(), None);
    assert_eq!(server.poll_transmit(500).unwrap(), None);

    client.handle_timeout(1000).unwrap();
    deliver(1000, client, server);
    assert_eq!(server.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
    deliver(1000, server, client);
    assert_eq!(client.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
}

// oracle: mutant a header-framed server that fails, or answers, on a bare SYN instead of waiting for the next attempt
#[test]
fn header_server_drops_a_bare_syn_and_opens_on_the_framed_retransmission() {
    let (mut client, mut server) = detecting_client_and_server(SmilesFraming::Header);

    server_drops_the_pending_syn_and_opens_on_the_next(&mut client, &mut server);
}

// oracle: mutant a bare server that fails, or answers, on a framed SYN instead of waiting for the next attempt
#[test]
fn bare_server_drops_a_framed_syn_and_opens_on_the_bare_retransmission() {
    let (mut client, mut server) = detecting_client_and_server(SmilesFraming::None);
    // The bare SYN is lost; the server first sees the framed retransmission.
    client.poll_transmit(0).unwrap().unwrap();
    client.handle_timeout(500).unwrap();

    server_drops_the_pending_syn_and_opens_on_the_next(&mut client, &mut server);
}

// oracle: mutant an open transport that fails on a packet in the other framing instead of dropping it
#[test]
fn header_framed_transport_drops_a_bare_keepalive() {
    let mut client = SideTransportConnection::new(client_config(), 0);
    let mut server = SideTransportConnection::new(server_config(), 0);
    client.start(0).unwrap();
    deliver(0, &mut client, &mut server);
    deliver(0, &mut server, &mut client);
    assert!(client.is_open());

    client
        .handle_link_packet(1, &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x90])
        .unwrap();
    assert!(client.is_open());
}

// oracle: reference rdpbase.dll 10.0.26100.9711 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Host stack over ICE
#[test]
fn server_drops_a_syn_carrying_another_cookie_hash() {
    let mut stranger = SideTransportConnection::new(
        SideTransportConfig::client(cookie_hash_property(&[0x55; 16]), [0x11; 16], 0x0102_0304),
        0,
    );
    let mut server = SideTransportConnection::new(server_config(), 0);
    stranger.start(0).unwrap();
    deliver(0, &mut stranger, &mut server);
    assert_eq!(server.poll_event(), None);
    assert_eq!(server.poll_transmit(0).unwrap(), None);

    let mut client = SideTransportConnection::new(client_config(), 0);
    client.start(1).unwrap();
    deliver(1, &mut client, &mut server);
    assert_eq!(server.poll_event(), Some(SideTransportEvent::Opened { mtu: MTU }));
}

// oracle: mutant a close step before the handshake that closes or is answered
#[test]
fn close_step_before_the_handshake_is_dropped() {
    let mut server = SideTransportConnection::new(with_framing(server_config(), SmilesFraming::None), 0);
    server
        .handle_link_packet(0, &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00, 0x01])
        .unwrap();
    assert_eq!(server.poll_event(), None);
    assert_eq!(server.poll_transmit(0).unwrap(), None);
    assert!(!server.is_closed());
}

// oracle: mutant a zero keepalive interval that sends a keepalive on every timeout
#[test]
fn zero_keepalive_interval_sends_none() {
    let config = SideTransportConfig {
        keepalive_interval_ms: Some(0),
        ..client_config()
    };
    let mut client = SideTransportConnection::new(config, 0);
    let mut server = SideTransportConnection::new(server_config(), 0);
    client.start(0).unwrap();
    deliver(0, &mut client, &mut server);
    deliver(0, &mut server, &mut client);
    assert!(client.is_open());
    assert_eq!(
        client.poll_timeout(),
        Some(u64::from(raw_udp::NETWORK_INACTIVITY_TIMEOUT_MS))
    );
    client.handle_timeout(0).unwrap();
    assert_eq!(client.poll_transmit(0).unwrap(), None);
}

/// One end of an in-memory link.
struct MemoryLink {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

fn memory_link_pair() -> (MemoryLink, MemoryLink) {
    let (a_tx, a_rx) = mpsc::unbounded_channel();
    let (b_tx, b_rx) = mpsc::unbounded_channel();
    (
        MemoryLink {
            tx: a_tx,
            rx: Mutex::new(b_rx),
        },
        MemoryLink {
            tx: b_tx,
            rx: Mutex::new(a_rx),
        },
    )
}

impl BridgeDatagrams for MemoryLink {
    async fn send<'a>(&'a self, datagram: &'a [u8]) -> io::Result<()> {
        self.tx
            .send(datagram.to_vec())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }

    async fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> io::Result<usize> {
        let packet = self
            .rx
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buffer[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }
}

// oracle: property round-trip (bytes written to one stream are read unchanged from the other)
// One fixed stream: the driver runs real tasks and timers, so generated streams are left to
// `handshake_then_stream_bytes_cross_both_ways`, which drives the same connection without them.
#[tokio::test]
async fn tokio_side_transport_carries_a_byte_stream() {
    let (client_link, server_link) = memory_link_pair();
    let server = tokio::spawn(async move {
        let mut stream = accept_side_transport(server_link, server_config(), TEST_TIMEOUT).await?;
        let mut request = [0; 4];
        stream.read_exact(&mut request).await?;
        assert_eq!(&request, b"ping");
        stream.write_all(b"pong").await?;
        stream.flush().await?;
        io::Result::Ok(stream)
    });

    let mut client = timeout(
        TEST_TIMEOUT,
        connect_side_transport(client_link, client_config(), TEST_TIMEOUT),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(client.mtu(), MTU);
    client.write_all(b"ping").await.unwrap();
    let mut reply = [0; 4];
    timeout(TEST_TIMEOUT, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"pong");
    let _server_stream = server.await.unwrap().unwrap();
}

// oracle: mutant a dropped stream whose driver is stopped before it sends its FIN
#[tokio::test]
async fn dropped_side_transport_stream_sends_its_fin() {
    let (client_link, server_link) = memory_link_pair();
    // Like a UDP link, the channel stays open when the client's driver stops: only the FIN tells the server.
    let _client_sender = client_link.tx.clone();
    let server = tokio::spawn(accept_side_transport(server_link, server_config(), TEST_TIMEOUT));
    let client = timeout(
        TEST_TIMEOUT,
        connect_side_transport(client_link, client_config(), TEST_TIMEOUT),
    )
    .await
    .unwrap()
    .unwrap();
    let mut server_stream = server.await.unwrap().unwrap();

    drop(client);
    let mut buffer = [0; 1];
    let read = timeout(Duration::from_secs(2), server_stream.read(&mut buffer))
        .await
        .expect("the FIN closes the server stream")
        .unwrap();
    assert_eq!(read, 0);
}

// oracle: mutant a cancelled open that leaves its driver running and sending SYNs
#[tokio::test]
async fn cancelled_side_transport_open_stops_its_driver() {
    let (client_link, server_link) = memory_link_pair();

    // The server never answers; the open is cancelled long before its own timeout.
    let opening = timeout(
        Duration::from_millis(100),
        connect_side_transport(client_link, client_config(), TEST_TIMEOUT),
    )
    .await;
    assert!(opening.is_err());

    // The driver owned the client's end of the link: once it stops, the server's end sees the link close.
    let mut from_client = server_link.rx.into_inner();
    timeout(Duration::from_secs(2), async {
        while from_client.recv().await.is_some() {}
    })
    .await
    .expect("the driver of the cancelled open stops");
}

// oracle: mutant a driver that waits for the local reader before serving the link and the local writer
#[tokio::test]
async fn side_transport_keeps_sending_while_its_reader_is_idle() {
    // Above the 256 KiB stream buffer, so that the reader holds up the driver, but below what the driver holds before it
    // stops reading the peer.
    const BULK: usize = 384 * 1024;

    let (client_link, server_link) = memory_link_pair();
    let server = tokio::spawn(accept_side_transport(server_link, server_config(), TEST_TIMEOUT));
    let mut client = timeout(
        TEST_TIMEOUT,
        connect_side_transport(client_link, client_config(), TEST_TIMEOUT),
    )
    .await
    .unwrap()
    .unwrap();
    let server = server.await.unwrap().unwrap();
    let (mut server_reader, mut server_writer) = tokio::io::split(server);

    // The client does not read yet.
    let bulk: Vec<u8> = (0..BULK)
        .map(|index| u8::try_from(index % 251).expect("below 251"))
        .collect();
    // The server's driver and stream buffer take it all.
    server_writer.write_all(&bulk).await.unwrap();
    // Lets the bulk reach the client and fill its stream buffer first.
    tokio::time::sleep(Duration::from_millis(500)).await;

    client.write_all(b"ping").await.unwrap();
    let mut request = [0; 4];
    timeout(TEST_TIMEOUT, server_reader.read_exact(&mut request))
        .await
        .expect("the client's bytes go out while its reader is idle")
        .unwrap();
    assert_eq!(&request, b"ping");

    let mut received = vec![0; BULK];
    timeout(TEST_TIMEOUT, client.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert!(received == bulk);
}

// oracle: mutant a side transport opened in the role its configuration does not hold
#[tokio::test]
async fn side_transport_open_refuses_a_configuration_of_the_other_role() {
    let (client_link, server_link) = memory_link_pair();

    let connected = connect_side_transport(client_link, server_config(), TEST_TIMEOUT).await;
    assert_eq!(connected.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    let accepted = accept_side_transport(server_link, client_config(), TEST_TIMEOUT).await;
    assert_eq!(accepted.unwrap_err().kind(), io::ErrorKind::InvalidInput);
}
