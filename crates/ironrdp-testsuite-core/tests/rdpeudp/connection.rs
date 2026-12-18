use core::time::Duration;
use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpeudp::pdu::*;
use ironrdp_rdpeudp::*;
fn now() -> MonotonicInstant {
    MonotonicInstant::from_millis(0)
}

fn later(base: MonotonicInstant, ms: u64) -> MonotonicInstant {
    base + Duration::from_millis(ms)
}

/// Stand-in for the SHA-256 of a security cookie. Both ends of a test use the
/// same one, which is what a real client and server would also have.
const TEST_COOKIE_HASH: [u8; 32] = [0x5A; 32];

fn default_config(isn: u32) -> ConnectionConfig {
    ConnectionConfig {
        initial_sequence_number: isn,
        log_window_size: 6,
        upstream_mtu: 1232,
        downstream_mtu: 1232,
        idle_timeout: Duration::from_secs(65),
        keep_alive_interval: Duration::from_secs(8),
        cookie_hash: Some(TEST_COOKIE_HASH),
        offer_version: UdpVersion::V3,
    }
}

/// A client SYN offering `udp_ver`. `cookie_hash` is present only alongside
/// version 3 (2.2.2.9: "cookieHash MUST NOT be present in any other case").
fn syn_datagram(udp_ver: UdpVersion, cookie_hash: Option<[u8; 32]>) -> V1Datagram {
    V1Datagram {
        header: FecHeader {
            sn_source_ack: 0xFFFF_FFFF,
            receive_window_size: 64,
            flags: V1Flags::SYN | V1Flags::SYNEX,
        },
        ack_vector: None,
        ack_of_acks: None,
        syn_data: Some(SynDataPayload {
            initial_sequence_number: 100,
            upstream_mtu: 1232,
            downstream_mtu: 1232,
        }),
        correlation_id: None,
        syn_data_ex: Some(SynDataExPayload {
            syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
            udp_ver,
            cookie_hash,
        }),
        data: None,
    }
}

// ── Handshake tests ──

#[test]
fn client_connect_produces_syn() {
    let t = now();
    let mut conn = RdpeudpConnection::connect(default_config(100), t).expect("connect");

    let transmit = conn.poll_transmit(t).expect("should have SYN");
    assert!(!transmit.contents.is_empty());

    // Decode the SYN
    let datagram: V1Datagram = decode(&transmit.contents).expect("valid SYN");
    assert!(datagram.header.flags.contains(V1Flags::SYN));
    assert!(datagram.header.flags.contains(V1Flags::SYNEX));
    assert_eq!(
        datagram
            .syn_data
            .as_ref()
            .expect("has syn_data")
            .initial_sequence_number,
        100
    );

    // No more transmits
    assert!(conn.poll_transmit(t).is_none());

    // Should be in SynSent state
    assert!(!conn.is_established());
    assert!(!conn.is_closed());
}

#[test]
fn server_accept_produces_syn_ack() {
    let t = now();

    // Build a client SYN
    let client_syn = syn_datagram(UdpVersion::V3, Some(TEST_COOKIE_HASH));

    let mut conn = RdpeudpConnection::accept(default_config(200), &client_syn, t).expect("accept");

    let transmit = conn.poll_transmit(t).expect("should have SYN+ACK");

    // Decode the SYN+ACK
    let datagram: V1Datagram = decode(&transmit.contents).expect("valid SYN+ACK");
    assert!(datagram.header.flags.contains(V1Flags::SYN));
    assert!(datagram.header.flags.contains(V1Flags::ACK));
    assert!(datagram.header.flags.contains(V1Flags::SYNEX));
    assert_eq!(
        datagram
            .syn_data
            .as_ref()
            .expect("has syn_data")
            .initial_sequence_number,
        200
    );
}

#[test]
fn full_handshake_client_server() {
    let t = now();

    // Step 1: Client sends SYN
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn_transmit = client.poll_transmit(t).expect("client SYN");

    // Step 2: Server receives SYN and creates connection with SYN+ACK
    let syn_datagram: V1Datagram = decode(&syn_transmit.contents).expect("decode SYN");
    let mut server = RdpeudpConnection::accept(default_config(200), &syn_datagram, t).expect("accept");
    let syn_ack_transmit = server.poll_transmit(t).expect("server SYN+ACK");

    // Step 3: Client receives SYN+ACK → transitions to Established
    let mut syn_ack_bytes = syn_ack_transmit.contents;
    client
        .handle_datagram(&mut syn_ack_bytes, later(t, 50))
        .expect("handle SYN+ACK");

    assert!(client.is_established());

    // Client should emit Connected event
    let event = client.poll_event().expect("should have event");
    assert_eq!(event, Event::Connected);

    // Client sends final ACK
    let ack_transmit = client.poll_transmit(later(t, 50)).expect("client final ACK");

    // Step 4: Server receives final ACK → transitions to Established
    let mut ack_bytes = ack_transmit.contents;
    server
        .handle_datagram(&mut ack_bytes, later(t, 100))
        .expect("handle final ACK");

    assert!(server.is_established());

    let event = server.poll_event().expect("should have event");
    assert_eq!(event, Event::Connected);
}

/// The client's final ACK of the handshake.
fn final_ack(sn_source_ack: u32) -> Vec<u8> {
    encode_vec(&V1Datagram {
        header: FecHeader {
            sn_source_ack,
            receive_window_size: 64,
            flags: V1Flags::ACK,
        },
        ack_vector: Some(V1AckVectorHeader {
            elements: vec![V1AckVectorElement {
                state: VectorElementState::DatagramReceived,
                length: 0,
            }],
        }),
        ack_of_acks: None,
        syn_data: None,
        correlation_id: None,
        syn_data_ex: None,
        data: None,
    })
    .expect("encode ACK")
}

/// An ACK that does not acknowledge the SYN+ACK (whose sequence number is the
/// server's initial sequence number) does not complete the handshake; the
/// client's real final ACK still does.
#[test]
fn server_waits_for_a_final_ack_of_its_syn_ack() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn: V1Datagram = decode(&client.poll_transmit(t).expect("client SYN").contents).expect("decode SYN");
    let mut server = RdpeudpConnection::accept(default_config(200), &syn, t).expect("accept");
    let mut syn_ack = server.poll_transmit(t).expect("server SYN+ACK").contents;

    for wrong in [0, 199, 201, 0xFFFF_FFFF] {
        let mut ack = final_ack(wrong);
        server
            .handle_datagram(&mut ack, later(t, 10))
            .expect("an ACK of something else is ignored, not an error");
        assert!(!server.is_established(), "an ACK of {wrong} completed the handshake");
        assert_eq!(server.poll_event(), None);
        assert!(server.poll_transmit(later(t, 10)).is_none());
    }

    client
        .handle_datagram(&mut syn_ack, later(t, 50))
        .expect("handle SYN+ACK");
    let mut ack = client.poll_transmit(later(t, 50)).expect("client final ACK").contents;
    server
        .handle_datagram(&mut ack, later(t, 100))
        .expect("handle final ACK");
    assert!(server.is_established());
    assert_eq!(server.poll_event(), Some(Event::Connected));
}

/// Before the final ACK the server sends nothing but the SYN+ACK, also after
/// an ACK of another sequence number.
#[test]
fn no_data_is_sent_before_the_final_ack() {
    let t = now();
    let syn = syn_datagram(UdpVersion::V2, None);
    let mut server = RdpeudpConnection::accept(default_config(0x1234_5678), &syn, t).expect("accept");
    let _syn_ack = server.poll_transmit(t).expect("server SYN+ACK");

    let mut other = final_ack(0);
    server.handle_datagram(&mut other, later(t, 10)).expect("ignored");

    assert!(!server.is_established());
    server
        .send(vec![0u8; 1000])
        .expect_err("no data is sent before the handshake completes");
    assert!(server.poll_transmit(later(t, 10)).is_none());
}

/// End-to-end handshake AND data exchange for the server-accept role
/// settling on version 2, exercising the already-merged MS-RDPEUDP (version
/// 1/2) data path (`handle_v1_datagram` and friends) from the server-accept
/// side rather than only the client-connects-out side those functions were
/// originally tested from.
#[test]
fn full_handshake_and_data_exchange_when_the_server_settles_on_version_2() {
    let mut client_config = default_config(100);
    client_config.offer_version = UdpVersion::V2;
    client_config.cookie_hash = None;

    let (mut client, mut server, t) = handshake(client_config, 200);
    assert!(client.is_established());
    assert!(server.is_established());

    // Drain each side's own Connected event before checking for data, since
    // poll_event() returns queued events in order.
    assert_eq!(client.poll_event().expect("client Connected event"), Event::Connected);
    assert_eq!(server.poll_event().expect("server Connected event"), Event::Connected);

    // Both sides settled on the MS-RDPEUDP (version 1/2) data path, not
    // MS-RDPEUDP2, confirmed via the same public diagnostic a real caller
    // would use to tell which wire format is in effect.
    assert_eq!(
        client.v1_stats().expect("client on v1/v2 wire").version,
        UdpVersion::V2.0
    );
    assert_eq!(
        server.v1_stats().expect("server on v1/v2 wire").version,
        UdpVersion::V2.0
    );

    // Data actually flows both ways through the version-1/2 data path with
    // the server on the accept side, not just the SYN/SYN+ACK/ACK handshake.
    client.send(b"hello from client".to_vec()).expect("client send");
    let client_data_transmit = client.poll_transmit(later(t, 150)).expect("client data");
    let mut client_data_bytes = client_data_transmit.contents;
    server
        .handle_datagram(&mut client_data_bytes, later(t, 200))
        .expect("server handles client data");
    let received = server.poll_event().expect("server should have data event");
    assert_eq!(received, Event::DataReceived(b"hello from client".to_vec()));

    server.send(b"hello from server".to_vec()).expect("server send");
    let server_data_transmit = server.poll_transmit(later(t, 250)).expect("server data");
    let mut server_data_bytes = server_data_transmit.contents;
    client
        .handle_datagram(&mut server_data_bytes, later(t, 300))
        .expect("client handles server data");
    let received = client.poll_event().expect("client should have data event");
    assert_eq!(received, Event::DataReceived(b"hello from server".to_vec()));
}

