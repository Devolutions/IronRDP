use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::PayloadType;
use ironrdp_rdpnano::bridge::{
    BridgeCloseReason, BridgeConfig, BridgeConnection, BridgeEvent, BridgePacket, BridgeRole, SharedPortClose,
};
use ironrdp_rdpnano::keepalive::{FLAG_ACK, FLAG_TIMING, KeepAlivePdu, KeepAliveTiming};
use ironrdp_rdpnano::prober::ProberPdu;
use proptest::prelude::*;

const CONNECTION_ID: u16 = 0x1357;

fn pair() -> (BridgeConnection, BridgeConnection) {
    let client = BridgeConnection::new(BridgeConfig::new(BridgeRole::Client, CONNECTION_ID), 0);
    let server = BridgeConnection::new(BridgeConfig::new(BridgeRole::Server, CONNECTION_ID), 0);
    (client, server)
}

fn drain(bridge: &mut BridgeConnection, now: u64) -> Vec<BridgePacket> {
    core::iter::from_fn(|| bridge.poll_transmit(now)).collect()
}

fn deliver(packets: Vec<BridgePacket>, to: &mut BridgeConnection, now: u64) {
    for packet in packets {
        to.handle_packet(now, packet.payload_type, &packet.payload).unwrap();
    }
}

fn events(bridge: &mut BridgeConnection) -> Vec<BridgeEvent> {
    core::iter::from_fn(|| bridge.poll_event()).collect()
}

/// Appends the stream data `bridge` delivered to `received`.
fn collect_data(bridge: &mut BridgeConnection, received: &mut Vec<u8>) {
    for event in events(bridge) {
        if let BridgeEvent::Data(data) = event {
            received.extend(data);
        }
    }
}

fn probe(packet: &BridgePacket) -> ProberPdu {
    assert_eq!(packet.payload_type, PayloadType::CONNECTION_PROBER);
    assert!(!packet.secure);
    decode(&packet.payload).unwrap()
}

