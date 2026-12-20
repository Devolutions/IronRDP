use std::io;

use ironrdp_rdpnano::connection::CloseReason;
use ironrdp_rdpnano::{ConnectionConfig, DeliveryMode, Event, Role};
use ironrdp_rdpnano_tokio::NanoUdpTransport;
use tokio::net::UdpSocket;
use tokio::time::{Duration, timeout};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Graphics";

fn config(role: Role) -> ConnectionConfig {
    ConnectionConfig {
        sequencer_header: true,
        ..ConnectionConfig::new(role, 0x2468)
    }
}

// oracle: property round-trip (bytes sent on a channel arrive unchanged on the peer's channel)
// One fixed message: the stack runs over real UDP sockets, tasks and timers, so generated input would make the test
// slow without reaching code the message does not.
#[tokio::test]
async fn udp_loopback_carries_channel_data_both_ways() {
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let server = tokio::spawn(async move {
        let mut server = NanoUdpTransport::accept(server_socket, config(Role::Server)).await?;
        let (channel_id, name) = server.accept_channel().await?;
        assert_eq!(name, CHANNEL_NAME);
        let event = server.next_event().await?;
        assert_eq!(
            event,
            Event::ChannelData {
                channel_id,
                data: b"ping".to_vec()
            }
        );
        server.send(channel_id, DeliveryMode::Guaranteed, b"pong").await?;
        let event = server.next_event().await?;
        assert_eq!(event, Event::ChannelClosed { channel_id });
        io::Result::Ok(server.connection_id())
    });

    let client = async {
        let mut client = NanoUdpTransport::connect(client_socket, server_addr, config(Role::Client)).await?;
        let channel_id = client.open_channel(CHANNEL_NAME).await?;
        client.send(channel_id, DeliveryMode::Guaranteed, b"ping").await?;
        let event = client.next_event().await?;
        assert_eq!(
            event,
            Event::ChannelData {
                channel_id,
                data: b"pong".to_vec()
            }
        );
        client.close_channel(channel_id).await?;
        io::Result::Ok(client.connection_id())
    };

    let client_connection_id = timeout(TEST_TIMEOUT, client).await.unwrap().unwrap();
    let server_connection_id = timeout(TEST_TIMEOUT, server).await.unwrap().unwrap().unwrap();
    assert_eq!(client_connection_id, 0x2468);
    assert_eq!(server_connection_id, 0x2468);
}

// oracle: mutant a handshake timeout reported as an error other than a timeout
#[tokio::test]
async fn udp_connect_to_a_silent_peer_times_out() {
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let config = ConnectionConfig {
        handshake_retry_ms: 50,
        handshake_timeout_ms: 200,
        ..config(Role::Client)
    };

    let result = timeout(
        TEST_TIMEOUT,
        NanoUdpTransport::connect(client_socket, silent.local_addr().unwrap(), config),
    )
    .await
    .unwrap();

    assert_eq!(result.err().map(|error| error.kind()), Some(io::ErrorKind::TimedOut));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §FIN packets
#[tokio::test]
async fn udp_loopback_closes_with_the_fin_handshake() {
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let fin_config = |role| ConnectionConfig {
        fin_magic_word: Some(0x0123_4567_89AB_CDEF),
        ..config(role)
    };

    let server = tokio::spawn(async move {
        let mut server = NanoUdpTransport::accept(server_socket, fin_config(Role::Server)).await?;
        server.next_event().await
    });
    let client = async {
        let mut client = NanoUdpTransport::connect(client_socket, server_addr, fin_config(Role::Client)).await?;
        client.close().await
    };

    let client_reason = timeout(TEST_TIMEOUT, client).await.unwrap().unwrap();
    let server_event = timeout(TEST_TIMEOUT, server).await.unwrap().unwrap().unwrap();
    assert_eq!(client_reason, CloseReason::Local);
    assert_eq!(
        server_event,
        Event::Closed {
            reason: CloseReason::Peer
        }
    );
}

// oracle: mutant a server that takes the source of a stray RTCP packet as its peer and ignores the real client
#[tokio::test]
async fn udp_accept_ignores_a_stray_packet_before_the_handshake() {
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let stray = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let server = tokio::spawn(NanoUdpTransport::accept(server_socket, config(Role::Server)));
    // An RTCP receiver report (version 2, packet type 201) from another address arrives first.
    stray
        .send_to(&[0x80, 201, 0x00, 0x01, 0, 0, 0, 0], server_addr)
        .await
        .unwrap();

    let client = timeout(
        TEST_TIMEOUT,
        NanoUdpTransport::connect(client_socket, server_addr, config(Role::Client)),
    )
    .await
    .unwrap()
    .unwrap();
    let server = timeout(TEST_TIMEOUT, server).await.unwrap().unwrap().unwrap();

    assert_eq!(server.peer_addr(), Some(client.local_addr().unwrap()));
}