#[test]
fn server_accepts_and_settles_on_version_1_for_a_syn_offering_it() {
    let t = now();

    // 2.2.2.9: cookieHash MUST NOT be present outside a version 3 SYN.
    let syn = syn_datagram(UdpVersion::V1, None);

    let mut conn = RdpeudpConnection::accept(default_config(200), &syn, t).expect("version 1 is now implemented");

    let transmit = conn.poll_transmit(t).expect("should have SYN+ACK");
    let datagram: V1Datagram = decode(&transmit.contents).expect("valid SYN+ACK");
    let syn_data_ex = datagram.syn_data_ex.expect("SYN+ACK carries SynDataEx");
    assert_eq!(syn_data_ex.udp_ver, UdpVersion::V1);
    assert_eq!(syn_data_ex.cookie_hash, None);
}

#[test]
fn server_rejects_a_syn_offering_a_version_below_1() {
    let t = now();

    // 0x0000 is not a version this or any known MS-RDPEUDP implementation
    // speaks; there is nothing to negotiate down to.
    let syn = syn_datagram(UdpVersion(0x0000), None);

    let result = RdpeudpConnection::accept(default_config(200), &syn, t);
    assert!(result.is_err());
}

/// MS-RDPEUDP 1.7's negotiate-down MUST clause: a client offering a version
/// above 3, which this crate does not recognize, must still get a V3
/// SYN+ACK rather than a refused connection, since 3 is our own highest (and
/// only) supported version, at or below anything higher that was offered.
#[test]
fn server_accepts_and_settles_on_v3_for_an_unrecognized_higher_version() {
    let t = now();

    let syn = syn_datagram(UdpVersion(0x0102), Some(TEST_COOKIE_HASH));

    let mut conn = RdpeudpConnection::accept(default_config(200), &syn, t).expect("accept");
    let transmit = conn.poll_transmit(t).expect("SYN+ACK");

    let datagram: V1Datagram = decode(&transmit.contents).expect("decode SYN+ACK");
    let settled = datagram.syn_data_ex.expect("has syn_data_ex").udp_ver;
    assert_eq!(settled, UdpVersion::V3);
}

#[test]
fn send_before_established_returns_error() {
    let t = now();
    let mut conn = RdpeudpConnection::connect(default_config(100), t).expect("connect");

    let result = conn.send(vec![0xAA; 100]);
    assert!(matches!(
        result.unwrap_err().error.kind(),
        RdpeudpErrorKind::InvalidState
    ));
}

/// `send` must eventually refuse more data rather than growing the buffer
/// without limit when nothing is draining it, under sustained congestion or
/// an unresponsive peer.
#[test]
fn send_returns_send_buffer_full_once_the_bound_is_reached() {
    let (mut client, _server, _t) = establish_pair();

    // default_config's log_window_size is 6 (64 slots); the bound is 8x that.
    for _ in 0..512 {
        client.send(vec![0xAA; 4]).expect("send");
    }

    let result = client.send(vec![0xAA; 4]);
    let error = result.unwrap_err();
    assert!(matches!(error.error.kind(), RdpeudpErrorKind::SendBufferFull));
    // The rejected payload comes back rather than being silently dropped, so
    // a caller with somewhere to hold it can retry once capacity opens.
    assert_eq!(error.data, vec![0xAA; 4]);
}

/// `log_window_size` shifts a `u16` and a `usize` elsewhere in the state
/// machine, so an unvalidated out-of-range value panics on the first
/// handshake datagram rather than surfacing as this constructor's `Result`.
#[test]
fn connect_rejects_an_out_of_range_log_window_size() {
    let t = now();
    let mut config = default_config(100);
    config.log_window_size = 16;

    let result = RdpeudpConnection::connect(config, t);
    assert!(matches!(result.unwrap_err().kind(), RdpeudpErrorKind::InvalidState));
}

#[test]
fn accept_rejects_an_out_of_range_log_window_size() {
    let t = now();
    let mut config = default_config(200);
    config.log_window_size = 16;

    let syn = syn_datagram(UdpVersion::V3, Some(TEST_COOKIE_HASH));

    let result = RdpeudpConnection::accept(config, &syn, t);
    assert!(matches!(result.unwrap_err().kind(), RdpeudpErrorKind::InvalidState));
}

// ── Data transfer tests ──

/// Drive a full handshake for `client_config` against a server with
/// `server_isn`, through the final ACK, without draining either side's event
/// queue: `poll_event()` is a separate queue from `poll_transmit()`, so
/// callers are free to drain it (or assert on it) however they need.
fn handshake(
    client_config: ConnectionConfig,
    server_isn: u32,
) -> (RdpeudpConnection, RdpeudpConnection, MonotonicInstant) {
    let t = now();

    let mut client = RdpeudpConnection::connect(client_config, t).expect("connect");
    let syn = client.poll_transmit(t).expect("SYN");

    let syn_dg: V1Datagram = decode(&syn.contents).expect("decode SYN");
    let mut server = RdpeudpConnection::accept(default_config(server_isn), &syn_dg, t).expect("accept");
    let syn_ack = server.poll_transmit(t).expect("SYN+ACK");

    let mut syn_ack_bytes = syn_ack.contents;
    client
        .handle_datagram(&mut syn_ack_bytes, later(t, 50))
        .expect("handle SYN+ACK");

    let final_ack = client.poll_transmit(later(t, 50)).expect("final ACK");
    let mut ack_bytes = final_ack.contents;
    server
        .handle_datagram(&mut ack_bytes, later(t, 100))
        .expect("handle ACK");

    (client, server, t)
}

/// Helper: perform a full handshake and return (client, server, time).
fn establish_pair() -> (RdpeudpConnection, RdpeudpConnection, MonotonicInstant) {
    let (mut client, mut server, t) = handshake(default_config(100), 200);
    while client.poll_event().is_some() {}
    while server.poll_event().is_some() {}
    (client, server, t)
}

/// Each side's handshake round trip seeds its RTT estimate, rather than
/// leaving it unset until the first data-phase ACK.
#[test]
fn handshake_seeds_rtt_estimate() {
    let (client, server, _t) = establish_pair();

    // Client: SYN sent at t=0, SYN+ACK handled at t=50.
    assert_eq!(client.srtt(), Some(Duration::from_millis(50)));

    // Server: SYN+ACK sent at t=0 (inside `accept`), final ACK handled at t=100.
    assert_eq!(server.srtt(), Some(Duration::from_millis(100)));
}

/// Karn's algorithm (RFC 6298 Section 3): once the client's SYN has been
/// retransmitted, a SYN+ACK that arrives afterward cannot be tied to a single
/// transmission, so it must not seed an RTT sample.
#[test]
fn a_retransmitted_syn_skips_the_handshake_rtt_sample() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let first_syn = client.poll_transmit(t).expect("SYN");

    let _retransmitted_syn = advance_to_retransmit(&mut client).expect("SYN retransmit");
    let deadline = client.poll_timeout().expect("retransmit timer still armed");

    let syn_dg: V1Datagram = decode(&first_syn.contents).expect("decode SYN");
    let mut server = RdpeudpConnection::accept(default_config(200), &syn_dg, deadline).expect("accept");
    let syn_ack = server.poll_transmit(deadline).expect("SYN+ACK");

    let mut syn_ack_bytes = syn_ack.contents;
    client
        .handle_datagram(&mut syn_ack_bytes, later(deadline, 10))
        .expect("handle SYN+ACK");

    assert_eq!(client.srtt(), None, "an ambiguous answer must not seed a sample");
}

#[test]
fn send_data_after_established() {
    let (mut client, _server, t) = establish_pair();

    // Send data
    client.send(vec![0xDE, 0xAD, 0xBE, 0xEF]).expect("send");

    // Should produce a data transmit
    let transmit = client.poll_transmit(later(t, 200)).expect("data packet");
    assert!(!transmit.contents.is_empty());
}

#[test]
fn data_delivery_roundtrip() {
    let (mut client, mut server, t) = establish_pair();

    // Client sends data
    let payload = vec![0xDE, 0xAD, 0xBE, 0xEF];
    client.send(payload.clone()).expect("send");
    let data_pkt = client.poll_transmit(later(t, 200)).expect("data packet");

    // Server receives data
    let mut data_bytes = data_pkt.contents;
    server
        .handle_datagram(&mut data_bytes, later(t, 250))
        .expect("handle data");

    // Server should emit DataReceived event
    let event = server.poll_event().expect("should have event");
    assert_eq!(event, Event::DataReceived(payload));
}

#[test]
fn bidirectional_data() {
    let (mut client, mut server, t) = establish_pair();

    // Client → Server
    let c2s = vec![0x01, 0x02, 0x03];
    client.send(c2s.clone()).expect("send c2s");
    let pkt = client.poll_transmit(later(t, 200)).expect("c2s packet");
    let mut pkt_bytes = pkt.contents;
    server
        .handle_datagram(&mut pkt_bytes, later(t, 250))
        .expect("handle c2s");

    let event = server.poll_event().expect("c2s event");
    assert_eq!(event, Event::DataReceived(c2s));

    // Server → Client
    let s2c = vec![0x04, 0x05, 0x06];
    server.send(s2c.clone()).expect("send s2c");
    let pkt = server.poll_transmit(later(t, 300)).expect("s2c packet");
    let mut pkt_bytes = pkt.contents;
    client
        .handle_datagram(&mut pkt_bytes, later(t, 350))
        .expect("handle s2c");

    let event = client.poll_event().expect("s2c event");
    assert_eq!(event, Event::DataReceived(s2c));
}

// ── Close and timeout tests ──

#[test]
fn close_produces_event() {
    let (mut client, _server, _t) = establish_pair();
    client.close();

    assert!(client.is_closed());
    let event = client.poll_event().expect("close event");
    assert_eq!(event, Event::ConnectionClosed);
}

#[test]
fn send_after_close_returns_error() {
    let (mut client, _server, _t) = establish_pair();
    client.close();

    let result = client.send(vec![0x42]);
    assert!(matches!(
        result.unwrap_err().error.kind(),
        RdpeudpErrorKind::ConnectionClosed
    ));
}

