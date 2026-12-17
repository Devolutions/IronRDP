//! Nano connections over loopback UDP sockets through the SRTP filter.
//!
//! Both peers are IronRDP's; no Windows App packet protected by the filter was captured, so the layout is the one
//! `crates/ironrdp-rdpnano/PROTOCOL.md` reads from `rdpnanoTransport.dll` 3.2611.21002.

use core::net::SocketAddr;
use core::time::Duration;
use std::io;
use std::sync::{Arc, Mutex};

use ironrdp_rdpnano::srtp::SrtpProfile;
use ironrdp_rdpnano::srtp_filter::{SrtpFilterReceiver, SrtpFilterSender};
use ironrdp_rdpnano::{ConnectionConfig, DeliveryMode, Event, NanoConnection, Role};
use ironrdp_rdpnano_tokio::NanoUdpTransport;
use tokio::net::UdpSocket;
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Graphics";
const CLIENT_KEYS: u8 = 0x11;
const SERVER_KEYS: u8 = 0x22;

fn config(role: Role) -> ConnectionConfig {
    ConnectionConfig {
        sequencer_header: true,
        ..ConnectionConfig::new(role, 0x2468)
    }
}

/// The master key and master salt of `profile` that the side `keys` names writes with.
fn keys(profile: SrtpProfile, keys: u8) -> (Vec<u8>, Vec<u8>) {
    let key = (0..profile.master_key_len())
        .map(|index| u8::try_from(index).unwrap() ^ keys)
        .collect();
    let salt = (0..profile.master_salt_len())
        .map(|index| (0x40 + u8::try_from(index).unwrap()) ^ keys)
        .collect();
    (key, salt)
}

/// The filter of a peer that writes with `local` keys and reads with `remote` keys.
fn filter(profile: SrtpProfile, local: u8, remote: u8) -> (SrtpFilterSender, SrtpFilterReceiver) {
    let (local_key, local_salt) = keys(profile, local);
    let (remote_key, remote_salt) = keys(profile, remote);
    (
        SrtpFilterSender::new(profile, &local_key, &local_salt).unwrap(),
        SrtpFilterReceiver::new(profile, &remote_key, &remote_salt).unwrap(),
    )
}

/// Forwards datagrams between the first other address that sends one and `server`, recording the client's.
async fn relay(socket: UdpSocket, server: SocketAddr, from_client: Arc<Mutex<Vec<Vec<u8>>>>) -> io::Result<()> {
    let mut buffer = vec![0; 65_535];
    let mut client = None;
    loop {
        let (length, from) = socket.recv_from(&mut buffer).await?;
        let datagram = &buffer[..length];
        if from == server {
            if let Some(client) = client {
                socket.send_to(datagram, client).await?;
            }
        } else {
            client.get_or_insert(from);
            from_client.lock().unwrap().push(datagram.to_vec());
            socket.send_to(datagram, server).await?;
        }
    }
}

// oracle: property round-trip (bytes sent on a channel arrive unchanged on the peer's channel); reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (each datagram on the wire is encrypted and carries the 2-byte trailer and the tag)
// One fixed exchange per profile: the stack runs over real UDP sockets, tasks and timers, so generated input would make
// the test slow without reaching code the exchange does not.
#[tokio::test]
async fn udp_loopback_runs_over_the_srtp_filter() {
    for (profile, tag_len) in [
        (SrtpProfile::Aes128CmHmacSha1_80, 10),
        (SrtpProfile::AeadAes128Gcm, 16),
        (SrtpProfile::AeadAes256Gcm, 16),
    ] {
        let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_socket.local_addr().unwrap();
        let relay_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_socket.local_addr().unwrap();
        let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from_client = Arc::new(Mutex::new(Vec::new()));
        let relay_task = tokio::spawn(relay(relay_socket, server_addr, Arc::clone(&from_client)));

        let server = tokio::spawn(async move {
            let (sender, receiver) = filter(profile, SERVER_KEYS, CLIENT_KEYS);
            let mut server =
                NanoUdpTransport::accept_with_srtp(server_socket, config(Role::Server), sender, receiver).await?;
            let (channel_id, name) = server.accept_channel().await?;
            assert_eq!(name, CHANNEL_NAME);
            let event = server.next_event().await?;
            assert_eq!(
                event,
                Event::ChannelData {
                    channel_id,
                    data: b"ping over SRTP".to_vec()
                }
            );
            server
                .send(channel_id, DeliveryMode::Guaranteed, b"pong over SRTP")
                .await?;
            let event = server.next_event().await?;
            assert_eq!(event, Event::ChannelClosed { channel_id });
            io::Result::Ok(())
        });

        let client = async {
            let (sender, receiver) = filter(profile, CLIENT_KEYS, SERVER_KEYS);
            let mut client =
                NanoUdpTransport::connect_with_srtp(client_socket, relay_addr, config(Role::Client), sender, receiver)
                    .await?;
            let channel_id = client.open_channel(CHANNEL_NAME).await?;
            client
                .send(channel_id, DeliveryMode::Guaranteed, b"ping over SRTP")
                .await?;
            let event = client.next_event().await?;
            assert_eq!(
                event,
                Event::ChannelData {
                    channel_id,
                    data: b"pong over SRTP".to_vec()
                }
            );
            client.close_channel(channel_id).await?;
            io::Result::Ok(())
        };

        timeout(TEST_TIMEOUT, client).await.unwrap().unwrap();
        timeout(TEST_TIMEOUT, server).await.unwrap().unwrap().unwrap();
        relay_task.abort();

        let mut plain = NanoConnection::new(config(Role::Client));
        plain.connect(0).unwrap();
        let plain_handshake = plain.poll_transmit().unwrap();
        let from_client = from_client.lock().unwrap();
        assert_eq!(
            from_client[0].len(),
            plain_handshake.len() + 2 + tag_len,
            "{profile:?}: the handshake carries the trailer and the tag"
        );
        assert_ne!(from_client[0][12..plain_handshake.len()], plain_handshake[12..]);
        assert!(
            !from_client
                .iter()
                .any(|datagram| datagram.windows(4).any(|window| window == b"ping")),
            "{profile:?}: channel data went out in the clear"
        );
    }
}

// oracle: spec RFC 3711 §3.3 (a packet that does not authenticate is discarded)
#[tokio::test]
async fn udp_srtp_server_ignores_a_client_with_other_keys() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server = tokio::spawn(async move {
        let (sender, receiver) = filter(profile, SERVER_KEYS, CLIENT_KEYS);
        NanoUdpTransport::accept_with_srtp(server_socket, config(Role::Server), sender, receiver).await
    });

    let (sender, receiver) = filter(profile, SERVER_KEYS, SERVER_KEYS);
    let client_config = ConnectionConfig {
        handshake_retry_ms: 50,
        handshake_timeout_ms: 300,
        ..config(Role::Client)
    };
    let result = timeout(
        TEST_TIMEOUT,
        NanoUdpTransport::connect_with_srtp(client_socket, server_addr, client_config, sender, receiver),
    )
    .await
    .unwrap();

    assert_eq!(result.err().map(|error| error.kind()), Some(io::ErrorKind::TimedOut));
    assert!(
        !server.is_finished(),
        "the server connected to a client without its keys"
    );
    server.abort();
}
