use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::connection::CloseReason;
use ironrdp_rdpnano::fin::{FinKind, FinPdu};
use ironrdp_rdpnano::handshake::ConnectionHandshakePdu;
use ironrdp_rdpnano::keepalive::KeepAlivePdu;
use ironrdp_rdpnano::mux::{ChannelCreate, MuxControlPdu};
use ironrdp_rdpnano::rtp::{self, PayloadType, RtpHeader, RtpPacket};
use ironrdp_rdpnano::{ConnectionConfig, DeliveryMode, Event, NanoConnection, NanoError, Role};

const CONNECTION_ID: u16 = 0x1234;
const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Graphics";

fn config(role: Role, sequencer_header: bool) -> ConnectionConfig {
    ConnectionConfig {
        sequencer_header,
        keepalive_interval_ms: 1_000,
        idle_timeout_ms: 5_000,
        handshake_retry_ms: 500,
        handshake_timeout_ms: 2_000,
        ..ConnectionConfig::new(role, CONNECTION_ID)
    }
}

/// Delivers every queued datagram in both directions until both sides are quiet.
fn exchange(client: &mut NanoConnection, server: &mut NanoConnection, now_ms: u64) {
    loop {
        let mut delivered = false;
        while let Some(datagram) = client.poll_transmit() {
            server.handle_datagram(now_ms, &datagram).unwrap();
            delivered = true;
        }
        while let Some(datagram) = server.poll_transmit() {
            client.handle_datagram(now_ms, &datagram).unwrap();
            delivered = true;
        }
        if !delivered {
            return;
        }
    }
}

fn events(connection: &mut NanoConnection) -> Vec<Event> {
    core::iter::from_fn(|| connection.poll_event()).collect()
}

fn transmits(connection: &mut NanoConnection) -> Vec<Vec<u8>> {
    core::iter::from_fn(|| connection.poll_transmit()).collect()
}

fn connected_pair(sequencer_header: bool) -> (NanoConnection, NanoConnection) {
    let mut client = NanoConnection::new(config(Role::Client, sequencer_header));
    // The server learns the connection ID from the client.
    let mut server = NanoConnection::new(ConnectionConfig {
        connection_id: 0,
        ..config(Role::Server, sequencer_header)
    });
    client.connect(0).unwrap();
    exchange(&mut client, &mut server, 0);
    assert_eq!(
        events(&mut client),
        [Event::Connected {
            connection_id: CONNECTION_ID
        }]
    );
    assert_eq!(
        events(&mut server),
        [Event::Connected {
            connection_id: CONNECTION_ID
        }]
    );
    (client, server)
}

fn open_channel(client: &mut NanoConnection, server: &mut NanoConnection) -> u16 {
    let channel_id = client.open_channel(CHANNEL_NAME).unwrap();
    exchange(client, server, 0);
    assert_eq!(
        events(server),
        [Event::ChannelRequested {
            channel_id,
            name: CHANNEL_NAME.to_owned()
        }]
    );
    server.accept_channel(channel_id).unwrap();
    exchange(client, server, 0);
    assert_eq!(events(client), [Event::ChannelOpened { channel_id }]);
    channel_id
}

fn packet(datagram: &[u8]) -> RtpPacket<'_> {
    decode(datagram).unwrap()
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection handshake
#[test]
fn client_handshake_request_is_rtp_payload_type_96() {
    let mut client = NanoConnection::new(config(Role::Client, false));
    client.connect(0).unwrap();

    let sent = transmits(&mut client);

    assert_eq!(sent.len(), 1);
    let request = packet(&sent[0]);
    assert_eq!(request.header.payload_type, PayloadType(96));
    assert_eq!(request.payload, [0x00, 0x34, 0x12]);
}

// oracle: mutant a handshake request not repeated at the retry interval
#[test]
fn handshake_retries_then_times_out() {
    let mut client = NanoConnection::new(config(Role::Client, false));
    client.connect(0).unwrap();
    transmits(&mut client);

    assert_eq!(client.poll_timeout(), Some(500));
    client.handle_timeout(500).unwrap();
    let retry = transmits(&mut client);
    assert_eq!(retry.len(), 1);
    assert_eq!(packet(&retry[0]).payload, [0x00, 0x34, 0x12]);

    client.handle_timeout(2_000).unwrap();
    assert_eq!(
        events(&mut client),
        [Event::Closed {
            reason: CloseReason::HandshakeTimeout
        }]
    );
    assert!(client.is_closed());
}