#[test]
fn idle_timeout_closes_connection() {
    let (mut client, _server, t) = establish_pair();

    // Advance time past idle timeout
    let idle_time = later(t, 66_000); // 66 seconds > the 65 second timeout
    client.handle_timeout(idle_time);

    assert!(client.is_closed());
    let event = client.poll_event().expect("idle close event");
    assert_eq!(event, Event::ConnectionClosed);
}

/// A peer that goes away without a word, as one whose socket closed does, is noticed by its silence alone.
///
/// The configured 65 seconds does not apply: both sides settled on MS-RDPEUDP2, where the peer has to be heard from
/// every 16 seconds. The client last heard from the server when the SYN+ACK arrived, at 50 ms.
// oracle: spec MS-RDPEUDP2 §3.1.1.3 (an endpoint that receives no keepalive for 16 seconds terminates the connection)
#[test]
fn an_rdpeudp2_connection_closes_after_16_seconds_without_a_datagram() {
    let (mut client, _server, t) = establish_pair();

    client.handle_timeout(later(t, 16_049));
    assert!(!client.is_closed(), "closed before 16 seconds of silence");

    client.handle_timeout(later(t, 16_050));
    assert!(client.is_closed(), "still open after 16 seconds of silence");
    assert_eq!(client.poll_event(), Some(Event::ConnectionClosed));
}

/// The 16 seconds of MS-RDPEUDP2 do not reach a connection that settled on the MS-RDPEUDP framing, which allows 65.
// oracle: spec MS-RDPEUDP §3.1.1.9 (the sender terminates the connection after 65 seconds without a datagram)
#[test]
fn an_rdpeudp_version_2_connection_waits_65_seconds_without_a_datagram() {
    let mut client_config = default_config(100);
    client_config.offer_version = UdpVersion::V2;
    client_config.cookie_hash = None;
    let (mut client, _server, t) = handshake(client_config, 200);
    assert!(client.is_established());

    client.handle_timeout(later(t, 16_050));
    assert!(!client.is_closed(), "closed after the MS-RDPEUDP2 interval");

    client.handle_timeout(later(t, 65_050));
    assert!(client.is_closed(), "still open after 65 seconds of silence");
}

#[test]
fn keep_alive_fires() {
    let (mut client, _server, t) = establish_pair();

    // Advance time past keep-alive interval
    let ka_time = later(t, 8_500); // 8.5 seconds > 8 second interval
    client.handle_timeout(ka_time);

    // The keep-alive leaves an acknowledgement pending, which the next
    // poll_transmit turns into a probe on the wire.
    assert!(client.poll_transmit(ka_time).is_some());
}

#[test]
fn poll_timeout_returns_earliest() {
    let (client, _server, _t) = establish_pair();

    let timeout = client.poll_timeout();
    assert!(timeout.is_some());
}

// ── Congestion backpressure test ──

#[test]
fn congestion_backpressure() {
    let (mut client, _server, t) = establish_pair();

    // One packet's worth per write, so the count below stays a packet count.
    // A larger write would be split and the arithmetic would not follow.
    let mtu_data = vec![0xAA; client.max_payload()];
    let mut sent_count = 0u32;

    for _ in 0..100 {
        if client.send(mtu_data.clone()).is_ok() {
            sent_count += 1;
        }
    }
    assert!(sent_count > 0);

    // Drain transmits until congestion window is full
    let mut transmit_count = 0u32;
    let t2 = later(t, 200);
    while client.poll_transmit(t2).is_some() {
        transmit_count += 1;
        if transmit_count > 200 {
            break; // safety valve
        }
    }

    // Should have been limited by the congestion window.
    // The initial window is 12320 bytes and each packet carries one full
    // payload, so a dozen or so go out before it closes.
    assert!(transmit_count > 0);
    assert!(transmit_count <= 15); // reasonable upper bound with overhead
}

#[test]
fn multiple_data_chunks_delivered_in_order() {
    let (mut client, mut server, t) = establish_pair();

    // Send multiple data chunks
    for i in 0u8..5 {
        client.send(vec![i; 100]).expect("send");
    }

    // Transmit and deliver each
    for i in 0u8..5 {
        let pkt = client.poll_transmit(later(t, 200 + u64::from(i) * 50));
        if let Some(pkt) = pkt {
            let mut pkt_bytes = pkt.contents;
            server
                .handle_datagram(&mut pkt_bytes, later(t, 225 + u64::from(i) * 50))
                .expect("handle data");
        }
    }

    // Verify all events arrived in order
    let mut received = Vec::new();
    while let Some(event) = server.poll_event() {
        if let Event::DataReceived(data) = event {
            received.push(data[0]); // first byte identifies the chunk
        }
    }

    assert_eq!(received, vec![0, 1, 2, 3, 4]);
}

#[test]
fn handle_datagram_after_close_returns_error() {
    let (mut client, _server, t) = establish_pair();
    client.close();

    let mut wire = vec![0u8; 16];
    let result = client.handle_datagram(&mut wire, later(t, 100));
    assert!(matches!(result.unwrap_err().kind(), RdpeudpErrorKind::ConnectionClosed));
}

#[test]
fn config_default() {
    let config = ConnectionConfig::default();
    assert_eq!(config.log_window_size, 6);
    assert_eq!(config.upstream_mtu, 1232);
    assert_eq!(config.downstream_mtu, 1232);
    assert_eq!(config.idle_timeout, Duration::from_secs(65));
    assert_eq!(config.keep_alive_interval, Duration::from_secs(8));
}

#[test]
fn debug_impl() {
    let t = now();
    let conn = RdpeudpConnection::connect(default_config(1), t);
    let debug = format!("{conn:?}");
    assert!(debug.contains("RdpeudpConnection"));
    assert!(debug.contains("Client"));
}

/// Regression: the idle timeout must not leave a re-armed timer behind.
///
/// `handle_timeout` collects the expired timers, then handles them in order.
/// The idle timer closes the connection and `close` clears every timer, but a
/// handler later in the same list used to run anyway and re-arm its own timer
/// on a connection that had already gone. `handle_timeout` returns early once
/// closed, so that deadline was never serviced: a driver polling it without
/// checking `is_closed` first would wake immediately, do nothing, and spin.
///
/// Found by the `rdpeudp_connection` fuzz oracle.
#[test]
fn idle_close_leaves_no_timer_armed() {
    let mut now = MonotonicInstant::from_millis(0);
    let mut conn = RdpeudpConnection::connect(default_config(100), now).expect("connect");
    while conn.poll_transmit(now).is_some() {}

    // Walk past the keep-alive interval so that timer is armed and due in the
    // same pass as the idle timer, which is the ordering that used to break.
    for step in [1_000u64, 8_000, 65_000] {
        now = now + Duration::from_millis(step);
        conn.handle_timeout(now);
        while conn.poll_transmit(now).is_some() {}
    }

    assert!(conn.is_closed(), "the idle timeout should have closed the connection");
    assert_eq!(
        conn.poll_timeout(),
        None,
        "a closed connection must not report a deadline"
    );

    // Advancing again must not resurrect one.
    now = now + Duration::from_secs(60);
    conn.handle_timeout(now);
    assert_eq!(conn.poll_timeout(), None, "a closed connection re-armed a timer");
}

/// Regression: a closed connection must not emit packets or arm timers.
///
/// `poll_transmit` drained queued handshake packets before checking the state,
/// and armed the keep-alive timer on the way past. `close` had already cleared
/// the timers and `handle_timeout` returns early once closed, so that deadline
/// stayed due forever and a caller polling it without checking `is_closed`
/// would wake immediately, do nothing, and spin.
///
/// Found by the `rdpeudp_connection` fuzz oracle.
#[test]
fn closed_connection_transmits_nothing_and_arms_nothing() {
    let now = MonotonicInstant::from_millis(0);

    // Close while the SYN is still queued, which is the state the oracle found.
    let mut conn = RdpeudpConnection::connect(default_config(100), now).expect("connect");
    conn.close();

    assert!(
        conn.poll_transmit(now).is_none(),
        "a closed connection emitted a packet"
    );
    assert_eq!(conn.poll_timeout(), None, "a closed connection armed a timer");

    // And it stays that way once the clock moves on.
    let later = now + Duration::from_secs(30);
    conn.handle_timeout(later);
    assert!(conn.poll_transmit(later).is_none());
    assert_eq!(conn.poll_timeout(), None);
}

// ── Handshake retransmission ──
//
// [MS-RDPEUDP] 1.3.1: the SYN, SYN+ACK and ACK are delivered by persistent
// retransmits whatever mode the transport is running in. 3.1.5.4.1 stops
// after somewhere between three and five unanswered tries.

/// Drive the connection to its next retransmit deadline and collect whatever
/// it decides to send.
fn advance_to_retransmit(conn: &mut RdpeudpConnection) -> Option<Vec<u8>> {
    let deadline = conn.poll_timeout()?;
    conn.handle_timeout(deadline);
    conn.poll_transmit(deadline).map(|transmit| transmit.contents)
}

#[test]
fn unanswered_syn_is_retransmitted() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");

    let first = client.poll_transmit(t).expect("SYN");
    let again = advance_to_retransmit(&mut client).expect("SYN again");

    assert_eq!(first.contents, again, "the retransmitted SYN differs from the original");
    assert!(!client.is_closed());
}

#[test]
fn unanswered_syn_ack_is_retransmitted() {
    let t = now();

    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn = client.poll_transmit(t).expect("SYN");
    let syn_dg: V1Datagram = decode(&syn.contents).expect("decode SYN");

    let mut server = RdpeudpConnection::accept(default_config(200), &syn_dg, t).expect("accept");
    let first = server.poll_transmit(t).expect("SYN+ACK");
    let again = advance_to_retransmit(&mut server).expect("SYN+ACK again");

    assert_eq!(first.contents, again);
    assert!(!server.is_closed());
}

