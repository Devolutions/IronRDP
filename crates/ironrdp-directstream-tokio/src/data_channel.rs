use core::any::Any;
use core::fmt;
use core::net::{Ipv4Addr, SocketAddr};
use core::pin::Pin;
use core::task::{Context, Poll};
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use ironrdp_directstream::sdp::{DATA_CHANNEL_LABEL, DataProtocol, SCTP_PORT};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tracing::debug;
use webrtc_data::data_channel::{Config as ChannelConfig, DataChannel as SctpChannel};
use webrtc_data::message::message_channel_open::ChannelType;
use webrtc_sctp::association::{Association, Config as AssociationConfig};
use webrtc_util::conn::Conn;

use crate::dtls::{DtlsAssociation, Role};

/// Largest message written to the data channel; WebRTC peers accept 16 KiB messages without negotiation.
const MAX_MESSAGE: usize = 16 * 1024;

/// Unsent bytes above which writes pause.
const HIGH_WATER_MARK: usize = 1024 * 1024;

/// Unsent bytes below which paused writes resume.
const LOW_WATER_MARK: usize = 256 * 1024;

/// Bytes buffered between the data channel and its reader or writer.
pub(crate) const STREAM_BUFFER: usize = 64 * 1024;

/// SCTP receive buffer.
const RECEIVE_BUFFER: u32 = 1024 * 1024;

/// The DirectStream data channel, read and written as an RDP byte stream.
///
/// With SCTP ([`open_data_channel`]) it is the WebRTC data channel `main-channel` ([RFC 8832] DCEP over SCTP over
/// DTLS): reliable and ordered, opened by the DTLS client on an even stream ID.
/// Writes pause while more than 1 MiB waits in the SCTP send queue and resume once it drains below 256 KiB.
/// Dropping the channel closes the SCTP association and then the DTLS association.
///
/// With RTP ([`crate::open_rtp_data_channel`]) it is the media stack's RTP data framing over SRTP.
///
/// [RFC 8832]: https://www.rfc-editor.org/rfc/rfc8832
pub struct DataChannel {
    stream: DuplexStream,
    association: Arc<DtlsAssociation>,
    protocol: DataProtocol,
    sctp: Option<Arc<Association>>,
    tasks: Vec<JoinHandle<()>>,
    /// Dropped with the channel, which tells its tasks.
    _dropped: Option<oneshot::Sender<()>>,
}

impl fmt::Debug for DataChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataChannel")
            .field("protocol", &self.protocol)
            .field("dtls", &self.association)
            .finish_non_exhaustive()
    }
}

impl DataChannel {
    /// A channel whose byte stream `stream` is served by `tasks`.
    pub(crate) fn from_tasks(
        stream: DuplexStream,
        association: Arc<DtlsAssociation>,
        protocol: DataProtocol,
        tasks: Vec<JoinHandle<()>>,
        dropped: Option<oneshot::Sender<()>>,
    ) -> Self {
        Self {
            stream,
            association,
            protocol,
            sctp: None,
            tasks,
            _dropped: dropped,
        }
    }

    /// The DTLS association under the channel, for its peer certificate and SRTP keys.
    pub fn dtls(&self) -> &Arc<DtlsAssociation> {
        &self.association
    }

    /// How the channel travels.
    pub fn protocol(&self) -> DataProtocol {
        self.protocol
    }

    /// Whether both directions of the channel have stopped.
    pub fn is_finished(&self) -> bool {
        self.tasks.iter().all(JoinHandle::is_finished)
    }
}

impl Drop for DataChannel {
    fn drop(&mut self) {
        if let Some(sctp) = self.sctp.take() {
            tokio::spawn(async move {
                let _ = sctp.close().await;
            });
        }
    }
}

