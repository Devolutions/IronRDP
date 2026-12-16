use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use ironrdp_directstream::sdp::{DataProtocol, DataSsrcs};
use ironrdp_directstream::srtp::{DtlsSide, SrtcpReceiver, SrtcpSender, SrtpProfile, SrtpReceiver, SrtpSender};
use ironrdp_directstream::xdata::{self, ReceiverConfig, RtpDataReceiver, RtpDataSender, SenderConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tracing::{debug, trace};

use crate::data_channel::{DataChannel, STREAM_BUFFER};
use crate::dtls::{DtlsAssociation, Role};

/// Largest message read from the byte stream and cut into data packets.
const MAX_MESSAGE: usize = 16 * 1024;

/// Data packets kept for retransmission.
const HISTORY: usize = 4096;

/// Bytes of received messages waiting for the reader, beyond what the byte stream buffers, above which the channel
/// fails.
///
/// The RTP mode has no flow control, so without this bound a reader that stops reading lets the peer grow the queue
/// without limit.
const MAX_UNREAD: usize = 4 * 1024 * 1024;

/// Idle time after which the sender probes for a lost tail.
const TAIL_PROBE: Duration = Duration::from_millis(200);

/// Tail probes sent per idle period.
const TAIL_PROBES: u32 = 3;

/// Time the channel keeps answering retransmission requests after it was dropped, counted from the last datagram the
/// peer sent.
const LINGER: Duration = Duration::from_secs(2);

/// Data identifier IronRDP writes in its data packet headers.
///
/// The value the Windows App client uses for the DirectStream data channel was not recovered.
// UNTESTED: whether a session host checks it.
const DATA_ID: u8 = 0;

/// SSRCs of both ends of an RTP data channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpDataParams {
    /// This end's SSRCs, as written in its session description.
    pub local: DataSsrcs,
    /// The peer's SSRCs, when its session description lists them; otherwise learned from its first data packet.
    pub remote: Option<DataSsrcs>,
}

impl RtpDataParams {
    /// Random SSRCs for this end.
    pub fn random_local() -> DataSsrcs {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        let ssrc = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let mut rtx_ssrc = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if rtx_ssrc == ssrc {
            rtx_ssrc = !ssrc;
        }
        DataSsrcs { ssrc, rtx_ssrc }
    }
}