#[test]
fn a_syn_that_is_never_answered_closes_the_connection() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    client.poll_transmit(t).expect("SYN");

    // The retransmit timer keeps firing until the limit is reached. The idle
    // timer would also close this connection eventually, so the assertion
    // below is that we gave up on the retransmit count first.
    let mut retransmits = 0;
    while !client.is_closed() {
        let deadline = client.poll_timeout().expect("a timer is armed");
        assert!(
            deadline < t + client_idle_timeout(),
            "gave up on the idle timeout rather than the retransmit limit"
        );

        client.handle_timeout(deadline);
        if client.poll_transmit(deadline).is_some() {
            retransmits += 1;
        }
    }

    assert_eq!(retransmits, 5, "[MS-RDPEUDP] 3.1.5.4.1 allows between three and five");
    assert_eq!(client.poll_event(), Some(Event::ConnectionClosed));
}

fn client_idle_timeout() -> Duration {
    default_config(0).idle_timeout
}

#[test]
fn a_repeated_syn_draws_another_syn_ack() {
    let t = now();

    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn = client.poll_transmit(t).expect("SYN");
    let syn_dg: V1Datagram = decode(&syn.contents).expect("decode SYN");

    let mut server = RdpeudpConnection::accept(default_config(200), &syn_dg, t).expect("accept");
    let syn_ack = server.poll_transmit(t).expect("SYN+ACK");

    // The client did not see that SYN+ACK, so it repeats its SYN.
    let mut repeated = syn.contents;
    server
        .handle_datagram(&mut repeated, later(t, 500))
        .expect("a repeated SYN is not a protocol violation");

    let answer = server.poll_transmit(later(t, 500)).expect("another SYN+ACK");
    assert_eq!(answer.contents, syn_ack.contents);
    assert!(!server.is_established());
}

#[test]
fn a_repeated_syn_ack_draws_another_final_ack() {
    let t = now();

    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn = client.poll_transmit(t).expect("SYN");
    let syn_dg: V1Datagram = decode(&syn.contents).expect("decode SYN");

    let mut server = RdpeudpConnection::accept(default_config(200), &syn_dg, t).expect("accept");
    let syn_ack = server.poll_transmit(t).expect("SYN+ACK");

    let mut syn_ack_bytes = syn_ack.contents.clone();
    client
        .handle_datagram(&mut syn_ack_bytes, later(t, 50))
        .expect("handle SYN+ACK");
    while client.poll_event().is_some() {}

    let final_ack = client.poll_transmit(later(t, 50)).expect("final ACK");
    assert!(client.is_established());

    // That ACK was lost, so the server repeats its SYN+ACK. The client is on
    // v2 by now and must still recognise it.
    let mut repeated = syn_ack.contents;
    client
        .handle_datagram(&mut repeated, later(t, 600))
        .expect("a repeated SYN+ACK is not a protocol violation");

    let answer = client.poll_transmit(later(t, 600)).expect("the final ACK again");
    assert_eq!(answer.contents, final_ack.contents);
    assert!(client.is_established(), "the connection did not fall back a state");
}

#[test]
fn data_is_not_mistaken_for_a_repeated_syn_ack() {
    let (mut client, mut server, t) = establish_pair();

    server.send(vec![0x11; 32]).expect("send");
    let mut data = server.poll_transmit(later(t, 200)).expect("data").contents;

    client.handle_datagram(&mut data, later(t, 250)).expect("handle data");

    assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![0x11; 32])));
}

// ── Peer receive window ──

/// Data-bearing datagrams `sender` puts on the wire at `at`, with nothing
/// acknowledged in between.
fn data_packets_sent_unacknowledged(sender: &mut RdpeudpConnection, at: MonotonicInstant) -> usize {
    let mut count = 0;
    while let Some(transmit) = sender.poll_transmit(at) {
        let datagram: V1Datagram = decode(&transmit.contents).expect("decode datagram");
        if datagram.data.is_some() {
            count += 1;
        }
    }
    count
}

/// `wire` with `window` as its uReceiveWindowSize: what the peer would have sent
/// had its receive buffer held that many datagrams.
fn advertising(wire: &[u8], window: u16) -> Vec<u8> {
    let mut datagram: V1Datagram = decode(wire).expect("decode datagram");
    datagram.header.receive_window_size = window;
    encode_vec(&datagram).expect("encode datagram")
}

/// A version 1/2 pair, where the window is the header's uReceiveWindowSize,
/// with the events of the handshake drained.
fn establish_v1_pair() -> (RdpeudpConnection, RdpeudpConnection, MonotonicInstant) {
    let mut client_config = default_config(100);
    client_config.offer_version = UdpVersion::V2;
    client_config.cookie_hash = None;
    let (mut client, mut server, t) = handshake(client_config, 200);
    while client.poll_event().is_some() {}
    while server.poll_event().is_some() {}
    (client, server, t)
}

/// [MS-RDPEUDP] 3.1.1.7: the receiver advertises how many datagrams it can
/// accommodate (uReceiveWindowSize) and the sender is bound by it, even when
/// its own window is larger; datagrams beyond it are discarded.
// oracle: spec MS-RDPEUDP §3.1.1.7
#[test]
fn the_sender_never_exceeds_a_smaller_peer_receive_window() {
    let mut client_config = default_config(100);
    // The version 1/2 wire, where the window is the header's uReceiveWindowSize.
    client_config.offer_version = UdpVersion::V2;
    client_config.cookie_hash = None;
    client_config.log_window_size = 4; // The client advertises 16 packets.
    let (mut client, mut server, t) = handshake(client_config, 200);
    while client.poll_event().is_some() {}
    while server.poll_event().is_some() {}

    // Small writes, so that the congestion window (counted in bytes) is not
    // what stops the sender.
    for _ in 0..64 {
        server.send(vec![0x5A; 4]).expect("send");
    }

    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 200)), 16);
}

/// A receiver advertising a window larger than the sender's own lets more
/// packets be outstanding: the sender's window follows the peer's
/// uReceiveWindowSize rather than staying at its local size.
// oracle: spec MS-RDPEUDP §3.1.1.7
#[test]
fn a_larger_peer_receive_window_lets_more_packets_be_outstanding() {
    let mut client_config = default_config(100);
    // The version 1/2 wire, where the window is the header's uReceiveWindowSize.
    client_config.offer_version = UdpVersion::V2;
    client_config.cookie_hash = None;
    client_config.log_window_size = 10; // The client advertises 1024 packets.
    let (mut client, mut server, t) = handshake(client_config, 200);
    while client.poll_event().is_some() {}
    while server.poll_event().is_some() {}

    // The server's own log_window_size is 6: 64 packets.
    for _ in 0..128 {
        server.send(vec![0x5A; 4]).expect("send");
    }

    assert!(data_packets_sent_unacknowledged(&mut server, later(t, 200)) > 64);
}

/// [MS-RDPEUDP] 3.1.1.7: the sender may transmit from CumAcked + 1 to
/// CumAcked + uReceiveWindowSize, and the window is the one of the last
/// datagram received, not only that of the handshake. Packets sent before the
/// peer advertised less stay outstanding, and no new one goes out until the
/// acknowledged ones leave room in the smaller window.
// oracle: spec MS-RDPEUDP §3.1.1.7
#[test]
fn the_send_window_follows_each_datagram_of_the_peer() {
    let (mut client, mut server, t) = establish_v1_pair();

    // Four packets go out, which the client does not get yet.
    for _ in 0..4 {
        server.send(vec![0x5A; 4]).expect("send");
    }
    let mut in_flight = Vec::new();
    while let Some(transmit) = server.poll_transmit(later(t, 200)) {
        in_flight.push(transmit.contents);
    }
    assert_eq!(in_flight.len(), 4);

    // The client, which acknowledges none of them, now advertises 2 datagrams.
    client.send(vec![0x11; 4]).expect("send");
    let from_client = client.poll_transmit(later(t, 200)).expect("client data").contents;
    let mut shrunk = advertising(&from_client, 2);
    server.handle_datagram(&mut shrunk, later(t, 210)).expect("handle data");

    // Four are outstanding against a window of two: nothing new goes out.
    for _ in 0..4 {
        server.send(vec![0x5A; 4]).expect("send");
    }
    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 210)), 0);

    // The client gets the four and acknowledges them, still advertising 2.
    for mut datagram in in_flight {
        client
            .handle_datagram(&mut datagram, later(t, 220))
            .expect("handle data");
    }
    while let Some(transmit) = client.poll_transmit(later(t, 300)) {
        let mut acknowledgement = advertising(&transmit.contents, 2);
        server
            .handle_datagram(&mut acknowledgement, later(t, 310))
            .expect("handle ACK");
    }

    // Nothing is outstanding: two of the four waiting go out, and no more.
    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 310)), 2);
}

/// [MS-RDPEUDP] 3.1.1.7: with uReceiveWindowSize at zero the range the sender
/// may transmit, CumAcked + 1 to CumAcked + uReceiveWindowSize, is empty, so
/// nothing new goes out until a later datagram advertises room.
// oracle: spec MS-RDPEUDP §3.1.1.7
#[test]
fn a_zero_peer_receive_window_holds_new_packets_until_it_reopens() {
    let (mut client, mut server, t) = establish_v1_pair();

    client.send(vec![0x11; 4]).expect("send");
    let from_client = client.poll_transmit(later(t, 200)).expect("client data").contents;
    let mut closed = advertising(&from_client, 0);
    server.handle_datagram(&mut closed, later(t, 210)).expect("handle data");

    for _ in 0..4 {
        server.send(vec![0x5A; 4]).expect("send");
    }
    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 210)), 0);

    client.send(vec![0x22; 4]).expect("send");
    let from_client = client.poll_transmit(later(t, 220)).expect("client data").contents;
    let mut reopened = advertising(&from_client, 3);
    server
        .handle_datagram(&mut reopened, later(t, 230))
        .expect("handle data");

    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 230)), 3);
}

// ── Receive window lifecycle ──