impl AsyncRead for DataChannel {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for DataChannel {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Opens the data channel over an established DTLS association.
///
/// The DTLS client is the SCTP client and opens `main-channel`; the DTLS server accepts it.
pub async fn open_data_channel(association: DtlsAssociation) -> io::Result<DataChannel> {
    let association = Arc::new(association);
    let conn: Arc<dyn Conn + Send + Sync> = Arc::new(DtlsConn {
        association: Arc::clone(&association),
    });
    let config = AssociationConfig {
        net_conn: conn,
        max_receive_buffer_size: RECEIVE_BUFFER,
        max_message_size: 0,
        mtu: 0,
        name: String::from("directstream"),
        remote_port: SCTP_PORT,
        local_port: SCTP_PORT,
    };
    let role = association.role();
    let sctp = Arc::new(
        match role {
            Role::Active => Association::client(config).await,
            Role::Passive => Association::server(config).await,
        }
        .map_err(io::Error::other)?,
    );

    let channel = match role {
        Role::Active => {
            let config = ChannelConfig {
                channel_type: ChannelType::Reliable,
                negotiated: false,
                priority: 0,
                reliability_parameter: 0,
                label: DATA_CHANNEL_LABEL.to_owned(),
                protocol: String::new(),
                max_message_size: 0,
            };
            // The DTLS client allocates even stream identifiers.
            SctpChannel::dial(&sctp, 0, config).await
        }
        Role::Passive => SctpChannel::accept(&sctp, ChannelConfig::default(), &Vec::<SctpChannel>::new()).await,
    }
    .map_err(io::Error::other)?;
    if channel.config.label != DATA_CHANNEL_LABEL {
        debug!(label = %channel.config.label, "Peer opened an unexpected data channel label");
    }

    let channel = Arc::new(channel);
    let drained = Arc::new(Notify::new());
    channel.set_buffered_amount_low_threshold(LOW_WATER_MARK);
    {
        let drained = Arc::clone(&drained);
        channel.on_buffered_amount_low(Box::new(move || {
            let drained = Arc::clone(&drained);
            Box::pin(async move { drained.notify_waiters() })
        }));
    }

    let (stream, local) = tokio::io::duplex(STREAM_BUFFER);
    let (mut local_read, mut local_write) = tokio::io::split(local);

    let reader = {
        let channel = Arc::clone(&channel);
        tokio::spawn(async move {
            let mut buf = vec![0; MAX_MESSAGE * 4];
            loop {
                match channel.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(len) => {
                        if local_write.write_all(&buf[..len]).await.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        debug!(%error, "DirectStream data channel read stopped");
                        break;
                    }
                }
            }
            let _ = local_write.shutdown().await;
        })
    };

    let writer = tokio::spawn(async move {
        let mut buf = vec![0; MAX_MESSAGE];
        loop {
            let len = match local_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(len) => len,
            };
            // Pause while the send queue is above the high-water mark; resume once it drains.
            while HIGH_WATER_MARK < channel.buffered_amount() {
                let notified = drained.notified();
                if channel.buffered_amount() <= LOW_WATER_MARK {
                    break;
                }
                notified.await;
            }
            if let Err(error) = channel.write(&Bytes::copy_from_slice(&buf[..len])).await {
                debug!(%error, "DirectStream data channel write stopped");
                break;
            }
        }
        let _ = channel.close().await;
    });

    Ok(DataChannel {
        stream,
        association,
        protocol: DataProtocol::Sctp,
        sctp: Some(sctp),
        tasks: vec![reader, writer],
        _dropped: None,
    })
}

/// Carries SCTP packets as DTLS application data records.
struct DtlsConn {
    association: Arc<DtlsAssociation>,
}

fn unspecified() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
}

#[async_trait]
impl Conn for DtlsConn {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Err(webrtc_util::Error::Other(String::from(
            "DTLS association is already connected",
        )))
    }

    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        let record = self
            .association
            .recv()
            .await
            .ok_or_else(|| webrtc_util::Error::Io(io::Error::from(io::ErrorKind::UnexpectedEof).into()))?;
        let target = buf.get_mut(..record.len()).ok_or(webrtc_util::Error::ErrBufferShort)?;
        target.copy_from_slice(&record);
        Ok(record.len())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        let len = self.recv(buf).await?;
        Ok((len, self.remote_addr().unwrap_or_else(unspecified)))
    }

    async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
        self.association
            .send(buf.to_vec())
            .await
            .map_err(|error| webrtc_util::Error::Io(error.into()))?;
        Ok(buf.len())
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> webrtc_util::Result<usize> {
        self.send(buf).await
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(unspecified())
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.association.peer_addr()
    }

    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}