/// Opens the data channel in the RTP mode over an established DTLS association.
///
/// Each write becomes one data message of at most 16 KiB, cut into data packets ([`xdata`]) sent as SRTP.
/// The receiving side reorders, asks for lost packets with SRTCP generic NACKs, and fails the channel when a packet is
/// still missing after ten seconds.
/// It also fails the channel when the reader leaves more than 4 MiB of received messages unread; the reader then gets
/// what the byte stream already holds, followed by the end of the stream.
/// The RTP mode has no end-of-stream signal: after the channel is dropped, it keeps answering retransmission requests
/// until the peer has been silent for two seconds, then closes the DTLS association, which the peer reads as the end of
/// the stream.
// UNTESTED: interoperability with a session host's media stack; the RTP mode carries no congestion control.
pub fn open_rtp_data_channel(association: DtlsAssociation, params: RtpDataParams) -> io::Result<DataChannel> {
    let keys = association
        .srtp_keys()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "DTLS handshake negotiated no SRTP profile"))?;
    let profile = SrtpProfile::from_id(keys.profile).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("SRTP profile {:#06x} is not supported", keys.profile),
        )
    })?;
    let side = match association.role() {
        Role::Active => DtlsSide::Client,
        Role::Passive => DtlsSide::Server,
    };
    let crypto = Crypto {
        srtp_out: SrtpSender::with_profile(profile, &keys.material, side).map_err(io::Error::other)?,
        srtp_in: SrtpReceiver::with_profile(profile, &keys.material, side).map_err(io::Error::other)?,
        srtcp_out: SrtcpSender::with_profile(profile, &keys.material, side).map_err(io::Error::other)?,
        srtcp_in: SrtcpReceiver::with_profile(profile, &keys.material, side).map_err(io::Error::other)?,
    };
    let datagrams = association
        .take_data_media()
        .ok_or_else(|| io::Error::other("data channel datagrams already taken"))?;

    let initial = RtpDataParams::random_local();
    let sender = RtpDataSender::new(SenderConfig {
        ssrc: params.local.ssrc,
        rtx_ssrc: params.local.rtx_ssrc,
        data_id: DATA_ID,
        initial_sequence: u16::try_from(initial.ssrc & 0x7FFF).unwrap_or_default(),
        initial_rtx_sequence: u16::try_from(initial.rtx_ssrc & 0x7FFF).unwrap_or_default(),
        history: HISTORY,
    })
    .map_err(io::Error::other)?;
    let mut receiver_config = ReceiverConfig::new(params.local.ssrc);
    if let Some(remote) = params.remote {
        receiver_config.remote_ssrc = Some(remote.ssrc);
        // A peer that lists a single-SSRC range without a FID group leaves the retransmission SSRC open.
        receiver_config.remote_rtx_ssrc = (remote.rtx_ssrc != remote.ssrc).then_some(remote.rtx_ssrc);
    }
    let receiver = RtpDataReceiver::new(receiver_config);

    let association = Arc::new(association);
    let (stream, local) = tokio::io::duplex(STREAM_BUFFER);
    let (local_read, mut local_write) = tokio::io::split(local);
    // The queue is unbounded so that the driver never waits for the reader and keeps answering retransmission
    // requests; `unread` bounds it instead.
    let (delivered_tx, mut delivered_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
    let unread = Arc::new(AtomicUsize::new(0));

    let writer = {
        let unread = Arc::clone(&unread);
        tokio::spawn(async move {
            while let Some(message) = delivered_rx.recv().await {
                if local_write.write_all(&message).await.is_err() {
                    break;
                }
                unread.fetch_sub(message.len(), Ordering::Relaxed);
            }
            let _ = local_write.shutdown().await;
        })
    };

    let driver = Driver {
        association: Arc::clone(&association),
        crypto,
        sender,
        receiver,
        delivered: delivered_tx,
        unread,
        writer: writer.abort_handle(),
        epoch: Instant::now(),
    };
    let task = tokio::spawn(async move {
        if let Err(error) = driver.run(local_read, datagrams, dropped_rx).await {
            debug!(%error, "DirectStream RTP data channel stopped");
        }
    });

    Ok(DataChannel::from_tasks(
        stream,
        association,
        DataProtocol::Rtp,
        vec![task, writer],
        Some(dropped_tx),
    ))
}

struct Crypto {
    srtp_out: SrtpSender,
    srtp_in: SrtpReceiver,
    srtcp_out: SrtcpSender,
    srtcp_in: SrtcpReceiver,
}

struct Driver {
    association: Arc<DtlsAssociation>,
    crypto: Crypto,
    sender: RtpDataSender,
    receiver: RtpDataReceiver,
    delivered: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes sent to `delivered` that the writer has not yet written into the byte stream.
    unread: Arc<AtomicUsize>,
    /// The task writing `delivered` into the byte stream.
    writer: AbortHandle,
    epoch: Instant,
}

enum Wake {
    Read(io::Result<usize>),
    Datagram(Option<Vec<u8>>),
    Nack,
    Probe,
    Dropped,
    Linger,
}