/// Shuttle packets between the two endpoints until neither has more to say.
fn pump(client: &mut RdpeudpConnection, server: &mut RdpeudpConnection, at: MonotonicInstant) {
    for _ in 0..10_000 {
        let mut moved = false;

        while let Some(transmit) = client.poll_transmit(at) {
            let mut bytes = transmit.contents;
            server.handle_datagram(&mut bytes, at).expect("server handles");
            moved = true;
        }

        while let Some(transmit) = server.poll_transmit(at) {
            let mut bytes = transmit.contents;
            client.handle_datagram(&mut bytes, at).expect("client handles");
            moved = true;
        }

        if !moved {
            return;
        }
    }

    panic!("the endpoints never went quiet");
}

fn drain_received(conn: &mut RdpeudpConnection) -> Vec<Vec<u8>> {
    let mut received = Vec::new();
    while let Some(event) = conn.poll_event() {
        if let Event::DataReceived(chunk) = event {
            received.push(chunk);
        }
    }
    received
}

/// [MS-RDPEUDP2] 3.1.1.2.2 moves the receive window's lower bound when an
/// acknowledgment naming those packets is sent, as well as when an AckOfAcks
/// arrives. Nothing is lost in this exchange, so the receiver never sends an
/// ACK vector and the sender never sends an AckOfAcks: the bound has to move
/// on the first of those two events or the window fills and stays full.
#[test]
fn a_clean_transfer_outlasts_the_receive_window() {
    let (mut client, mut server, t) = establish_pair();

    // Four times the 64-slot window implied by log_window_size 6.
    let chunk_count = 256usize;
    for i in 0..chunk_count {
        let byte = u8::try_from(i % 256).expect("modulo 256 fits in u8");
        client.send(vec![byte; 4]).expect("send");
    }

    pump(&mut client, &mut server, later(t, 200));

    let received = drain_received(&mut server);
    assert_eq!(received.len(), chunk_count, "the receive window stalled");

    for (i, chunk) in received.iter().enumerate() {
        let byte = u8::try_from(i % 256).expect("modulo 256 fits in u8");
        assert_eq!(chunk, &vec![byte; 4], "chunk {i} arrived out of order");
    }
}

/// Run both endpoints forward through their own timers up to `until`,
/// delivering everything they emit along the way.
fn advance(client: &mut RdpeudpConnection, server: &mut RdpeudpConnection, until: MonotonicInstant) {
    for _ in 0..1_000 {
        let next = [client.poll_timeout(), server.poll_timeout()]
            .into_iter()
            .flatten()
            .min();

        let Some(at) = next.filter(|at| *at <= until) else {
            return;
        };

        client.handle_timeout(at);
        server.handle_timeout(at);
        pump(client, server, at);
    }

    panic!("the endpoints never stopped scheduling work");
}

/// New data acknowledged retires whichever packet the retransmit timer's
/// deadline was set for. A later, still-outstanding packet must not then be
/// measured against a deadline meant for a different packet, or it can be
/// declared lost within a few milliseconds instead of a full RTO.
#[test]
fn an_ack_restarts_the_retransmit_timer_for_the_still_outstanding_packet() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xA1; 8]).expect("send");
    let a = client.poll_transmit(later(t, 500)).expect("packet A");
    let a_deadline = client.poll_timeout().expect("retransmit timer armed for A");

    client.send(vec![0xB1; 8]).expect("send");
    let _b = client.poll_transmit(later(t, 600)).expect("packet B");
    // Sending B does not touch an already-armed timer.
    assert_eq!(client.poll_timeout(), Some(a_deadline));

    let mut a_bytes = a.contents;
    server.handle_datagram(&mut a_bytes, later(t, 520)).expect("handle A");
    let ack_deadline = server.poll_timeout().expect("delayed-ACK timer armed");
    server.handle_timeout(ack_deadline);
    let ack = server.poll_transmit(ack_deadline).expect("acknowledgment");

    // Delivered 5ms before A's stale deadline: barely any protection left
    // for B under the bug, comfortably inside a fresh RTO under the fix.
    let mut ack_bytes = ack.contents;
    client
        .handle_datagram(&mut ack_bytes, later(t, 795))
        .expect("handle ack");

    let new_deadline = client.poll_timeout().expect("retransmit timer still armed for B");
    assert!(
        new_deadline > a_deadline,
        "the timer must restart from B's own outstanding state, not stay at A's stale deadline"
    );
    assert!(
        new_deadline.duration_since(later(t, 795)) >= Duration::from_millis(200),
        "the restarted deadline should reflect close to a full RTO, not a few leftover milliseconds"
    );
}

/// A packet lost on its own, with too few behind it to trip the reordering
/// threshold, has only the retransmit timer to recover it. That timer used to
/// hand the decision to a time threshold derived from an RTO it had just
/// doubled, so the threshold always sat ahead of the elapsed time and the
/// packet was never retransmitted at all.
#[test]
fn a_lone_lost_packet_is_recovered() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xA1; 8]).expect("send");
    client.send(vec![0xA2; 8]).expect("send");

    // The first packet never reaches the server.
    let _dropped = client.poll_transmit(later(t, 100)).expect("first data packet");
    let delivered = client.poll_transmit(later(t, 100)).expect("second data packet");

    let mut bytes = delivered.contents;
    server.handle_datagram(&mut bytes, later(t, 150)).expect("handle data");

    // Nothing has been delivered to the application: the second chunk is
    // waiting behind the hole.
    assert!(drain_received(&mut server).is_empty());

    advance(&mut client, &mut server, later(t, 10_000));

    assert_eq!(
        drain_received(&mut server),
        vec![vec![0xA1; 8], vec![0xA2; 8]],
        "the lost packet was never retransmitted"
    );
}

/// A cumulative ACK claims every packet through its sequence number, so it
/// cannot describe a window with a hole in it. The piggybacked path sent one
/// regardless, which tells the sender its lost packet arrived.
#[test]
fn a_hole_is_never_reported_as_a_cumulative_ack() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xA1; 8]).expect("send");
    client.send(vec![0xA2; 8]).expect("send");

    let _dropped = client.poll_transmit(later(t, 100)).expect("first data packet");
    let delivered = client.poll_transmit(later(t, 100)).expect("second data packet");

    let mut bytes = delivered.contents;
    server.handle_datagram(&mut bytes, later(t, 150)).expect("handle data");

    // Give the server data of its own, so its acknowledgment rides along on a
    // data packet rather than going out standalone.
    server.send(vec![0xB1; 8]).expect("send");
    let reply = server.poll_transmit(later(t, 200)).expect("server data packet");

    let mut reply_bytes = reply.contents;
    let (_, packet_bytes) = decode_with_prefix(&mut reply_bytes).expect("prefix");
    let packet: V2Packet = decode(packet_bytes).expect("decode");

    assert!(packet.data_body.is_some(), "the acknowledgment should be piggybacked");
    assert!(packet.ack.is_none(), "a cumulative ACK cannot describe a hole");
    assert!(packet.ack_vector.is_some(), "the hole needs a vector to describe it");
    assert!(packet.header.flags.contains(V2Flags::ACKVEC));
    assert!(!packet.header.flags.contains(V2Flags::ACK));
}

/// A cumulative ACK claiming a sequence number the sender never assigned is
/// malformed or hostile. Accepting it would drain every outstanding entry in
/// the send window as if delivered, discarding real in-flight data on a
/// single bad datagram.
#[test]
fn an_out_of_range_cumulative_ack_does_not_discard_outstanding_data() {
    let (mut client, _server, t) = establish_pair();

    client.send(vec![0xE1; 8]).expect("send");
    let _sent = client.poll_transmit(later(t, 100)).expect("data packet");

    // A cumulative ACK claiming far more than the client has ever sent.
    let bogus_ack = V2Packet {
        header: V2Header {
            flags: V2Flags::empty(),
            log_window_size: 6,
        },
        ack: Some(AckPayload {
            seq_num: 0xFFFF,
            received_ts: 0,
            send_ack_time_gap: 0,
            delay_ack_time_scale: 0,
            delay_ack_time_additions: Vec::new(),
        }),
        overhead_size: None,
        delay_ack_info: None,
        ack_of_acks: None,
        data_header: None,
        ack_vector: None,
        data_body: None,
    };
    let encoded = encode_vec(&bogus_ack).expect("encode");
    let mut wire = Vec::new();
    encode_with_prefix(&encoded, false, &mut wire).expect("prefix");
    client
        .handle_datagram(&mut wire, later(t, 160))
        .expect("handle bogus ack");

    // The data is still tracked as outstanding and gets retransmitted, which
    // proves the bogus ACK did not drain it from the send window. Compared by
    // decoded payload, not raw bytes: a retransmission piggybacks whatever
    // header and ACK state is current, so the framing legitimately differs
    // from the original send.
    let mut retransmitted = advance_to_retransmit(&mut client).expect("data packet retransmitted");
    let (_, packet_bytes) = decode_with_prefix(&mut retransmitted).expect("prefix");
    let packet: V2Packet = decode(packet_bytes).expect("decode");
    assert_eq!(
        packet.data_body.expect("retransmission carries the data").data,
        vec![0xE1; 8],
        "the outstanding packet must survive an out-of-range ACK"
    );
}

/// Acknowledging a packet resolves it and drains it off the front of the send
/// window, so the timing has to be read before that happens. Reading it after
/// finds nothing and no sample reaches the estimator from this exchange.
///
/// The handshake round trip already seeded the estimator (see
/// `handshake_seeds_rtt_estimate`), so this data-phase acknowledgment is the
/// *second* sample: it refines the existing estimate rather than setting it
/// from nothing.
#[test]
fn an_acknowledgement_produces_an_rtt_sample() {
    let (mut client, mut server, t) = establish_pair();

    // Handshake sample: SYN at t=0, SYN+ACK handled at t=50.
    assert_eq!(client.srtt(), Some(Duration::from_millis(50)));

    client.send(vec![0xC1; 16]).expect("send");
    let data = client.poll_transmit(later(t, 100)).expect("data packet");

    let mut bytes = data.contents;
    server.handle_datagram(&mut bytes, later(t, 140)).expect("handle data");

    // The delayed-ACK timer arms when the data arrives (t=140) and the
    // server's handshake-seeded 100ms srtt gives a 50ms delay, so it fires
    // at t=190: a real 50ms gap between receipt and send, encoded on the
    // wire rather than reported as zero.
    server.handle_timeout(later(t, 190));
    let ack = server.poll_transmit(later(t, 190)).expect("acknowledgment");

    // The ACK reaches the client 60ms after the server sent it, at t=250:
    // after t=190, not before it.
    let mut ack_bytes = ack.contents;
    client
        .handle_datagram(&mut ack_bytes, later(t, 250))
        .expect("handle ack");

    // Client-side elapsed since the data went out is 250 - 100 = 150ms.
    // Subtracting the real 50ms processing gap gives a 100ms sample; folding
    // the whole gap in unsubtracted, as an always-zero gap would, gives a
    // wrong 150ms sample instead. RFC 6298 Section 2.3 blends the correct
    // 100ms sample with the existing 50ms estimate:
    // srtt = 7/8 * 50ms + 1/8 * 100ms = 56.25ms.
    let srtt = client.srtt().expect("an RTT sample");
    assert_eq!(srtt, Duration::from_micros(56_250));
}

