use core::net::{IpAddr, Ipv4Addr};

use ironrdp_connector::sspi::{self, Error, ErrorKind};
use ironrdp_connector::{ConnectorResult, custom_err, general_err};
use reqwest::Client;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};
use url::Url;

use crate::NetworkClient;

pub struct ReqwestNetworkClient {
    client: Option<Client>,
}

impl NetworkClient for ReqwestNetworkClient {
    async fn send(&mut self, network_request: &sspi::generator::NetworkRequest) -> ConnectorResult<Vec<u8>> {
        ReqwestNetworkClient::send_request(self, network_request).await
    }

    /// Runs `f` on Tokio's blocking thread pool, which a current-thread runtime also provides.
    async fn run_blocking<F, T>(&mut self, f: F) -> ConnectorResult<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| custom_err!("blocking task", e))
    }
}

impl ReqwestNetworkClient {
    pub fn new() -> Self {
        Self { client: None }
    }

    pub async fn send_request<'a>(
        &'a mut self,
        request: &'a sspi::generator::NetworkRequest,
    ) -> ConnectorResult<Vec<u8>> {
        match &request.protocol {
            sspi::network_client::NetworkProtocol::Tcp => self.send_tcp(&request.url, &request.data).await,
            sspi::network_client::NetworkProtocol::Udp => self.send_udp(&request.url, &request.data).await,
            sspi::network_client::NetworkProtocol::Http | sspi::network_client::NetworkProtocol::Https => {
                self.send_http(&request.url, &request.data).await
            }
        }
    }

    async fn send_tcp(&self, url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
        let addr = format!("{}:{}", url.host_str().unwrap_or_default(), url.port().unwrap_or(88));

        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| Error::new(ErrorKind::NoAuthenticatingAuthority, format!("{e:?}")))
            .map_err(|e| custom_err!("failed to send KDC request over TCP", e))?;

        stream
            .write(data)
            .await
            .map_err(|e| Error::new(ErrorKind::NoAuthenticatingAuthority, format!("{e:?}")))
            .map_err(|e| custom_err!("failed to send KDC request over TCP", e))?;

        let len = stream
            .read_u32()
            .await
            .map_err(|e| Error::new(ErrorKind::NoAuthenticatingAuthority, format!("{e:?}")))
            .map_err(|e| custom_err!("failed to send KDC request over TCP", e))?;

        let len = usize::try_from(len)
            .map_err(|_| general_err!("invalid buffer length: out of range integral type conversion"))?;

        let mut buf = vec![0; len + 4];
        // Write the length prefix back as a big-endian u32 (matching the wire format).
        // `len` was originally read as a `u32` so this conversion cannot fail.
        let len_u32 = u32::try_from(len).map_err(|_| general_err!("KDC TCP response length overflows u32"))?;
        buf[0..4].copy_from_slice(&len_u32.to_be_bytes());

        stream
            .read_exact(&mut buf[4..])
            .await
            .map_err(|e| Error::new(ErrorKind::NoAuthenticatingAuthority, format!("{e:?}")))
            .map_err(|e| custom_err!("failed to send KDC request over TCP", e))?;

        Ok(buf)
    }

    async fn send_udp(&self, url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
        let udp_socket = UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .map_err(|e| custom_err!("cannot bind UDP socket", e))?;

        let addr = format!("{}:{}", url.host_str().unwrap_or_default(), url.port().unwrap_or(88));

        udp_socket
            .send_to(data, addr)
            .await
            .map_err(|e| custom_err!("failed to send UDP request", e))?;

        // 48 000 bytes: default maximum token len in Windows
        let mut buf = vec![0; 0xbb80];

        let n = udp_socket
            .recv(&mut buf)
            .await
            .map_err(|e| custom_err!("failed to receive UDP request", e))?;
        let buf = &buf[0..n];

        let mut reply_buf = Vec::with_capacity(n + 4);
        let n = u32::try_from(n).map_err(|e| custom_err!("invalid length", e))?;
        reply_buf.extend_from_slice(&n.to_be_bytes());
        reply_buf.extend_from_slice(buf);

        Ok(reply_buf)
    }

    async fn send_http(&mut self, url: &Url, data: &[u8]) -> ConnectorResult<Vec<u8>> {
        #[cfg(feature = "reqwest-rustls-ring")]
        #[expect(deprecated)]
        {
            // `rustls-no-provider` bundles no crypto provider. Install ring unless the process already set a default.
            let _ = rustls::crypto::ring::default_provider().install_default();
        }

        let client = self.client.get_or_insert_with(Client::new);

        let response = client
            .post(url.clone())
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| custom_err!("failed to send KDC request over proxy", e))?
            .error_for_status()
            .map_err(|e| custom_err!("KdcProxy", e))?;

        let body = response
            .bytes()
            .await
            .map_err(|e| custom_err!("failed to receive KDC response", e))?;

        // The type bytes::Bytes has a special From implementation for Vec<u8>.
        let body = Vec::from(body);

        Ok(body)
    }
}

impl Default for ReqwestNetworkClient {
    fn default() -> Self {
        Self::new()
    }
}