impl Driver {
    async fn run(
        mut self,
        mut local_read: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        mut datagrams: mpsc::Receiver<Vec<u8>>,
        mut dropped: oneshot::Receiver<()>,
    ) -> io::Result<()> {
        let mut buf = vec![0; MAX_MESSAGE];
        let mut writer_open = true;
        let mut channel_open = true;
        let mut linger_until: Option<Instant> = None;
        let mut next_probe: Option<Instant> = None;
        let mut probes_left = 0;
        loop {
            let nack_at = self.receiver.poll_timeout();
            let wake = tokio::select! {
                read = local_read.read(&mut buf), if writer_open => Wake::Read(read),
                datagram = datagrams.recv() => Wake::Datagram(datagram),
                () = sleep_until_opt(nack_at) => Wake::Nack,
                () = sleep_until_opt(next_probe) => Wake::Probe,
                _ = &mut dropped, if channel_open => Wake::Dropped,
                () = sleep_until_opt(linger_until) => Wake::Linger,
            };
            match wake {
                Wake::Read(Ok(0) | Err(_)) => writer_open = false,
                Wake::Dropped => {
                    channel_open = false;
                    linger_until = Some(Instant::now() + LINGER);
                }
                Wake::Read(Ok(len)) => {
                    let packets = self
                        .sender
                        .send(&buf[..len], self.timestamp())
                        .map_err(io::Error::other)?;
                    for packet in packets {
                        self.send_rtp(&packet).await?;
                    }
                    next_probe = Some(Instant::now() + TAIL_PROBE);
                    probes_left = TAIL_PROBES;
                }
                Wake::Datagram(None) | Wake::Linger => return Ok(()),
                Wake::Datagram(Some(datagram)) => {
                    self.handle_datagram(&datagram).await?;
                    if linger_until.is_some() {
                        linger_until = Some(Instant::now() + LINGER);
                    }
                }
                Wake::Nack => {
                    if let Some(nack) = self.receiver.handle_timeout(Instant::now()).map_err(io::Error::other)? {
                        let protected = self.crypto.srtcp_out.protect(&nack).map_err(io::Error::other)?;
                        self.association.send_datagram(protected).await?;
                    }
                }
                Wake::Probe => {
                    probes_left -= 1;
                    next_probe =
                        (probes_left > 0).then(|| Instant::now() + TAIL_PROBE * (TAIL_PROBES - probes_left + 1));
                    if let Some(probe) = self.sender.probe_tail() {
                        self.send_rtp(&probe).await?;
                    }
                }
            }
        }
    }

    async fn handle_datagram(&mut self, datagram: &[u8]) -> io::Result<()> {
        if xdata::is_rtcp(datagram) {
            let compound = match self.crypto.srtcp_in.unprotect(datagram) {
                Ok(compound) => compound,
                Err(error) => {
                    trace!(%error, "Dropping an SRTCP packet");
                    return Ok(());
                }
            };
            let retransmissions = match self.sender.handle_rtcp(&compound) {
                Ok(retransmissions) => retransmissions,
                Err(error) => {
                    trace!(%error, "Dropping an RTCP packet");
                    return Ok(());
                }
            };
            for packet in retransmissions {
                self.send_rtp(&packet).await?;
            }
            return Ok(());
        }
        let packet = match self.crypto.srtp_in.unprotect(datagram) {
            Ok(packet) => packet,
            Err(error) => {
                trace!(%error, "Dropping an SRTP packet");
                return Ok(());
            }
        };
        for message in self
            .receiver
            .receive(&packet, Instant::now())
            .map_err(io::Error::other)?
        {
            // The reader may be gone while the peer still needs answers to its retransmission requests.
            if self.delivered.is_closed() {
                continue;
            }
            let unread = self.unread.fetch_add(message.len(), Ordering::Relaxed) + message.len();
            if MAX_UNREAD < unread {
                // Delivering the rest later would hide the overflow, so the reader gets the end of the stream after
                // what the byte stream already holds.
                self.writer.abort();
                return Err(io::Error::other(format!(
                    "the reader left more than {MAX_UNREAD} bytes of the RTP data channel unread"
                )));
            }
            let _ = self.delivered.send(message);
        }
        Ok(())
    }

    async fn send_rtp(&mut self, packet: &[u8]) -> io::Result<()> {
        let protected = self.crypto.srtp_out.protect(packet).map_err(io::Error::other)?;
        self.association.send_datagram(protected).await
    }

    /// RTP timestamp at the 90 kHz clock.
    fn timestamp(&self) -> u32 {
        let ticks = self.epoch.elapsed().as_micros() * u128::from(xdata::CLOCK_RATE) / 1_000_000;
        u32::try_from(ticks & u128::from(u32::MAX)).unwrap_or_default()
    }
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => core::future::pending().await,
    }
}