// ── Protocol version negotiation ──
//
// [MS-RDPEUDP] 1.3.2.2: the MS-RDPEUDP data transfer messages "MUST be used
// only when the version negotiated in the UDP connection initialization phase
// is version 1 or version 2". Only version 3 reaches MS-RDPEUDP2, which is the
// data transfer this crate implements, so version 3 is the only value it can
// honestly advertise or accept.

fn syn_data_ex_of(transmit: &Transmit) -> SynDataExPayload {
    let datagram: V1Datagram = decode(&transmit.contents).expect("decode");
    datagram.syn_data_ex.expect("SYNDATAEX")
}

#[test]
fn the_syn_advertises_version_3_with_the_cookie_hash() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");

    let syn = client.poll_transmit(t).expect("SYN");
    let syn_data_ex = syn_data_ex_of(&syn);

    assert_eq!(syn_data_ex.udp_ver, UdpVersion::V3);
    assert_eq!(
        syn_data_ex.cookie_hash,
        Some(TEST_COOKIE_HASH),
        "[MS-RDPEUDP] 2.2.2.9 requires the hash alongside version 3"
    );
}

#[test]
fn the_syn_ack_advertises_version_3_without_a_cookie_hash() {
    let t = now();

    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    let syn = client.poll_transmit(t).expect("SYN");
    let syn_dg: V1Datagram = decode(&syn.contents).expect("decode SYN");

    let mut server = RdpeudpConnection::accept(default_config(200), &syn_dg, t).expect("accept");
    let syn_ack = server.poll_transmit(t).expect("SYN+ACK");
    let syn_data_ex = syn_data_ex_of(&syn_ack);

    assert_eq!(syn_data_ex.udp_ver, UdpVersion::V3);
    assert_eq!(
        syn_data_ex.cookie_hash, None,
        "2.2.2.9: the hash belongs in the client's SYN and \"MUST NOT be present in any other case\""
    );
}

#[test]
fn connect_refuses_to_build_a_version_3_syn_without_a_cookie_hash() {
    let config = ConnectionConfig {
        cookie_hash: None,
        ..default_config(100)
    };

    RdpeudpConnection::connect(config, now()).expect_err("a version 3 SYN must carry the hash");
}

#[test]
fn a_server_accepts_and_settles_on_the_version_a_syn_offers_below_3() {
    let t = now();

    // 0x0002 means the MS-RDPEUDP data transfer, not MS-RDPEUDP2.
    // 2.2.2.9: cookieHash MUST NOT be present outside a version 3 SYN.
    let syn = syn_datagram(UdpVersion::V2, None);

    let mut conn = RdpeudpConnection::accept(default_config(200), &syn, t).expect("version 2 is now implemented");

    // The SYN+ACK echoes the negotiated version back, per 3.1.5.1.1's "highest
    // version supported by both endpoints", not unconditionally our maximum.
    let transmit = conn.poll_transmit(t).expect("should have SYN+ACK");
    let datagram: V1Datagram = decode(&transmit.contents).expect("valid SYN+ACK");
    let syn_data_ex = datagram.syn_data_ex.expect("SYN+ACK carries SynDataEx");
    assert_eq!(syn_data_ex.udp_ver, UdpVersion::V2);
    assert_eq!(syn_data_ex.cookie_hash, None);
}

#[test]
fn a_server_downgrades_to_version_2_on_a_syn_whose_cookie_hash_does_not_match() {
    let t = now();

    let syn = syn_datagram(UdpVersion::V3, Some([0xFF; 32]));

    // 3.1.5.1.1: an invalid cookieHash on a version 3 SYN MUST drop the
    // connection to version 2, not refuse it outright.
    let mut conn =
        RdpeudpConnection::accept(default_config(200), &syn, t).expect("a mismatched hash downgrades, not fails");

    let transmit = conn.poll_transmit(t).expect("should have SYN+ACK");
    let datagram: V1Datagram = decode(&transmit.contents).expect("valid SYN+ACK");
    let syn_data_ex = datagram.syn_data_ex.expect("SYN+ACK carries SynDataEx");
    assert_eq!(syn_data_ex.udp_ver, UdpVersion::V2);
}

/// A SYN+ACK from a server that only speaks MS-RDPEUDP, answering a client SYN
/// that offered version 3.
fn version_2_syn_ack() -> Vec<u8> {
    let syn_ack = V1Datagram {
        header: FecHeader {
            sn_source_ack: 100,
            receive_window_size: 64,
            flags: V1Flags::SYN | V1Flags::ACK | V1Flags::SYNEX,
        },
        ack_vector: None,
        ack_of_acks: None,
        syn_data: Some(SynDataPayload {
            initial_sequence_number: 200,
            upstream_mtu: 1232,
            downstream_mtu: 1232,
        }),
        correlation_id: None,
        syn_data_ex: Some(SynDataExPayload {
            syn_ex_flags: SynExFlags::VERSION_INFO_VALID,
            udp_ver: UdpVersion::V2,
            cookie_hash: None,
        }),
        data: None,
    };
    encode_vec(&syn_ack).expect("encode")
}

/// MS-RDPEUDP 1.7: a server that does not implement version 3 settles on its
/// own highest version, and the client MUST follow it down onto the
/// MS-RDPEUDP data transfer, which this crate implements for reliable
/// transport.
#[test]
fn a_client_follows_a_syn_ack_that_settles_on_version_2() {
    let t = now();
    let mut client = RdpeudpConnection::connect(default_config(100), t).expect("connect");
    client.poll_transmit(t).expect("SYN");

    let mut bytes = version_2_syn_ack();
    client
        .handle_datagram(&mut bytes, later(t, 50))
        .expect("version 2 is a version both endpoints support");
    assert!(client.is_established());

    // The final handshake ACK acknowledges the SYN+ACK in MS-RDPEUDP framing.
    let ack = client.poll_transmit(later(t, 50)).expect("final ACK");
    let ack: V1Datagram = decode(&ack.contents).expect("MS-RDPEUDP framing");
    assert!(ack.header.flags.contains(V1Flags::ACK));
    assert_eq!(ack.header.sn_source_ack, 200);
}

/// The SYN+ACK's version is "the highest version supported by both endpoints"
/// (3.1.5.1.1); one above what the SYN offered cannot be, so the client does
/// not guess at framing and timers for it.
#[test]
fn a_client_rejects_a_syn_ack_that_settles_above_its_offer() {
    let t = now();
    let config = ConnectionConfig {
        offer_version: UdpVersion::V1,
        cookie_hash: None,
        ..default_config(100)
    };
    let mut client = RdpeudpConnection::connect(config, t).expect("connect");
    client.poll_transmit(t).expect("SYN");

    let mut bytes = version_2_syn_ack();
    client
        .handle_datagram(&mut bytes, later(t, 50))
        .expect_err("the SYN offered version 1, so version 2 is not supported by both endpoints");
    assert!(!client.is_established());
}

/// A transfer longer than the window survives a loss partway through.
///
/// A retransmission carries a fresh DataSeqNum, so the lost one is never
/// filled and [MS-RDPEUDP2] 3.1.1.2.2 will not let the receiver's lower bound
/// advance over it. The AckOfAcks payload is the only way past, and 3.1.5.3
/// has the sender advertise it on exactly this event: "the Sender declares the
/// packet loss and updates its own next sequence number to wait on. It then
/// sends the AckOfAcks payload ... so that the Receiver can stop waiting for
/// any packets with lower sequence numbers to arrive."
///
/// Sending the peer's own numbers back instead leaves its window pinned on the
/// hole, and the transfer stops one window later.
#[test]
fn a_transfer_survives_a_loss_in_the_middle() {
    let (mut client, mut server, t) = establish_pair();

    // Well past the 64-slot window implied by log_window_size 6.
    let chunk_count = 200usize;
    for i in 0..chunk_count {
        let byte = u8::try_from(i % 256).expect("modulo 256 fits in u8");
        client.send(vec![byte; 4]).expect("send");
    }

    // The first packet never reaches the server.
    let _lost = client.poll_transmit(later(t, 100)).expect("first data packet");

    advance(&mut client, &mut server, later(t, 30_000));

    let received = drain_received(&mut server);
    assert_eq!(
        received.len(),
        chunk_count,
        "the transfer stalled: the receiver's window never moved past the hole"
    );

    for (i, chunk) in received.iter().enumerate() {
        let byte = u8::try_from(i % 256).expect("modulo 256 fits in u8");
        assert_eq!(chunk, &vec![byte; 4], "chunk {i} arrived out of order");
    }
}

// ── Dummy packets ──
//
// [MS-RDPEUDP2] 3.1.1.1.5: "If Packet_Type_Index is set to 8, then a dummy
// packet follows the PacketPrefixByte. A dummy packet is treated as a normal
// RDP-UDP2 packet by the UDP transport. However, loss of this packet MUST not
// generate a retransmit. In addition, the contents MUST be ignored by higher
// layers using the UDP transport."

/// Re-frame a v2 packet as a dummy, which is a property of the prefix byte
/// rather than anything in the header.
fn as_dummy(transmit: Transmit) -> Vec<u8> {
    let mut bytes = transmit.contents;
    let (_, packet) = decode_with_prefix(&mut bytes).expect("prefix");
    let packet = packet.to_vec();

    let mut wire = Vec::new();
    encode_with_prefix(&packet, true, &mut wire).expect("re-frame as dummy");
    wire
}

