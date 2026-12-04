//! A bounded, single-use raw transport for embedding experiments.

use core::net::SocketAddr;
use std::io;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::Mutex;

/// Maximum bytes buffered in each direction, excluding the host's own buffers.
pub const RAW_TRANSPORT_CAPACITY: usize = 64 * 1024;

/// The client-owned half of a raw transport.
pub struct RawTransport {
    stream: DuplexStream,
    client_addr: SocketAddr,
}

/// The host-owned half of a raw transport.
///
/// The host must pump both directions concurrently and retain unsent bytes after a partial write.
/// Dropping this value closes both directions once outstanding operations have ended.
pub struct RawTransportHost {
    reader: Mutex<ReadHalf<DuplexStream>>,
    writer: Mutex<WriteHalf<DuplexStream>>,
}

impl RawTransport {
    /// Creates a bounded stream pair using the connected socket's local address.
    pub fn new(client_addr: SocketAddr) -> (Self, RawTransportHost) {
        let (stream, host) = tokio::io::duplex(RAW_TRANSPORT_CAPACITY);
        let (reader, writer) = tokio::io::split(host);
        (
            Self { stream, client_addr },
            RawTransportHost {
                reader: Mutex::new(reader),
                writer: Mutex::new(writer),
            },
        )
    }

    pub(super) fn into_parts(self) -> (DuplexStream, SocketAddr) {
        (self.stream, self.client_addr)
    }
}