// oracle: mutant a retransmitted handshake request left unanswered once connected
#[test]
fn server_answers_a_retransmitted_request_again() {
    let (_client, mut server) = connected_pair(false);
    let request = RtpPacket::new(
        RtpHeader {
            marker: false,
            payload_type: PayloadType::CONNECTION_HANDSHAKE,
            sequence_number: 1,
            timestamp: 0,
            ssrc: 0,
        },
        &[0x00, 0x34, 0x12],
    );

    server.handle_datagram(0, &encode_vec(&request).unwrap()).unwrap();

    let sent = transmits(&mut server);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        decode::<ConnectionHandshakePdu>(packet(&sent[0]).payload).unwrap(),
        ConnectionHandshakePdu::Response {
            connection_id: CONNECTION_ID
        }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[test]
fn channel_data_flows_both_ways_with_ids_in_the_ssrc() {
    let (mut client, mut server) = connected_pair(false);
    let channel_id = open_channel(&mut client, &mut server);

    client.send(channel_id, DeliveryMode::Guaranteed, b"ping").unwrap();
    let sent = transmits(&mut client);
    let data = packet(&sent[0]);
    assert_eq!(data.header.payload_type, PayloadType(35));
    assert_eq!(
        data.header.ssrc,
        (u32::from(CONNECTION_ID) << 16) | u32::from(channel_id)
    );
    assert_eq!(data.payload, b"ping");
    server.handle_datagram(0, &sent[0]).unwrap();
    assert_eq!(
        events(&mut server),
        [Event::ChannelData {
            channel_id,
            data: b"ping".to_vec()
        }]
    );

    server.send(channel_id, DeliveryMode::BestEffort, b"pong").unwrap();
    exchange(&mut client, &mut server, 0);
    assert_eq!(
        events(&mut client),
        [Event::ChannelData {
            channel_id,
            data: b"pong".to_vec()
        }]
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Sequencer header
#[test]
fn sequencer_header_precedes_channel_data() {
    let (mut client, mut server) = connected_pair(true);
    let channel_id = open_channel(&mut client, &mut server);

    client.send(channel_id, DeliveryMode::Guaranteed, b"a").unwrap();
    client.send(channel_id, DeliveryMode::Guaranteed, b"b").unwrap();
    let sent = transmits(&mut client);

    let first = packet(&sent[0]);
    assert_eq!(first.header.sequence_number, 0);
    assert_eq!(first.payload, [0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, b'a']);
    let second = packet(&sent[1]);
    assert_eq!(second.header.sequence_number, 1);
    assert_eq!(second.payload, [0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, b'b']);

    for datagram in &sent {
        server.handle_datagram(0, datagram).unwrap();
    }
    assert_eq!(
        events(&mut server),
        [
            Event::ChannelData {
                channel_id,
                data: b"a".to_vec()
            },
            Event::ChannelData {
                channel_id,
                data: b"b".to_vec()
            },
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[test]
fn closing_a_channel_notifies_the_peer() {
    let (mut client, mut server) = connected_pair(false);
    let channel_id = open_channel(&mut client, &mut server);

    server.close_channel(channel_id).unwrap();
    let sent = transmits(&mut server);
    assert_eq!(
        packet(&sent[0]).payload,
        [0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
    );
    client.handle_datagram(0, &sent[0]).unwrap();

    assert_eq!(events(&mut client), [Event::ChannelClosed { channel_id }]);
    assert!(matches!(
        client.send(channel_id, DeliveryMode::Guaranteed, b"late"),
        Err(NanoError::UnknownChannel(_))
    ));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel multiplexer
#[test]
fn client_rejects_a_channel_create_request() {
    let (mut client, mut server) = connected_pair(false);
    assert!(matches!(server.open_channel(CHANNEL_NAME), Err(NanoError::WrongRole)));

    let create = encode_vec(&MuxControlPdu::ChannelCreate(ChannelCreate {
        name: CHANNEL_NAME.to_owned(),
        value: 0,
        data: Vec::new(),
        counter: 0,
    }))
    .unwrap();
    let datagram = RtpPacket::new(
        RtpHeader {
            marker: false,
            payload_type: PayloadType::MUX_CONTROL,
            sequence_number: 9,
            timestamp: 0,
            ssrc: rtp::ssrc(CONNECTION_ID, 5),
        },
        &create,
    );

    assert!(matches!(
        client.handle_datagram(0, &encode_vec(&datagram).unwrap()),
        Err(NanoError::WrongRole)
    ));
}

// oracle: mutant a packet whose SSRC names another connection accepted
#[test]
fn packets_of_another_connection_are_rejected() {
    let (_client, mut server) = connected_pair(false);
    let keepalive = encode_vec(&KeepAlivePdu::new(0)).unwrap();
    let datagram = RtpPacket::new(
        RtpHeader {
            marker: false,
            payload_type: PayloadType::KEEPALIVE,
            sequence_number: 0,
            timestamp: 0,
            ssrc: rtp::ssrc(CONNECTION_ID + 1, 0),
        },
        &keepalive,
    );

    assert!(matches!(
        server.handle_datagram(0, &encode_vec(&datagram).unwrap()),
        Err(NanoError::ConnectionIdMismatch {
            expected: CONNECTION_ID,
            received: 0x1235
        })
    ));
}

// oracle: mutant a keepalive reporting no received payload size
#[test]
fn keepalive_is_sent_every_interval() {
    let (mut client, _server) = connected_pair(false);

    assert_eq!(client.poll_timeout(), Some(1_000));
    client.handle_timeout(1_000).unwrap();
    let sent = transmits(&mut client);
    assert_eq!(sent.len(), 1);
    let keepalive = packet(&sent[0]);
    assert_eq!(keepalive.header.payload_type, PayloadType(101));
    assert_eq!(keepalive.header.ssrc, u32::from(CONNECTION_ID) << 16);
    // The keepalive reports the largest payload received: the 3-byte handshake reply.
    assert_eq!(keepalive.payload, [0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

    client.handle_timeout(2_000).unwrap();
    let sent = transmits(&mut client);
    assert_eq!(packet(&sent[0]).payload[..4], [0x03, 0x00, 0x00, 0x00]);
}

// oracle: mutant a silent connection kept open past the idle timeout
#[test]
fn silence_closes_the_connection() {
    let (mut client, _server) = connected_pair(false);

    client.handle_timeout(5_000).unwrap();

    assert_eq!(
        events(&mut client),
        [Event::Closed {
            reason: CloseReason::IdleTimeout
        }]
    );
    assert!(matches!(client.open_channel(CHANNEL_NAME), Err(NanoError::Closed)));
}

// oracle: spec RFC 5761 §4
#[test]
fn rtcp_is_ignored() {
    let (_client, mut server) = connected_pair(false);
    let sender_report = [0x80, 200, 0x00, 0x06, 0x00, 0x00, 0x00, 0x01];

    server.handle_datagram(0, &sender_report).unwrap();

    assert!(events(&mut server).is_empty());
    assert!(transmits(&mut server).is_empty());
}

fn fin_pair() -> (NanoConnection, NanoConnection) {
    let mut client = NanoConnection::new(ConnectionConfig {
        fin_magic_word: Some(0xFEED_FACE),
        ..config(Role::Client, false)
    });
    let mut server = NanoConnection::new(ConnectionConfig {
        connection_id: 0,
        fin_magic_word: Some(0xFEED_FACE),
        ..config(Role::Server, false)
    });
    client.connect(0).unwrap();
    exchange(&mut client, &mut server, 0);
    events(&mut client);
    events(&mut server);
    (client, server)
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[test]
fn fin_handshake_closes_both_sides() {
    let (mut client, mut server) = fin_pair();

    client.close_gracefully().unwrap();
    let fin = transmits(&mut client);
    assert_eq!(packet(&fin[0]).header.payload_type, PayloadType::FIN);
    assert_eq!(
        decode::<FinPdu>(packet(&fin[0]).payload).unwrap(),
        FinPdu::new(0xFEED_FACE, FinKind::Fin)
    );
    assert!(matches!(
        client.send(1, DeliveryMode::Guaranteed, b"late"),
        Err(NanoError::Closed)
    ));

    server.handle_datagram(0, &fin[0]).unwrap();
    let fin_ack = transmits(&mut server);
    assert_eq!(
        decode::<FinPdu>(packet(&fin_ack[0]).payload).unwrap().kind,
        FinKind::FinAck
    );

    client.handle_datagram(0, &fin_ack[0]).unwrap();
    let ack_fin_ack = transmits(&mut client);
    assert_eq!(
        decode::<FinPdu>(packet(&ack_fin_ack[0]).payload).unwrap().kind,
        FinKind::AckFinAck
    );
    assert_eq!(
        events(&mut client),
        [Event::Closed {
            reason: CloseReason::Local
        }]
    );

    server.handle_datagram(0, &ack_fin_ack[0]).unwrap();
    assert_eq!(
        events(&mut server),
        [Event::Closed {
            reason: CloseReason::Peer
        }]
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[test]
fn fin_with_a_wrong_magic_word_is_dropped() {
    let (mut client, mut server) = fin_pair();
    let header = RtpHeader {
        marker: false,
        payload_type: PayloadType::FIN,
        sequence_number: 9,
        timestamp: 0,
        ssrc: rtp::ssrc(CONNECTION_ID, 0),
    };
    let payload = encode_vec(&FinPdu::new(0xBAD, FinKind::Fin)).unwrap();
    let datagram = encode_vec(&RtpPacket::new(header, &payload)).unwrap();

    server.handle_datagram(0, &datagram).unwrap();

    assert!(transmits(&mut server).is_empty());
    assert!(server.is_connected());
    client.close();
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Sequencer header
#[test]
fn sequenced_channel_data_is_reordered_by_dependency() {
    let (mut client, mut server) = connected_pair(true);
    let channel_id = open_channel(&mut client, &mut server);

    for data in [b"1", b"2", b"3"] {
        client.send(channel_id, DeliveryMode::Guaranteed, data).unwrap();
    }
    let sent = transmits(&mut client);

    server.handle_datagram(0, &sent[2]).unwrap();
    server.handle_datagram(0, &sent[1]).unwrap();
    assert!(events(&mut server).is_empty());
    server.handle_datagram(0, &sent[0]).unwrap();
    server.handle_datagram(0, &sent[0]).unwrap();

    let data: Vec<_> = events(&mut server)
        .into_iter()
        .map(|event| match event {
            Event::ChannelData { data, .. } => data,
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    assert_eq!(data, [b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]);
}