#[test]
fn a_dummy_packets_contents_never_reach_the_application() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xD0; 16]).expect("send");
    let data = client.poll_transmit(later(t, 100)).expect("data packet");

    let mut dummy = as_dummy(data);
    server.handle_datagram(&mut dummy, later(t, 150)).expect("handle dummy");

    assert!(
        drain_received(&mut server).is_empty(),
        "the contents of a dummy packet must be ignored by higher layers"
    );
}

/// The transport still accounts for a dummy, because 3.1.1.1.5 has it
/// "treated as a normal RDP-UDP2 packet by the UDP transport". Its sequence
/// number is filled and acknowledged like any other, so the sender is not left
/// retransmitting it forever.
#[test]
fn a_dummy_packet_is_still_acknowledged() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xD0; 16]).expect("send");
    let data = client.poll_transmit(later(t, 100)).expect("data packet");

    let mut dummy = as_dummy(data);
    server.handle_datagram(&mut dummy, later(t, 150)).expect("handle dummy");

    // The delayed-ACK timer is the sign the transport took it as a real packet.
    let deadline = server.poll_timeout().expect("a timer is armed");
    server.handle_timeout(deadline);
    let ack = server.poll_transmit(deadline).expect("an acknowledgment");

    let mut ack_bytes = ack.contents;
    let (_, packet_bytes) = decode_with_prefix(&mut ack_bytes).expect("prefix");
    let packet: V2Packet = decode(packet_bytes).expect("decode");

    assert!(
        packet.ack.is_some() || packet.ack_vector.is_some(),
        "a dummy packet should still be acknowledged"
    );
}

/// A dummy carries a ChannelSeqNum that belongs to no real datum, so taking it
/// into reassembly would leave the delivery cursor waiting on data nobody will
/// ever send. Real data on either side of it must still flow.
#[test]
fn a_dummy_does_not_disturb_the_channel_sequence() {
    let (mut client, mut server, t) = establish_pair();

    client.send(vec![0xA1; 8]).expect("send");
    let mut first = client.poll_transmit(later(t, 100)).expect("first data packet").contents;
    server.handle_datagram(&mut first, later(t, 110)).expect("handle data");
    assert_eq!(drain_received(&mut server), vec![vec![0xA1; 8]]);

    // A synthetic dummy, which is what a real sender emits: it takes a
    // DataSeqNum of its own and its ChannelSeqNum names nothing.
    let dummy = V2Packet {
        header: V2Header {
            flags: V2Flags::DATA,
            log_window_size: 6,
        },
        ack: None,
        overhead_size: None,
        delay_ack_info: None,
        ack_of_acks: None,
        data_header: Some(DataHeader { data_seq_num: 150 }),
        ack_vector: None,
        data_body: Some(DataBody {
            channel_seq_num: 900,
            data: vec![0xFF; 8],
        }),
    };

    let encoded = encode_vec(&dummy).expect("encode");
    let mut wire = Vec::new();
    encode_with_prefix(&encoded, true, &mut wire).expect("prefix as dummy");
    server.handle_datagram(&mut wire, later(t, 120)).expect("handle dummy");

    assert!(
        drain_received(&mut server).is_empty(),
        "the contents of a dummy packet must be ignored"
    );

    // Real data keeps flowing behind it.
    client.send(vec![0xA2; 8]).expect("send");
    let mut second = client
        .poll_transmit(later(t, 130))
        .expect("second data packet")
        .contents;
    server.handle_datagram(&mut second, later(t, 140)).expect("handle data");

    assert_eq!(
        drain_received(&mut server),
        vec![vec![0xA2; 8]],
        "a dummy must not disturb the channel sequence"
    );
}

// ── Segmentation ──
//
// [MS-RDPEUDP2] does not segment. 3.1.1.2.4.2 has the receiver strip the
// ChannelSeqNum and forward "the rest of the data payload to the upper layer
// immediately", and nothing in the format marks a first or last fragment, so a
// packet's payload arrives whole or not at all. Anything longer than one
// packet has to be split before it becomes packets.

/// Every datagram the connection emits fits the MTU, however much the caller
/// writes at once.
///
/// The caller above is a TLS session, which emits records up to about 16 KiB
/// and knows nothing about datagrams. Passing one of those through as a single
/// packet produces an IP-fragmented datagram thirteen times the MTU, where one
/// lost fragment destroys the whole thing and no retransmission can recover a
/// fragment.
#[test]
fn a_write_larger_than_a_packet_is_split_to_fit() {
    let (mut client, mut server, t) = establish_pair();

    let payload: Vec<u8> = (0..16_384u32)
        .map(|i| u8::try_from(i % 256).expect("modulo 256 fits in u8"))
        .collect();
    client.send(payload.clone()).expect("send");

    let mut packets = 0usize;
    let mut at = later(t, 100);
    for _ in 0..2_000 {
        let mut moved = false;

        while let Some(transmit) = client.poll_transmit(at) {
            assert!(
                transmit.contents.len() <= 1232,
                "a {} byte datagram exceeds the 1232 byte MTU",
                transmit.contents.len()
            );
            packets += 1;

            let mut bytes = transmit.contents;
            server.handle_datagram(&mut bytes, at).expect("server handles");
            moved = true;
        }

        while let Some(transmit) = server.poll_transmit(at) {
            let mut bytes = transmit.contents;
            client.handle_datagram(&mut bytes, at).expect("client handles");
            moved = true;
        }

        if !moved {
            let Some(next) = [client.poll_timeout(), server.poll_timeout()]
                .into_iter()
                .flatten()
                .min()
            else {
                break;
            };

            at = next;
            client.handle_timeout(at);
            server.handle_timeout(at);
        }
    }

    assert!(packets > 1, "16 KiB should not have gone out as one packet");

    let received: Vec<u8> = drain_received(&mut server).concat();
    assert_eq!(received, payload, "the split payload did not reassemble");
}

/// The split is sized from the negotiated MTU, not from a fixed guess.
#[test]
fn the_payload_limit_follows_the_negotiated_mtu() {
    let (client, _server, _t) = establish_pair();

    let max_payload = client.max_payload();
    assert!(max_payload > 0);
    assert!(
        max_payload + 7 + 136 <= 1232,
        "the payload limit leaves no room for framing"
    );
}

// oracle: spec MS-RDPEUDP §3.1.1.4 requires a cumulative acknowledgment for received Source Packets.
#[test]
fn the_next_ack_recovers_a_lost_ack_on_the_reliable_tunnel() {
    let (mut client, mut server, t) = establish_v1_pair();
    for n in 1..=4 {
        server.send(vec![n]).unwrap();
        let mut packet = server.poll_transmit(later(t, 150)).unwrap().contents;
        client.handle_datagram(&mut packet, later(t, 180)).unwrap();
        assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![n])));
        let mut ack = client.poll_transmit(later(t, 180)).expect("acknowledge the packet");
        if n == 4 {
            server.handle_datagram(&mut ack.contents, later(t, 210)).unwrap();
        }
    }
    assert_eq!(server.v1_stats().unwrap().send_pending, 0);
    server.handle_timeout(later(t, 1200));
    assert_eq!(data_packets_sent_unacknowledged(&mut server, later(t, 1200)), 0);
}

// oracle: spec MS-RDPEUDP §3.1.1.4. A retransmission still needs an ACK even when its payload has been delivered.
#[test]
fn a_repeated_final_source_packet_is_acknowledged_but_delivered_only_once() {
    let (mut client, mut server, t) = establish_v1_pair();
    server.send(vec![42]).unwrap();
    let mut packet = server.poll_transmit(later(t, 150)).unwrap().contents;
    client.handle_datagram(&mut packet, later(t, 180)).unwrap();
    assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![42])));
    let _lost = client.poll_transmit(later(t, 180)).unwrap();

    server.handle_timeout(later(t, 1200));
    let mut repeated = server.poll_transmit(later(t, 1200)).unwrap().contents;
    client.handle_datagram(&mut repeated, later(t, 1230)).unwrap();
    assert_eq!(client.poll_event(), None);
    let mut ack = client.poll_transmit(later(t, 1230)).expect("repeat the lost ACK");
    server.handle_datagram(&mut ack.contents, later(t, 1260)).unwrap();
    assert_eq!(server.v1_stats().unwrap().send_pending, 0);
}

// oracle: spec MS-RDPEUDP §3.1.1.4. A lost ACK must not strand a clean data stream,
// even across sequence number wrap and multiple receive windows.
#[test]
fn sustained_graphics_with_every_tenth_ack_lost_needs_no_retransmission() {
    const PACKETS: usize = 2048;
    let mut config = default_config(100);
    config.offer_version = UdpVersion::V2;
    config.cookie_hash = None;
    config.log_window_size = 9;
    let (mut client, mut server, t) = handshake(config, u32::MAX - 100);
    assert_eq!(client.poll_event(), Some(Event::Connected));
    assert_eq!(server.poll_event(), Some(Event::Connected));

    // Simulated 180 ms round trip. One 1140-byte payload per Source Packet.
    let mut sent = 0;
    let mut received = 0;
    let mut acks = 0;
    for round in 0..16 {
        let start = later(t, 100 + round * 230);
        while sent < PACKETS {
            let value = u8::try_from(sent % 251).unwrap();
            if server.send(vec![value; 1140]).is_err() {
                break;
            }
            sent += 1;
        }
        let mut replies = Vec::new();
        while let Some(mut packet) = server.poll_transmit(start) {
            let arrival = later(start, 90);
            client.handle_datagram(&mut packet.contents, arrival).unwrap();
            let value = u8::try_from(received % 251).unwrap();
            let Some(Event::DataReceived(bytes)) = client.poll_event() else {
                panic!("packet {received} was not delivered");
            };
            assert_eq!(bytes.len(), 1140);
            assert!(bytes.iter().all(|&byte| byte == value));
            received += 1;
            while let Some(ack) = client.poll_transmit(arrival) {
                replies.push((arrival, ack));
            }
        }
        // Also admit delayed or combined ACKs. The replay drops every tenth
        // actual reply, irrespective of how many Source Packets it covers.
        let flush = later(start, 140);
        client.handle_timeout(flush);
        while let Some(ack) = client.poll_transmit(flush) {
            replies.push((flush, ack));
        }
        for (sent_at, mut ack) in replies {
            acks += 1;
            if acks % 10 != 0 {
                server.handle_datagram(&mut ack.contents, later(sent_at, 90)).unwrap();
            }
        }
        server.handle_timeout(later(start, 230));
        if received == PACKETS && server.v1_stats().unwrap().send_pending == 0 {
            break;
        }
    }
    assert_eq!(received, PACKETS);
    assert!(10 <= acks, "the replay must lose at least one ACK");
    let stats = server.v1_stats().unwrap();
    assert_eq!(stats.send_pending, 0);
    // oracle: mutant retrying a Source despite a later cumulative ACK in this 180 ms replay.
    assert_eq!(stats.retransmits, 0);
}