/// Runs the prober exchange and opens both sides without DTLS.
fn open_pair() -> (BridgeConnection, BridgeConnection) {
    let (mut client, mut server) = pair();
    client.start(0);
    for _ in 0..4 {
        let to_server = drain(&mut client, 0);
        deliver(to_server, &mut server, 0);
        let to_client = drain(&mut server, 0);
        deliver(to_client, &mut client, 0);
    }
    client.security_established(0);
    server.security_established(0);
    events(&mut client);
    events(&mut server);
    assert!(client.is_open() && server.is_open());
    (client, server)
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (prober)
#[test]
fn prober_exchange_follows_the_client_order() {
    let (mut client, mut server) = pair();
    client.start(0);

    let client_syn = drain(&mut client, 0);
    assert_eq!(client_syn.len(), 1);
    assert_eq!(probe(&client_syn[0]), ProberPdu::Syn { last: true, size: 600 });
    deliver(client_syn, &mut server, 0);

    let server_syn = drain(&mut server, 0);
    assert_eq!(probe(&server_syn[0]), ProberPdu::Syn { last: true, size: 600 });
    deliver(server_syn, &mut client, 0);

    let client_ack = drain(&mut client, 0);
    assert_eq!(probe(&client_ack[0]), ProberPdu::SynAck { mtu: 600 });
    deliver(client_ack, &mut server, 0);
    assert_eq!(events(&mut server), [BridgeEvent::Probed { mtu: 600 }]);

    let server_ack = drain(&mut server, 0);
    assert_eq!(probe(&server_ack[0]), ProberPdu::SynAck { mtu: 600 });
    deliver(server_ack, &mut client, 0);
    assert_eq!(events(&mut client), [BridgeEvent::Probed { mtu: 600 }]);

    client.security_established(1);
    assert_eq!(events(&mut client), [BridgeEvent::Opened]);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (prober)
#[test]
fn prober_retries_with_a_shrinking_series_every_800_ms() {
    let mut config = BridgeConfig::new(BridgeRole::Client, CONNECTION_ID);
    config.first_probe_size = 1200;
    let mut client = BridgeConnection::new(config, 0);
    client.start(0);
    assert_eq!(
        probe(&drain(&mut client, 0)[0]),
        ProberPdu::Syn { last: true, size: 1200 }
    );

    assert_eq!(client.poll_timeout(), Some(800));
    client.handle_timeout(800).unwrap();
    let series: Vec<_> = drain(&mut client, 800).iter().map(probe).collect();
    let expected: Vec<_> = (0..6)
        .map(|k| ProberPdu::Syn {
            last: k == 5,
            size: 1200 - 16 * k,
        })
        .collect();
    assert_eq!(series, expected);

    client.handle_timeout(1600).unwrap();
    assert_eq!(
        probe(&drain(&mut client, 1600)[0]),
        ProberPdu::Syn {
            last: false,
            size: 1100
        }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (prober)
#[test]
fn prober_gives_up_after_ten_retries() {
    let (mut client, _) = pair();
    client.start(0);
    let mut now = 0;
    for _ in 0..11 {
        now = client.poll_timeout().unwrap();
        client.handle_timeout(now).unwrap();
        drain(&mut client, now);
    }
    assert_eq!(
        events(&mut client),
        [BridgeEvent::Closed(BridgeCloseReason::ProbeTimeout)]
    );
    assert!(client.is_closed());
    assert!(now >= 8800);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    // oracle: property round-trip (stream bytes written on one side arrive in order on the other)
    #[test]
    fn bridge_carries_a_stream_both_ways(
        to_server in prop::collection::vec(any::<u8>(), 1..6000),
        to_client in prop::collection::vec(any::<u8>(), 1..1500),
    ) {
        let (mut client, mut server) = open_pair();
        client.write(&to_server).unwrap();
        server.write(&to_client).unwrap();

        let mut received_by_server = Vec::new();
        let mut received_by_client = Vec::new();
        for now in 1..20 {
            let packets = drain(&mut client, now);
            prop_assert!(packets.iter().all(|packet| packet.secure));
            deliver(packets, &mut server, now);
            deliver(drain(&mut server, now), &mut client, now);
            collect_data(&mut server, &mut received_by_server);
            collect_data(&mut client, &mut received_by_client);
            client.handle_timeout(now * 25).unwrap();
            server.handle_timeout(now * 25).unwrap();
        }
        prop_assert_eq!(received_by_server, to_server);
        prop_assert_eq!(received_by_client, to_client);
        prop_assert!(client.is_flushed());
    }

    // oracle: property round-trip (a lost data packet is recovered and the stream stays in order)
    #[test]
    fn bridge_recovers_a_lost_packet_in_order(
        first in prop::collection::vec(any::<u8>(), 1..1200),
        second in prop::collection::vec(any::<u8>(), 1..1200),
        lost in any::<prop::sample::Index>(),
    ) {
        let (mut client, mut server) = open_pair();
        client.write(&first).unwrap();
        client.write(&second).unwrap();
        let mut expected = first;
        expected.extend(second);

        let mut sent = drain(&mut client, 1);
        sent.remove(lost.index(sent.len()));
        deliver(sent, &mut server, 1);
        let mut received = Vec::new();
        collect_data(&mut server, &mut received);
        prop_assert!(received.len() < expected.len(), "a packet was lost");
        prop_assert_eq!(received.as_slice(), &expected[..received.len()]);

        deliver(drain(&mut server, 30), &mut client, 30);
        // The keepalive timer runs first, then the retransmission timeout.
        let mut now = 30;
        for _ in 0..4 {
            now = client.poll_timeout().unwrap().max(now);
            client.handle_timeout(now).unwrap();
            deliver(drain(&mut client, now), &mut server, now);
            collect_data(&mut server, &mut received);
        }
        prop_assert_eq!(received, expected);
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (keepalive)
#[test]
fn bridge_acknowledges_a_keepalive_carrying_timing() {
    let (_, mut server) = open_pair();
    let keepalive = KeepAlivePdu {
        flags: FLAG_TIMING,
        timing: Some(KeepAliveTiming {
            interval_ms: 1000,
            disconnect_timeout_ms: 10_000,
        }),
        ..KeepAlivePdu::new(600)
    };
    server
        .handle_packet(5, PayloadType::KEEPALIVE, &encode_vec(&keepalive).unwrap())
        .unwrap();

    let reply = drain(&mut server, 5);
    let reply: KeepAlivePdu = decode(&reply[0].payload).unwrap();
    assert_eq!(reply.flags, FLAG_ACK);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (keepalive)
#[test]
fn bridge_keepalive_carries_no_configuration() {
    let (mut client, _) = open_pair();
    client.handle_timeout(0).unwrap();
    let keepalive: KeepAlivePdu = decode(&drain(&mut client, 0)[0].payload).unwrap();
    assert_eq!(keepalive.flags, 0);
}

// oracle: mutant a bridge that closes before, or not at, the end of its keepalive timeout (the 17-second default is
// IronRDP's choice, see PROTOCOL.md §TCP/UDP bridge)
#[test]
fn bridge_closes_at_the_end_of_its_keepalive_timeout() {
    let timeout = BridgeConfig::new(BridgeRole::Client, CONNECTION_ID).keepalive_timeout_ms;
    let (mut client, _) = open_pair();

    client.handle_timeout(timeout - 1).unwrap();
    assert!(!events(&mut client).contains(&BridgeEvent::Closed(BridgeCloseReason::KeepAliveTimeout)));
    client.handle_timeout(timeout).unwrap();
    assert!(events(&mut client).contains(&BridgeEvent::Closed(BridgeCloseReason::KeepAliveTimeout)));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §TCP/UDP bridge (shared-port close)
#[test]
fn bridge_close_sends_the_shared_port_close_packet() {
    let (mut client, mut server) = open_pair();
    client.close();
    let close = drain(&mut client, 1);
    assert_eq!(close[0].payload_type, PayloadType::CONNECTION_PROBER);
    assert_eq!(close[0].payload, [0x57, 0x13, 0xAD, 0xDE]);
    assert_eq!(
        decode::<SharedPortClose>(&close[0].payload).unwrap(),
        SharedPortClose {
            connection_id: CONNECTION_ID
        }
    );

    deliver(close, &mut server, 1);
    assert_eq!(events(&mut server), [BridgeEvent::Closed(BridgeCloseReason::Peer)]);
}