impl RawTransportHost {
    /// Reads bytes destined for the network, returning zero after the client closes its write side.
    ///
    /// A zero-length buffer also returns zero and cannot be used to detect EOF.
    /// Dropping a pending read does not consume any bytes.
    pub async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.lock().await.read(buffer).await
    }

    /// Writes bytes received from the network and returns the number accepted.
    ///
    /// The caller must retry the remaining bytes before reading more from the network.
    /// Dropping a pending write does not accept any bytes.
    pub async fn write(&self, buffer: &[u8]) -> io::Result<usize> {
        self.writer.lock().await.write(buffer).await
    }

    /// Delivers network EOF to the client after any previously accepted bytes.
    pub async fn shutdown_write(&self) -> io::Result<()> {
        self.writer.lock().await.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use tokio::net::{TcpListener, TcpStream};

    use crate::config::{ConfigBuilder, Destination, TransportKind};
    use crate::rdp::{RdpClient, RdpOutputEvent};

    const LOCAL_ADDR: SocketAddr = SocketAddr::V4(core::net::SocketAddrV4::new(core::net::Ipv4Addr::LOCALHOST, 1234));

    fn config_builder(port: u16) -> ConfigBuilder {
        ConfigBuilder::new()
            .with_destination(Destination::from_parts("127.0.0.1", port))
            .with_username("user")
            .with_password("password")
            .with_client_build(1)
            .with_client_dir(r"C:\")
            .with_platform(ironrdp_pdu::rdp::capability_sets::MajorPlatformType::WINDOWS)
            .with_client_name("client")
    }

    #[tokio::test]
    async fn partial_writes_preserve_order_and_apply_backpressure() {
        // oracle: a bounded stream preserves all accepted bytes in order.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (mut client, _) = transport.into_parts();
        let input = vec![42; RAW_TRANSPORT_CAPACITY + 1];
        assert_eq!(host.write(&input).await.unwrap(), RAW_TRANSPORT_CAPACITY);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), host.write(&input[RAW_TRANSPORT_CAPACITY..]))
                .await
                .is_err()
        );
        let mut received = vec![0; RAW_TRANSPORT_CAPACITY];
        client.read_exact(&mut received).await.unwrap();
        assert_eq!(received, input[..RAW_TRANSPORT_CAPACITY]);
        assert_eq!(host.write(&input[RAW_TRANSPORT_CAPACITY..]).await.unwrap(), 1);
        let mut last = [0];
        client.read_exact(&mut last).await.unwrap();
        assert_eq!(last, [42]);
    }

    #[tokio::test]
    async fn client_writes_are_bounded_and_host_reads_can_be_partial() {
        // oracle: a stalled host applies bounded backpressure without losing or reordering bytes.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (mut client, _) = transport.into_parts();
        let input = vec![19; RAW_TRANSPORT_CAPACITY + 1];
        assert_eq!(client.write(&input).await.unwrap(), RAW_TRANSPORT_CAPACITY);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                client.write(&input[RAW_TRANSPORT_CAPACITY..])
            )
            .await
            .is_err()
        );
        let mut received = vec![0; RAW_TRANSPORT_CAPACITY];
        let first = host.read(&mut received[..17]).await.unwrap();
        assert_eq!(first, 17);
        let mut offset = first;
        while offset < received.len() {
            offset += host.read(&mut received[offset..]).await.unwrap();
        }
        assert_eq!(received, input[..RAW_TRANSPORT_CAPACITY]);
        assert_eq!(client.write(&input[RAW_TRANSPORT_CAPACITY..]).await.unwrap(), 1);
        let mut last = [0];
        assert_eq!(host.read(&mut last).await.unwrap(), 1);
        assert_eq!(last, [19]);
    }

    #[tokio::test]
    async fn cancelled_read_preserves_following_bytes() {
        // oracle: cancelling a pending read must not consume later network bytes.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (mut client, _) = transport.into_parts();
        let mut buffer = [0; 3];
        assert!(
            tokio::time::timeout(Duration::from_millis(20), host.read(&mut buffer))
                .await
                .is_err()
        );
        client.write_all(b"abc").await.unwrap();
        assert_eq!(host.read(&mut buffer).await.unwrap(), 3);
        assert_eq!(&buffer, b"abc");
    }

    #[tokio::test]
    async fn eof_and_peer_drop_reach_the_other_side() {
        // oracle: shutdown drains previously accepted bytes before EOF, and a dropped peer closes the stream.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (mut client, _) = transport.into_parts();
        host.write(b"abc").await.unwrap();
        host.shutdown_write().await.unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"abc");
        drop(client);
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
        assert!(host.write(b"x").await.is_err());
    }

    #[tokio::test]
    async fn dropping_host_closes_both_client_directions() {
        // oracle: the owner releases the raw stream when it drops the host half.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (mut client, _) = transport.into_parts();
        drop(host);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        assert!(client.write(b"x").await.is_err());
    }

    #[tokio::test]
    async fn dropping_client_wakes_a_backpressured_host_writer() {
        // oracle: closing the client must release a host write waiting for buffer space.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let (client, _) = transport.into_parts();
        assert_eq!(
            host.write(&vec![1; RAW_TRANSPORT_CAPACITY]).await.unwrap(),
            RAW_TRANSPORT_CAPACITY
        );
        let writer = async { host.write(b"x").await };
        let close = async {
            tokio::task::yield_now().await;
            drop(client);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(writer, close) })
            .await
            .unwrap();
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn raw_transport_carries_client_negotiation_over_loopback() {
        // oracle: a host-supplied raw socket carries the client's negotiation and EOF becomes a connection failure.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = listener.local_addr().unwrap();
        let mut network = TcpStream::connect(destination).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let (transport, host) = RawTransport::new(network.local_addr().unwrap());
        let config = config_builder(destination.port()).build().unwrap();
        let (output, mut receiver) = crate::output_channel::output_channel(8);
        let client = RdpClient::new(config, output).with_raw_transport(transport).unwrap();
        let pump = async {
            let mut buffer = [0; 4096];
            let count = host.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            network.write_all(&buffer[..count]).await.unwrap();
            let mut received = vec![0; count];
            server.read_exact(&mut received).await.unwrap();
            assert_eq!(received, buffer[..count]);
            drop(server);
            assert_eq!(network.read(&mut buffer).await.unwrap(), 0);
            host.shutdown_write().await.unwrap();
            assert!(matches!(
                receiver.recv().await,
                Some(RdpOutputEvent::ConnectionFailure(_))
            ));
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(client.run(), pump);
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cancellation_closes_a_pending_client_negotiation() {
        // oracle: immediate close interrupts negotiation and closes the raw stream.
        let (transport, host) = RawTransport::new(LOCAL_ADDR);
        let config = config_builder(3389).build().unwrap();
        let (output, _receiver) = crate::output_channel::output_channel(8);
        let client = RdpClient::new(config, output).with_raw_transport(transport).unwrap();
        let closer = client.input_sender();
        let pump = async {
            let mut buffer = [0; 4096];
            assert_ne!(host.read(&mut buffer).await.unwrap(), 0);
            closer.request_close();
            while host.read(&mut buffer).await.unwrap() != 0 {}
            assert!(host.write(b"x").await.is_err());
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(client.run(), pump);
        })
        .await
        .unwrap();
    }

    #[test]
    fn raw_transport_rejects_configuration_without_tls() {
        // oracle: a raw stream must not bypass the client's TLS security upgrade.
        let (transport, _host) = RawTransport::new(LOCAL_ADDR);
        let config = config_builder(3389).with_tls(false).build().unwrap();
        let (output, _) = crate::output_channel::output_channel(8);
        assert!(RdpClient::new(config, output).with_raw_transport(transport).is_err());
    }

    #[test]
    fn raw_transport_rejects_rdcleanpath() {
        // oracle: raw host streams cannot replace an already configured proxy transport.
        let (transport, _host) = RawTransport::new(LOCAL_ADDR);
        let config = config_builder(3389)
            .with_transport(TransportKind::RDCleanPath {
                url: "wss://proxy.example".parse().unwrap(),
            })
            .with_rdcleanpath_token("token")
            .build()
            .unwrap();
        let (output, _) = crate::output_channel::output_channel(8);
        assert!(RdpClient::new(config, output).with_raw_transport(transport).is_err());
    }

    #[cfg(feature = "udp")]
    #[test]
    fn raw_transport_rejects_udp() {
        // oracle: a raw stream cannot open a UDP path outside the host transport.
        let (transport, _host) = RawTransport::new(LOCAL_ADDR);
        let config = config_builder(3389).with_udp_transport(true).build().unwrap();
        let (output, _) = crate::output_channel::output_channel(8);
        assert!(RdpClient::new(config, output).with_raw_transport(transport).is_err());
    }
}