// oracle: mutant advancing the receive floor over an unresolved gap.
// Such a receiver rejects the packet that would unblock ordered delivery.
#[test]
fn a_reset_cannot_skip_a_gap_between_retired_and_buffered_packets() {
    let (mut client, mut server, t) = establish_v1_pair();
    let at = later(t, 160);
    let mut packet = |n| {
        server.send(vec![n]).unwrap();
        server.poll_transmit(at).unwrap().contents
    };
    let mut first = packet(1);
    let mut missing = packet(2);
    let mut third = packet(3);
    client.handle_datagram(&mut first, at).unwrap();
    assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![1])));
    let _lost = client.poll_transmit(at).unwrap();
    client.handle_datagram(&mut third, at).unwrap();
    let ack = client.poll_transmit(at).unwrap();
    let reply: V1Datagram = decode(&ack.contents).unwrap();
    let elements = reply.ack_vector.unwrap().elements;
    assert_eq!(elements.len(), 3);
    assert!(elements[0].state.is_received());
    assert!(!elements[1].state.is_received());
    assert!(elements[2].state.is_received());
    assert!(client.poll_event().is_none());

    let mut reset: V1Datagram = decode(&third).unwrap();
    reset.data = None;
    reset.ack_of_acks = Some(V1AckOfAcksHeader { reset_seq_num: 203 });
    client.handle_datagram(&mut encode_vec(&reset).unwrap(), at).unwrap();
    client.handle_datagram(&mut missing, at).unwrap();
    assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![2])));
    assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![3])));

    reset.ack_of_acks = Some(V1AckOfAcksHeader { reset_seq_num: 202 });
    client.handle_datagram(&mut encode_vec(&reset).unwrap(), at).unwrap();
    let ack = client.poll_transmit(at).unwrap();
    let reply: V1Datagram = decode(&ack.contents).unwrap();
    let elements = reply.ack_vector.unwrap().elements;
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0].length, 0, "only sequence 203 remains");
}

// oracle: spec MS-RDPEUDP §3.1.1.7. An out-of-window packet has not been received.
#[test]
fn a_packet_beyond_the_receive_window_is_not_acknowledged() {
    let (mut client, mut server, t) = establish_v1_pair();
    let at = later(t, 160);
    server.send(vec![1]).unwrap();
    let source = server.poll_transmit(at).unwrap();
    let mut packet: V1Datagram = decode(&source.contents).unwrap();
    packet.data.as_mut().unwrap().header.sn_source_start = 201 + 64;
    client.handle_datagram(&mut encode_vec(&packet).unwrap(), at).unwrap();
    assert!(client.poll_event().is_none());
    assert!(client.poll_transmit(at).is_none());
    let stats = client.v1_stats().unwrap();
    assert_eq!(stats.recv_highest, 200);
}

// Expand the wire encoding independently of the transport's range matcher.
fn ack_positions(packet: &V1Datagram) -> Vec<bool> {
    packet
        .ack_vector
        .as_ref()
        .unwrap()
        .elements
        .iter()
        .flat_map(|run| core::iter::repeat_n(run.state.is_received(), usize::from(run.length) + 1))
        .collect()
}

fn v1_window(log_window_size: u8, mtu: u16) -> (RdpeudpConnection, RdpeudpConnection, MonotonicInstant) {
    let mut config = default_config(100);
    config.offer_version = UdpVersion::V2;
    config.cookie_hash = None;
    config.log_window_size = log_window_size;
    config.downstream_mtu = mtu;
    let (mut client, mut server, t) = handshake(config, 200);
    while client.poll_event().is_some() {}
    while server.poll_event().is_some() {}
    (client, server, later(t, 150))
}

// oracle: spec MS-RDPEUDP §3.1.1.4 and §3.1.5.1.2. A vector must start
// with the newest Source. Closing all holes restores cumulative coverage.
#[test]
fn a_truncated_standalone_ack_recovers_the_unconfirmed_prefix_when_the_gaps_close() {
    let (mut client, mut server, at) = v1_window(11, MTU_MIN);
    // Lose the ACKs for 512 delivered packets. Then delay every other
    // packet to force more single-position runs than one MTU can hold.
    let mut delayed = Vec::new();
    for i in 0u16..2048 {
        server.send(i.to_le_bytes().to_vec()).unwrap();
        let mut data = server.poll_transmit(at).unwrap().contents;
        if 512 <= i && i % 2 == 0 {
            delayed.push(data);
        } else {
            client.handle_datagram(&mut data, at).unwrap();
            if i < 512 {
                let _lost = client.poll_transmit(at).unwrap();
            }
        }
    }
    let mut first = client.poll_transmit(at).unwrap().contents;
    assert!(first.len() <= usize::from(MTU_MIN));
    let vector = decode::<V1Datagram>(&first).unwrap();
    assert_eq!(vector.header.sn_source_ack, 200 + 2048);
    let positions = ack_positions(&vector);
    // oracle: spec MS-RDPEUDP §2.2.2.7. The 1,132-byte MTU leaves 1,120 aligned bytes
    // after the FEC header and optional reset. Two bytes encode the vector length.
    assert_eq!(positions.len(), 1118);
    for (i, received) in positions.into_iter().enumerate() {
        assert_eq!(received, i % 2 == 0);
    }
    server.handle_datagram(&mut first, at).unwrap();
    for mut bytes in delayed {
        client.handle_datagram(&mut bytes, at).unwrap();
    }
    for i in 0u16..2048 {
        assert_eq!(client.poll_event(), Some(Event::DataReceived(i.to_le_bytes().to_vec())));
    }
    assert_eq!(client.poll_event(), None);
    let mut complete = client.poll_transmit(at).unwrap().contents;
    assert_eq!(ack_positions(&decode(&complete).unwrap()), vec![true; 2048]);
    server.handle_datagram(&mut complete, at).unwrap();
    assert_eq!(server.v1_stats().unwrap().send_pending, 0);
    assert!(server.poll_transmit(at).is_none());
}

proptest::proptest! {
    // oracle: spec MS-RDPEUDP section 3.1.5.1.2 and section 2.2.2.7.1. Compare each reported
    // position to an independent bitmap of the Sources that actually arrived.
    #[test]
    fn piggyback_truncation_preserves_every_reported_position(
        mut arrivals in proptest::collection::vec(proptest::bool::ANY, 96..256),
        mtu in MTU_MIN..=MTU_MAX,
        spare in 0usize..96,
    ) {
        let (mut client, mut server, at) = v1_window(9, mtu);
        arrivals.push(true);
        for &received in &arrivals {
            server.send(vec![1]).unwrap();
            let mut packet = server.poll_transmit(at).unwrap().contents;
            if received {
                client.handle_datagram(&mut packet, at).unwrap();
            }
        }
        client.send(vec![2; client.max_payload() - spare]).unwrap();
        let data = client.poll_transmit(at).unwrap().contents;
        proptest::prop_assert!(data.len() <= usize::from(mtu));
        let packet: V1Datagram = decode(&data).unwrap();
        proptest::prop_assert!(packet.data.is_some());
        let highest = 200 + u32::try_from(arrivals.len()).unwrap();
        proptest::prop_assert_eq!(packet.header.sn_source_ack, highest);
        arrivals.reverse();
        let positions = ack_positions(&packet);
        proptest::prop_assert!(!positions.is_empty() && arrivals.starts_with(&positions));
        if positions.len() < arrivals.len() {
            let follow_up = client.poll_transmit(at).unwrap().contents;
            let full: V1Datagram = decode(&follow_up).unwrap();
            proptest::prop_assert_eq!(full.header.sn_source_ack, highest);
            proptest::prop_assert_eq!(ack_positions(&full), arrivals);
        }
    }

    // oracle: spec MS-RDPEUDP section 3.1.1.1. Reliable transport delivers every Source in order.
    // oracle: mutant retiring a still-missing packet on a premature reset.
    // Any interleaving of valid and early resets must permit ordered delivery.
    #[test]
    fn resets_never_advance_past_an_undelivered_source(
        actions in proptest::collection::vec((0u8..3, 0u8..24), 1..96),
    ) {
        let (mut client, mut server, at) = v1_window(6, MTU_MIN);
        let mut packets: Vec<_> = (0u8..24).map(|n| {
            server.send(vec![n]).unwrap();
            server.poll_transmit(at).unwrap().contents
        }).collect();
        let mut reset: V1Datagram = decode(&packets[0]).unwrap();
        reset.data = None;
        for (action, index) in actions {
            match action {
                0 => client.handle_datagram(&mut packets[usize::from(index)].clone(), at).unwrap(),
                1 => {
                    reset.ack_of_acks = Some(V1AckOfAcksHeader { reset_seq_num: 201 + u32::from(index) });
                    client.handle_datagram(&mut encode_vec(&reset).unwrap(), at).unwrap();
                }
                _ => { let _lost = client.poll_transmit(at); }
            }
        }
        for packet in &mut packets {
            client.handle_datagram(packet, at).unwrap();
        }
        for i in 0u8..24 {
            proptest::prop_assert_eq!(client.poll_event(), Some(Event::DataReceived(vec![i])));
        }
        proptest::prop_assert_eq!(client.poll_event(), None);
    }
}
