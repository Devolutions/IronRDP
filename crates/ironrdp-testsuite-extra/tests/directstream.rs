//! DirectStream transport tests against a loopback peer.
//!
//! The peer uses the same mapping as `ironrdp-directstream-tokio` (ICE, DTLS 1.2, SCTP, the `main-channel` data
//! channel, or the RTP data mode); it is not a Microsoft session host.

use core::net::SocketAddr;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::{SinkExt as _, StreamExt as _};
use ironrdp_directstream::media::{MediaChannels, MediaFrameSink, PixelFormat, VideoFrame};
use ironrdp_directstream::ngc;
use ironrdp_directstream::orchestration::DirectStreamParameters;
use ironrdp_directstream::pin::CertificatePin;
use ironrdp_directstream::sdp::{DataProtocol, DataProtocols, DataSsrcs};
use ironrdp_directstream::session::{CloseReason, SessionConfig, TokenPurpose};
use ironrdp_directstream::srtp::{DtlsSide, SrtpProfile, SrtpSender};
use ironrdp_directstream::trouter::{CONNECTED_EVENT, Frame, FrameKind, RECONNECT_EVENT};
use ironrdp_directstream::xdata::{DATA_PAYLOAD_TYPE, RTX_PAYLOAD_TYPE, is_data_rtp};
use ironrdp_directstream_tokio::{
    ConnectFailure, ConnectOptions, DataChannel, DatagramTransport, DtlsAssociation, DtlsIdentity, Ic3Config,
    Ic3Signaling, PendingAnswer, Role, RtpDataParams, SessionAnswer, SessionChannel, SessionTerminated,
    SessionTermination, SessionTerminator, Signaling, StartSessionRequest, StreamConnector, TokenSource, VideoStream,
    WebSocketStreamIo, connect_session, establish, open_data_channel, open_rtp_data_channel, session_termination,
    spawn_video_receiver,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;

const LOOPBACK: &str = "127.0.0.1:0";
pub(crate) const DEADLINE: Duration = Duration::from_secs(10);

/// How long the loopback calling service's client waits for a new token before asking again.
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);

pub(crate) fn identity() -> DtlsIdentity {
    let certified = rcgen::generate_simple_self_signed(vec!["directstream".to_owned()]).expect("certificate");
    DtlsIdentity::new(certified.cert.der().to_vec(), certified.signing_key.serialize_der())
}

fn accept_all(_: &[u8]) -> io::Result<()> {
    Ok(())
}

/// A UDP socket shared with the test, so it can inject raw datagrams beside the DTLS engine.
#[derive(Clone)]
pub(crate) struct SharedSocket(Arc<UdpSocket>);

impl DatagramTransport for SharedSocket {
    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(buf).await
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.recv(buf).await
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.0.peer_addr().ok()
    }
}

/// Binds the session host's socket and runs the passive handshake with the first client that reaches it.
async fn spawn_host(identity: DtlsIdentity) -> (SocketAddr, JoinHandle<io::Result<(DtlsAssociation, SharedSocket)>>) {
    let socket = UdpSocket::bind(LOOPBACK).await.expect("bind host");
    let addr = socket.local_addr().expect("host address");
    let task = tokio::spawn(async move {
        let mut probe = [0u8; 2048];
        let (_, client) = socket.peek_from(&mut probe).await?;
        socket.connect(client).await?;
        let socket = SharedSocket(Arc::new(socket));
        let mut verify = accept_all;
        let association = establish(
            socket.clone(),
            Role::Passive,
            &identity,
            &mut verify,
            Instant::now() + DEADLINE,
        )
        .await?;
        Ok((association, socket))
    });
    (addr, task)
}

pub(crate) async fn associated_pair(
    client: &DtlsIdentity,
    host: &DtlsIdentity,
) -> (DtlsAssociation, DtlsAssociation, SharedSocket) {
    let (host_addr, host_task) = spawn_host(host.clone()).await;
    let socket = UdpSocket::bind(LOOPBACK).await.expect("bind client");
    socket.connect(host_addr).await.expect("connect client");
    let mut verify = accept_all;
    let client_association = establish(socket, Role::Active, client, &mut verify, Instant::now() + DEADLINE)
        .await
        .expect("client handshake");
    let (host_association, host_socket) = host_task.await.expect("host task").expect("host handshake");
    (client_association, host_association, host_socket)
}

async fn channel_pair() -> (DataChannel, DataChannel) {
    let (client, host, _) = associated_pair(&identity(), &identity()).await;
    let (client, host) = tokio::join!(open_data_channel(client), open_data_channel(host));
    (client.expect("client channel"), host.expect("host channel"))
}

// oracle: spec RFC 5764 §4.2
#[tokio::test]
async fn dtls_exchanges_certificates_records_and_srtp_keys() {
    let client = identity();
    let host = identity();
    let (client_association, host_association, _) = associated_pair(&client, &host).await;

    assert_eq!(client_association.peer_certificate(), host.certificate_der());
    assert_eq!(host_association.peer_certificate(), client.certificate_der());
    let client_keys = client_association.srtp_keys().expect("client SRTP keys");
    let host_keys = host_association.srtp_keys().expect("host SRTP keys");
    assert_eq!(client_keys.material, host_keys.material);
    assert_eq!(client_keys.profile, host_keys.profile);

    client_association.send(b"record".to_vec()).await.expect("send");
    assert_eq!(host_association.recv().await.expect("record"), b"record");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Data channel
#[tokio::test]
async fn data_channel_moves_rdp_bytes_both_ways() {
    let (mut client, mut host) = channel_pair().await;

    // An X.224 connection request, then a payload larger than the send queue's high-water mark.
    let request = [0x03, 0x00, 0x00, 0x0B, 0x06, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00];
    client.write_all(&request).await.expect("client write");
    let mut received = [0u8; 11];
    host.read_exact(&mut received).await.expect("host read");
    assert_eq!(received, request);

    let large: Vec<u8> = (0..=250u8).cycle().take(3 * 1024 * 1024).collect();
    let expected = large.clone();
    let writer = tokio::spawn(async move {
        host.write_all(&large).await.expect("host write");
        host
    });
    let mut received = vec![0u8; expected.len()];
    tokio::time::timeout(Duration::from_secs(60), client.read_exact(&mut received))
        .await
        .expect("large payload in time")
        .expect("client read");
    assert!(received == expected, "payload corrupted");
    drop(writer.await.expect("writer"));
}

// oracle: spec RFC 8831 §6.7
#[tokio::test]
async fn data_channel_shutdown_reaches_the_peer_as_end_of_stream() {
    let (mut client, mut host) = channel_pair().await;
    client.shutdown().await.expect("shutdown");
    let mut buf = [0u8; 16];
    let read = tokio::time::timeout(DEADLINE, host.read(&mut buf))
        .await
        .expect("end of stream in time")
        .expect("read");
    assert_eq!(read, 0);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DTLS and pinning
#[tokio::test]
async fn verifier_error_aborts_the_handshake() {
    let (host_addr, _host_task) = spawn_host(identity()).await;
    let socket = UdpSocket::bind(LOOPBACK).await.expect("bind client");
    socket.connect(host_addr).await.expect("connect client");
    let mut reject = |_: &[u8]| -> io::Result<()> { Err(io::Error::new(io::ErrorKind::PermissionDenied, "pin")) };
    let error = establish(
        socket,
        Role::Active,
        &identity(),
        &mut reject,
        Instant::now() + DEADLINE,
    )
    .await
    .expect_err("rejected peer");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
#[tokio::test]
async fn silent_peer_times_out() {
    let silent = UdpSocket::bind(LOOPBACK).await.expect("bind silent peer");
    let socket = UdpSocket::bind(LOOPBACK).await.expect("bind client");
    socket
        .connect(silent.local_addr().expect("address"))
        .await
        .expect("connect client");
    let mut verify = accept_all;
    let error = establish(
        socket,
        Role::Active,
        &identity(),
        &mut verify,
        Instant::now() + Duration::from_millis(300),
    )
    .await
    .expect_err("no handshake");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

/// A UDP socket that drops some of the RTP data mode packets it sends: every seventh data packet and every fourth
/// retransmission, starting with the first; and the first DTLS alerts, as many as [`Losses::alerts_to_drop`] says.
struct LossySocket {
    socket: UdpSocket,
    data_sent: AtomicUsize,
    retransmissions_sent: AtomicUsize,
    dropped: Arc<Losses>,
}

#[derive(Default)]
struct Losses {
    data: AtomicUsize,
    retransmissions: AtomicUsize,
    /// DTLS alert records still to drop.
    alerts_to_drop: AtomicUsize,
}

impl LossySocket {
    fn new(socket: UdpSocket, dropped: Arc<Losses>) -> Self {
        Self {
            socket,
            data_sent: AtomicUsize::new(0),
            retransmissions_sent: AtomicUsize::new(0),
            dropped,
        }
    }

    fn drops(&self, datagram: &[u8]) -> bool {
        // Content type 21 is a DTLS alert record.
        if datagram.first() == Some(&21) {
            return self
                .dropped
                .alerts_to_drop
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1))
                .is_ok();
        }
        if !is_data_rtp(datagram) {
            return false;
        }
        if datagram[1] & 0x7F == DATA_PAYLOAD_TYPE {
            let sent = self.data_sent.fetch_add(1, Ordering::Relaxed);
            let drop = sent % 7 == 3;
            if drop {
                self.dropped.data.fetch_add(1, Ordering::Relaxed);
            }
            drop
        } else {
            assert_eq!(datagram[1] & 0x7F, RTX_PAYLOAD_TYPE);
            let sent = self.retransmissions_sent.fetch_add(1, Ordering::Relaxed);
            let drop = sent.is_multiple_of(4);
            if drop {
                self.dropped.retransmissions.fetch_add(1, Ordering::Relaxed);
            }
            drop
        }
    }
}

impl DatagramTransport for LossySocket {
    async fn send(&self, buf: &[u8]) -> io::Result<usize> {
        if self.drops(buf) {
            return Ok(buf.len());
        }
        self.socket.send(buf).await
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.recv(buf).await
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.socket.peer_addr().ok()
    }
}

/// Two RTP data channels over lossy sockets, with the SSRCs each side would have read from the other's description.
async fn lossy_rtp_pair() -> (DataChannel, DataChannel, Arc<Losses>, Arc<Losses>) {
    let client_losses = Arc::new(Losses::default());
    let host_losses = Arc::new(Losses::default());
    let host_socket = UdpSocket::bind(LOOPBACK).await.expect("bind host");
    let client_socket = UdpSocket::bind(LOOPBACK).await.expect("bind client");
    host_socket
        .connect(client_socket.local_addr().expect("address"))
        .await
        .expect("connect host");
    client_socket
        .connect(host_socket.local_addr().expect("address"))
        .await
        .expect("connect client");
    let (client_identity, host_identity) = (identity(), identity());
    let host_transport = LossySocket::new(host_socket, Arc::clone(&host_losses));
    let client_transport = LossySocket::new(client_socket, Arc::clone(&client_losses));
    let mut verify_host = accept_all;
    let mut verify_client = accept_all;
    let (client, host) = tokio::join!(
        establish(
            client_transport,
            Role::Active,
            &client_identity,
            &mut verify_host,
            Instant::now() + DEADLINE
        ),
        establish(
            host_transport,
            Role::Passive,
            &host_identity,
            &mut verify_client,
            Instant::now() + DEADLINE
        ),
    );
    let client_ssrcs = DataSsrcs {
        ssrc: 0x0102_0304,
        rtx_ssrc: 0x0506_0708,
    };
    let host_ssrcs = DataSsrcs {
        ssrc: 0x1112_1314,
        rtx_ssrc: 0x1516_1718,
    };
    let client = open_rtp_data_channel(
        client.expect("client handshake"),
        RtpDataParams {
            local: client_ssrcs,
            remote: Some(host_ssrcs),
        },
    )
    .expect("client channel");
    let host = open_rtp_data_channel(
        host.expect("host handshake"),
        RtpDataParams {
            local: host_ssrcs,
            remote: Some(client_ssrcs),
        },
    )
    .expect("host channel");
    (client, host, client_losses, host_losses)
}

// oracle: spec RFC 4585 §6.2.1; spec RFC 4588 §4
#[tokio::test]
async fn rtp_data_channel_recovers_lost_packets_both_ways() {
    let (mut client, mut host, client_losses, host_losses) = lossy_rtp_pair().await;
    assert_eq!(client.protocol(), DataProtocol::Rtp);

    // An X.224 connection request, then a payload of a few hundred data packets.
    let request = [0x03, 0x00, 0x00, 0x0B, 0x06, 0xE0, 0x00, 0x00, 0x00, 0x00, 0x00];
    let client_payload: Vec<u8> = request.iter().copied().cycle().take(40 * 1024).collect();
    let host_payload: Vec<u8> = (0..=250u8).cycle().take(300 * 1024).collect();

    let (client_expected, host_expected) = (client_payload.clone(), host_payload.clone());
    let client_writer = tokio::spawn(async move {
        client.write_all(&client_payload).await.expect("client write");
        let mut received = vec![0u8; host_expected.len()];
        client.read_exact(&mut received).await.expect("client read");
        assert!(received == host_expected, "host payload corrupted");
        client
    });
    host.write_all(&host_payload).await.expect("host write");
    let mut received = vec![0u8; client_expected.len()];
    tokio::time::timeout(Duration::from_secs(60), host.read_exact(&mut received))
        .await
        .expect("client payload in time")
        .expect("host read");
    assert_eq!(received, client_expected);
    let mut client = tokio::time::timeout(Duration::from_secs(60), client_writer)
        .await
        .expect("host payload in time")
        .expect("client task");

    for losses in [&client_losses, &host_losses] {
        assert!(losses.data.load(Ordering::Relaxed) > 0, "no data packet was dropped");
        assert!(
            losses.retransmissions.load(Ordering::Relaxed) > 0,
            "no retransmission was dropped"
        );
    }

    // Dropping one end closes DTLS once the peer has been silent for a while, which the other end reads as the end
    // of the stream.
    drop(host);
    let mut buf = [0u8; 16];
    let read = tokio::time::timeout(DEADLINE, client.read(&mut buf))
        .await
        .expect("end of stream in time")
        .expect("read");
    assert_eq!(read, 0);
}

// oracle: mutant DTLS closing alert sent once, which a single lost datagram keeps from the peer
#[tokio::test]
async fn rtp_data_channel_ends_although_the_first_closing_alert_is_lost() {
    let (mut client, host, _, host_losses) = lossy_rtp_pair().await;
    host_losses.alerts_to_drop.store(1, Ordering::Relaxed);

    drop(host);
    let mut buf = [0u8; 16];
    let read = tokio::time::timeout(DEADLINE, client.read(&mut buf))
        .await
        .expect("end of stream in time")
        .expect("read");

    assert_eq!(read, 0);
    assert_eq!(
        host_losses.alerts_to_drop.load(Ordering::Relaxed),
        0,
        "the first alert was dropped"
    );
}

// oracle: mutant RTP data channel queueing received messages for its reader without bound
#[tokio::test]
async fn rtp_data_channel_fails_when_its_reader_leaves_too_much_unread() {
    let (mut client, mut host, _, _) = lossy_rtp_pair().await;

    // More than the bound and the byte stream's buffer, yet fewer data packets than the sender keeps for
    // retransmission, so every loss stays recoverable.
    let payload: Vec<u8> = (0..=250u8).cycle().take(4 * 1024 * 1024 + 512 * 1024).collect();
    host.write_all(&payload).await.expect("host write");

    // The client reads nothing until its channel has failed.
    tokio::time::timeout(Duration::from_secs(60), async {
        while !client.is_finished() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("client channel fails in time");

    let mut received = Vec::new();
    tokio::time::timeout(DEADLINE, client.read_to_end(&mut received))
        .await
        .expect("end of stream in time")
        .expect("client read");
    assert!(
        received.len() < payload.len(),
        "the failed channel delivered the whole payload"
    );
    assert!(
        received == payload[..received.len()],
        "the failed channel delivered bytes out of order"
    );
}

struct CollectFrames(Arc<Mutex<Vec<VideoFrame>>>);

impl MediaFrameSink for CollectFrames {
    fn frame_received(&mut self, _channel: &str, frame: VideoFrame) {
        self.0.lock().expect("frames").push(frame);
    }
}

// oracle: spec RFC 7983 §7
#[tokio::test]
async fn srtp_video_beside_dtls_reaches_the_media_channel() {
    let (client, host, host_socket) = associated_pair(&identity(), &identity()).await;
    let keys = host.srtp_keys().expect("SRTP keys").clone();
    // Between two dimpl endpoints the server picks its first preference.
    // oracle: reference dimpl 0.9, whose DTLS server selects its first SRTP profile preference
    let profile = SrtpProfile::from_id(keys.profile).expect("implemented profile");
    assert_eq!(profile, SrtpProfile::AeadAes256Gcm);

    let channels = Arc::new(Mutex::new(MediaChannels::new()));
    let frames = Arc::new(Mutex::new(Vec::new()));
    let stream = VideoStream {
        channel: "applicationsharing-video".to_owned(),
        payload_types: vec![122],
    };
    // The "decoder" hands the access unit through, so the test sees exactly what was reassembled.
    let decoder = Box::new(|unit: &ironrdp_directstream::rtp::AccessUnit| {
        Some(VideoFrame {
            width: 1,
            height: 1,
            stride: 4,
            format: PixelFormat::Bgrx32,
            timestamp: u64::from(unit.timestamp),
            data: unit.data.clone(),
        })
    });
    let receiver = spawn_video_receiver(&client, stream, Arc::clone(&channels), decoder).expect("receiver");
    {
        let mut channels = channels.lock().expect("channels");
        assert!(channels.is_available("applicationsharing-video"));
        channels
            .open("applicationsharing-video", Box::new(CollectFrames(Arc::clone(&frames))))
            .expect("open");
    }

    let mut sender = SrtpSender::with_profile(profile, &keys.material, DtlsSide::Server).expect("sender");
    let mut packet = vec![0x80, 0x80 | 122, 0, 1, 0, 0, 0x0B, 0xB8, 0, 0, 0, 7];
    packet.extend_from_slice(&[0x65, 0xAA, 0xBB]);
    let protected = sender.protect(&packet).expect("protect");
    host_socket.send(&protected).await.expect("inject SRTP");

    tokio::time::timeout(DEADLINE, async {
        while frames.lock().expect("frames").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("frame in time");
    let frames = frames.lock().expect("frames");
    assert_eq!(frames[0].data, [0, 0, 0, 1, 0x65, 0xAA, 0xBB]);
    assert_eq!(frames[0].timestamp, 3000);
    receiver.abort();
    drop(host);
}

/// Signalling that records what the client sends and answers from a loopback session host.
struct LoopbackSignaling {
    host: DtlsIdentity,
    answer_with: Option<DtlsIdentity>,
    tokens: Vec<TokenPurpose>,
    login: Option<(Option<String>, String, String)>,
    start: Option<(String, Option<String>, String)>,
    host_task: Option<JoinHandle<io::Result<DataChannel>>>,
    silent: bool,
    /// The token never comes.
    token_stalls: bool,
    /// The login never completes, as with a calling service that accepts the connection but never describes it.
    login_stalls: bool,
    /// The service ends the session with this result code instead of answering.
    end_on_start: Option<u32>,
    terminator: SessionTerminator,
    termination: SessionTermination,
    host_options: ConnectOptions,
}

impl LoopbackSignaling {
    fn new(host: DtlsIdentity) -> Self {
        let (terminator, termination) = session_termination();
        Self {
            answer_with: Some(host.clone()),
            host,
            tokens: Vec::new(),
            login: None,
            start: None,
            host_task: None,
            silent: false,
            token_stalls: false,
            login_stalls: false,
            end_on_start: None,
            terminator,
            termination,
            host_options: ConnectOptions::default(),
        }
    }
}

impl Signaling for LoopbackSignaling {
    async fn acquire_token(&mut self, purpose: TokenPurpose) -> io::Result<String> {
        self.tokens.push(purpose);
        if self.token_stalls {
            core::future::pending::<()>().await;
        }
        Ok("ic3-token".to_owned())
    }

    async fn login(&mut self, client_mri: Option<&str>, token: &str, ic3_ring: &str) -> io::Result<()> {
        self.login = Some((client_mri.map(str::to_owned), token.to_owned(), ic3_ring.to_owned()));
        if self.login_stalls {
            core::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn start_session(&mut self, request: StartSessionRequest<'_>) -> io::Result<SessionAnswer> {
        self.start = Some((
            request.target_id.to_owned(),
            request.avd_properties.map(str::to_owned),
            request.offer.to_owned(),
        ));
        if let Some(code) = self.end_on_start {
            self.terminator.terminate(code);
        }
        if self.silent || self.end_on_start.is_some() {
            core::future::pending::<()>().await;
        }
        let presented = self.answer_with.clone().unwrap_or_else(|| self.host.clone());
        let pending = PendingAnswer::answer(request.offer, &presented, &self.host_options).await?;
        let sdp = pending.sdp().to_owned();
        self.host_task = Some(tokio::spawn(
            async move { pending.complete(&presented, DEADLINE).await },
        ));
        Ok(SessionAnswer { sdp })
    }

    fn termination(&self) -> SessionTermination {
        self.termination.clone()
    }
}

fn session_config(pinned_host: Option<&DtlsIdentity>) -> SessionConfig {
    let parameters = DirectStreamParameters {
        protocol_version: 3,
        target_id: "8:acs:host".to_owned(),
        client_mri: Some("8:acs:client".to_owned()),
        avd_properties: Some("{\"pool\":1}".to_owned()),
        ic3_ring: None,
        peer_certificate: pinned_host
            .map(|host| CertificatePin::from_der(host.certificate_der().to_vec()).expect("pin")),
        clipboard_dvc: false,
        rdpdr_dvc: false,
        capabilities_check: false,
        incremental_monitor_updates: false,
    };
    SessionConfig::new(&parameters, None)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
#[tokio::test]
async fn connect_session_signals_then_opens_a_pinned_channel_over_ice() {
    let client = identity();
    let host = identity();
    let mut signaling = LoopbackSignaling::new(host.clone());

    let connection = connect_session(
        &mut signaling,
        session_config(Some(&host)),
        &client,
        ConnectOptions::default(),
    )
    .await
    .expect("connected");
    let mut channel = connection.channel;

    assert_eq!(signaling.tokens, [TokenPurpose::InitialLogin]);
    assert_eq!(
        signaling.login,
        Some((
            Some("8:acs:client".to_owned()),
            "ic3-token".to_owned(),
            "ring1".to_owned()
        ))
    );
    let (target, properties, offer) = signaling.start.clone().expect("session start");
    assert_eq!(target, "8:acs:host");
    assert_eq!(properties.as_deref(), Some("{\"pool\":1}"));
    assert!(offer.contains("m=x-data "));
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
    assert!(offer.contains("a=x-data-protocol: rtp sctp\r\n"));
    assert!(offer.contains("a=ssrc-group:FID "));
    assert!(offer.contains(&format!("a=fingerprint:{}\r\n", client.fingerprint().to_sdp_value())));
    assert_eq!(channel.dtls().peer_certificate(), host.certificate_der());
    // Both sides list both, and the tie goes to SCTP.
    assert_eq!(channel.protocol(), DataProtocol::Sctp);

    let mut host_channel = signaling
        .host_task
        .take()
        .expect("host task")
        .await
        .expect("host task")
        .expect("host channel");
    channel.write_all(b"rdp").await.expect("write");
    let mut received = [0u8; 3];
    host_channel.read_exact(&mut received).await.expect("read");
    assert_eq!(&received, b"rdp");
    host_channel.write_all(b"pdu").await.expect("write back");
    channel.read_exact(&mut received).await.expect("read back");
    assert_eq!(&received, b"pdu");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §DTLS and pinning
#[tokio::test]
async fn connect_session_rejects_an_answer_for_another_certificate() {
    let mut signaling = LoopbackSignaling::new(identity());
    let expected_host = identity();

    let error = connect_session(
        &mut signaling,
        session_config(Some(&expected_host)),
        &identity(),
        ConnectOptions::default(),
    )
    .await
    .expect_err("mismatching host certificate");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
#[tokio::test]
async fn connect_session_gives_up_when_the_budget_runs_out() {
    let mut signaling = LoopbackSignaling::new(identity());
    signaling.silent = true;
    let mut config = session_config(None);
    config.connect_timeout = Duration::from_millis(300);

    let error = connect_session(&mut signaling, config, &identity(), ConnectOptions::default())
        .await
        .expect_err("no answer");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(failure, ConnectFailure::Closed(CloseReason::ConnectTimeout));
    assert_eq!(failure.disconnect_reason(), Some(527));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
// oracle: mutant connect budget failure reported when the connection timeout ran out first
#[tokio::test]
async fn connect_session_gives_up_when_the_connection_timeout_runs_out_before_the_budget() {
    let mut signaling = LoopbackSignaling::new(identity());
    signaling.silent = true;
    let mut config = session_config(None);
    config.connect_timeout = Duration::from_secs(600);
    let options = ConnectOptions {
        connection_timeout: Duration::from_millis(300),
        ..ConnectOptions::default()
    };
    let started = Instant::now();

    let error = connect_session(&mut signaling, config, &identity(), options)
        .await
        .expect_err("no answer");

    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(failure, ConnectFailure::ConnectionTimeout);
    assert_eq!(failure.disconnect_reason(), Some(516));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §RTP data mode
#[tokio::test]
async fn connect_session_takes_the_rtp_mode_the_answer_selects() {
    let host = identity();
    let mut signaling = LoopbackSignaling::new(host.clone());
    signaling.host_options.data_protocols = DataProtocols::RTP;

    let connection = connect_session(
        &mut signaling,
        session_config(Some(&host)),
        &identity(),
        ConnectOptions::default(),
    )
    .await
    .expect("connected");
    let mut channel = connection.channel;
    assert_eq!(channel.protocol(), DataProtocol::Rtp);

    let mut host_channel = signaling
        .host_task
        .take()
        .expect("host task")
        .await
        .expect("host task")
        .expect("host channel");
    assert_eq!(host_channel.protocol(), DataProtocol::Rtp);
    channel.write_all(b"rdp").await.expect("write");
    let mut received = [0u8; 3];
    host_channel.read_exact(&mut received).await.expect("read");
    assert_eq!(&received, b"rdp");
    host_channel.write_all(b"pdu").await.expect("write back");
    channel.read_exact(&mut received).await.expect("read back");
    assert_eq!(&received, b"pdu");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence, which arms the transport connection timer only once the token has arrived, so a missing token does not end with that timer's reason 516
// oracle: mutant connect_session awaiting the token without a deadline; token timeout reported as the transport connection timer's
#[tokio::test(start_paused = true)]
async fn connect_session_gives_up_on_a_token_that_never_comes() {
    let mut signaling = LoopbackSignaling::new(identity());
    signaling.token_stalls = true;

    let error = connect_until_the_login_times_out(&mut signaling).await;

    assert_eq!(ConnectFailure::from_io_error(&error), None);
}

// oracle: mutant connect_session awaiting the login without a deadline
#[tokio::test(start_paused = true)]
async fn connect_session_gives_up_on_a_login_that_never_completes() {
    let mut signaling = LoopbackSignaling::new(identity());
    signaling.login_stalls = true;

    let error = connect_until_the_login_times_out(&mut signaling).await;

    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
    // oracle: mutant login timeout returned as an untyped error
    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(failure, ConnectFailure::ConnectionTimeout);
    assert_eq!(failure.disconnect_reason(), Some(516));
}

/// Connects with the default connection timeout, checks that the connection fails then without starting a session,
/// and returns its error.
async fn connect_until_the_login_times_out(signaling: &mut LoopbackSignaling) -> io::Error {
    let started = tokio::time::Instant::now();

    // An outer limit turns a connect that never gives up into a failure rather than a hang.
    let error = tokio::time::timeout(
        Duration::from_secs(3600),
        connect_session(signaling, session_config(None), &identity(), ConnectOptions::default()),
    )
    .await
    .expect("the connect gives up")
    .expect_err("no login");

    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Connection sequence
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), Duration::from_secs(180));
    assert!(signaling.start.is_none(), "no session starts without a login");
    error
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant connect_session not watching the termination while connecting
#[tokio::test]
async fn connect_session_ends_when_signalling_ends_the_session_before_the_channel_opens() {
    let mut signaling = LoopbackSignaling::new(identity());
    // 480/10037, no endpoint registered.
    signaling.end_on_start = Some(0x8453_0011);
    let mut config = session_config(None);
    // A connect that misses the end gives up on its budget instead.
    config.connect_timeout = Duration::from_secs(5);

    let error = connect_session(&mut signaling, config, &identity(), ConnectOptions::default())
        .await
        .expect_err("the session ended");

    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(
        failure,
        ConnectFailure::Closed(CloseReason::SessionTerminated(0x8453_0011))
    );
    assert_eq!(failure.disconnect_reason(), Some(0x110F));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant connection handed a termination other than the signalling's; session channel reads ignoring the termination; service-ended read classified as a transport failure; I/O error in a reactivation step's chain not found; client session ending without the termination as its source
#[tokio::test]
async fn a_session_ended_after_the_channel_opened_ends_the_client_session_with_the_mapped_reason() {
    let host = identity();
    let mut signaling = LoopbackSignaling::new(host.clone());
    let connection = connect_session(
        &mut signaling,
        session_config(Some(&host)),
        &identity(),
        ConnectOptions::default(),
    )
    .await
    .expect("connected");
    let mut host_channel = signaling
        .host_task
        .take()
        .expect("host task")
        .await
        .expect("host task")
        .expect("host channel");
    let mut channel = SessionChannel::new(connection.channel, connection.termination);

    host_channel.write_all(b"pdu").await.expect("write");
    let mut received = [0u8; 3];
    channel.read_exact(&mut received).await.expect("read before the end");
    assert_eq!(&received, b"pdu");

    // 429/10110, the call outlived its longest lifetime.
    signaling.terminator.terminate(0x8453_0008);
    let terminated = assert_read_ends(&mut channel, 0x8453_0008, 0x80F).await;

    // The client ends the session with the termination, without reconnecting, whichever read fails.
    let ended = ironrdp_client::__test_read_frame_failure(io::Error::from(terminated))
        .expect_err("a frame read the calling service ended does not reconnect");
    assert_eq!(termination_in(&ended), Some(terminated), "{ended}");
    let step = ironrdp_connector::custom_err!("read frame", io::Error::from(terminated));
    let ended = ironrdp_client::__test_reactivation_step_failure(step)
        .expect_err("a reactivation step the calling service ended does not reconnect");
    assert_eq!(termination_in(&ended), Some(terminated), "{ended}");

    // A transport that fails still reconnects.
    let reset = ironrdp_client::__test_read_frame_failure(io::Error::from(io::ErrorKind::ConnectionReset));
    assert!(reset.is_ok(), "{reset:?}");
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails (the connection ends with the mapped reason, without reconnecting, once the session terminated)
// oracle: mutant session channel writes and flushes ignoring the termination; one wait shared by reads and writes; failed write of a terminated session classified as a transport failure
#[tokio::test]
async fn a_session_ended_after_the_channel_opened_fails_writes_without_reconnecting() {
    let host = identity();
    let mut signaling = LoopbackSignaling::new(host.clone());
    let connection = connect_session(
        &mut signaling,
        session_config(Some(&host)),
        &identity(),
        ConnectOptions::default(),
    )
    .await
    .expect("connected");
    let _host_channel = signaling
        .host_task
        .take()
        .expect("host task")
        .await
        .expect("host task")
        .expect("host channel");
    let mut channel = SessionChannel::new(connection.channel, connection.termination);
    channel.write_all(b"pdu").await.expect("write before the end");

    // A read waits in another task while the session ends: both it and the next write learn of the end.
    let (mut reader, mut writer) = tokio::io::split(channel);
    let read = tokio::spawn(async move {
        let mut received = [0u8; 3];
        reader.read(&mut received).await
    });
    tokio::task::yield_now().await;
    // The writer watches for the end too, after the reader started waiting.
    writer.flush().await.expect("flush before the end");
    // 429/10110, the call outlived its longest lifetime.
    signaling.terminator.terminate(0x8453_0008);

    let error = tokio::time::timeout(DEADLINE, writer.write_all(b"pdu"))
        .await
        .expect("the write ends")
        .expect_err("the session ended");
    let terminated = SessionTerminated::from_io_error(&error).expect("typed end");
    assert_eq!(terminated.code(), 0x8453_0008);
    let error = writer.flush().await.expect_err("the session ended");
    assert_eq!(SessionTerminated::from_io_error(&error), Some(terminated));
    let error = tokio::time::timeout(DEADLINE, read)
        .await
        .expect("the read ends")
        .expect("read task")
        .expect_err("the session ended");
    assert_eq!(SessionTerminated::from_io_error(&error), Some(terminated));

    // The client ends the session with the termination, without reconnecting, when a write fails.
    let write = ironrdp_session::custom_err!(
        "write deactivation-reactivation sequence step",
        io::Error::from(terminated)
    );
    let ended = ironrdp_client::__test_transport_failure(write)
        .expect_err("a write the calling service ended does not reconnect");
    assert_eq!(termination_in(&ended), Some(terminated), "{ended}");

    // A write the transport failed still reconnects.
    let reset = ironrdp_session::custom_err!("write frame", io::Error::from(io::ErrorKind::ConnectionReset));
    assert!(ironrdp_client::__test_transport_failure(reset).is_ok());
}

/// The session termination in the source chain of `error`.
fn termination_in(error: &(dyn core::error::Error + 'static)) -> Option<SessionTerminated> {
    let mut source = Some(error);
    while let Some(error) = source {
        if let Some(terminated) = error.downcast_ref::<SessionTerminated>() {
            return Some(*terminated);
        }
        source = error.source();
    }
    None
}

/// Checks that the next read of `channel` fails with the session's end, and returns it.
async fn assert_read_ends(channel: &mut SessionChannel, code: u32, disconnect_reason: u32) -> SessionTerminated {
    let mut received = [0u8; 3];
    let error = tokio::time::timeout(DEADLINE, channel.read(&mut received))
        .await
        .expect("the read ends")
        .expect_err("the session ended");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    let terminated = SessionTerminated::from_io_error(&error).expect("typed end");
    assert_eq!(terminated.code(), code);
    assert_eq!(terminated.disconnect_reason(), disconnect_reason);
    terminated
}

/// Trouter `surl` of the loopback calling service.
const SURL: &str = "https://trouter.test/v4/f/conn";

/// What the loopback calling service does once the call started.
enum ServiceEvent {
    /// Posts this body to the call leg's `end` callback.
    CallEnd(String),
    /// Posts this body to the conversation's `conversationEnd` callback.
    ConversationEnd(String),
    /// Drops the Trouter connection without closing it, then describes the client's next connection with this `surl`.
    DropTrouter(&'static str),
    /// Drops the Trouter connection, refuses the client's next connection with HTTP 401, then describes the one after
    /// with this `surl`.
    RefuseTrouter(&'static str),
    /// Drops the Trouter connection, never describes the client's next connection, then describes the one after with
    /// this `surl`.
    StallTrouter(&'static str),
    /// Sends a `trouter.reconnect` event with these arguments, closes this many of the client's next connections
    /// before describing them, then describes the one after with this `surl`.
    ReconnectTrouter(Value, usize, &'static str),
    /// Posts this body to the call leg's callback of this name.
    CallCallback(&'static str, String),
    /// Posts this answer to the call leg's `mediaAnswer` callback, and reports once the client replied to it.
    AnswerOverTrouter(String, oneshot::Sender<()>),
}

/// Where the loopback calling service sends the session host's answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AnswerRoute {
    /// In the response to the conversation request.
    Response,
    /// In a Trouter request, once every event queued before it was sent; the response to the conversation request
    /// follows the client's reply to it.
    Trouter,
}

/// How the loopback calling service takes a Trouter connection.
enum TrouterAccept {
    /// Accepts it and describes it.
    Describe(Value),
    /// Accepts it and never describes it.
    Stall,
    /// Refuses it with HTTP 401.
    Refuse,
}

/// The request target, `X-ConnectionAttempts` and `Authorization` of a Trouter connection's handshake.
type Handshake = (String, String, String);

/// A calling service on loopback: its Trouter WebSockets run over in-memory streams, and its conversation endpoint
/// answers one conversation request over TCP.
struct LoopbackCallingService {
    events: mpsc::UnboundedSender<ServiceEvent>,
    /// Completes with the session host's side of the data channel, when the service answered.
    conversation: JoinHandle<io::Result<Option<JoinHandle<io::Result<DataChannel>>>>>,
    /// Completes, once `events` closes, with the handshake of each Trouter connection.
    trouter: JoinHandle<io::Result<Vec<Handshake>>>,
    /// What the client asked its token source for.
    tokens: Arc<Mutex<Vec<TokenPurpose>>>,
    /// When the client asked its token source for a new token.
    refreshed_at: Arc<Mutex<Vec<Instant>>>,
    /// How many of the client's requests for a new token still fail.
    failing_refreshes: Arc<AtomicUsize>,
    /// How many of the client's requests for a new token, after those that fail, still never answer.
    stalling_refreshes: Arc<AtomicUsize>,
    /// The `Authorization` header of the conversation request, lowercased.
    conversation_authorization: Arc<Mutex<String>>,
}

impl LoopbackCallingService {
    /// Starts the service and the signalling that uses it.
    ///
    /// The service answers with `host`'s SDP answer when given, and leaves the call unanswered otherwise.
    /// The client gives up on a Trouter connection that is not described within `trouter_attempt_timeout`.
    async fn start(host: Option<DtlsIdentity>, trouter_attempt_timeout: Duration) -> (Ic3Signaling, Self) {
        Self::start_answering(host, trouter_attempt_timeout, AnswerRoute::Response, false).await
    }

    /// Starts the service as [`Self::start`] does, sending the answer by `route`, and refusing the client's first
    /// Trouter connection with HTTP 401 when `refuse_login` is set.
    async fn start_answering(
        host: Option<DtlsIdentity>,
        trouter_attempt_timeout: Duration,
        route: AnswerRoute,
        refuse_login: bool,
    ) -> (Ic3Signaling, Self) {
        let (streams_tx, mut streams) = mpsc::unbounded_channel::<DuplexStream>();
        let connector: StreamConnector = Box::new(move |_host, _port| {
            let (client, server) = tokio::io::duplex(1 << 16);
            let sent = streams_tx.send(server);
            Box::pin(async move {
                sent.map_err(|_| io::Error::other("the calling service stopped"))?;
                let client: Box<dyn WebSocketStreamIo> = Box::new(client);
                Ok(client)
            })
        });
        // The source hands out `token-1`, `token-2`, and so on, numbered by request, and fails the requests for a new
        // token it is told to.
        let purposes = Arc::new(Mutex::new(Vec::new()));
        let refreshed_at = Arc::new(Mutex::new(Vec::new()));
        let failing_refreshes = Arc::new(AtomicUsize::new(0));
        let stalling_refreshes = Arc::new(AtomicUsize::new(0));
        let tokens: TokenSource = {
            let (purposes, refreshed_at, failing_refreshes, stalling_refreshes) = (
                Arc::clone(&purposes),
                Arc::clone(&refreshed_at),
                Arc::clone(&failing_refreshes),
                Arc::clone(&stalling_refreshes),
            );
            Box::new(move |purpose| {
                let mut purposes = purposes.lock().expect("token purposes");
                purposes.push(purpose);
                let token = format!("token-{}", purposes.len());
                if purpose == TokenPurpose::Refresh {
                    refreshed_at.lock().expect("refresh times").push(Instant::now());
                    if failing_refreshes
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |failing| failing.checked_sub(1))
                        .is_ok()
                    {
                        return Box::pin(async { Err(io::Error::other("token service unavailable")) });
                    }
                    if stalling_refreshes
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |stalling| stalling.checked_sub(1))
                        .is_ok()
                    {
                        return Box::pin(core::future::pending());
                    }
                }
                Box::pin(async move { Ok(token) })
            })
        };
        let listener = TcpListener::bind(LOOPBACK).await.expect("listener");
        let config = Ic3Config {
            trouter_url: "https://trouter.test/v3/c".to_owned(),
            conversation_url: format!("http://{}/api/v2/epconv/", listener.local_addr().expect("address")),
            user_agent: "test".to_owned(),
            trouter_client: "test".to_owned(),
            endpoint_id: "endpoint".to_owned(),
            answer_timeout: DEADLINE,
            trouter_attempt_timeout,
            token_request_timeout: TOKEN_REQUEST_TIMEOUT,
        };

        let (events, mut service_events) = mpsc::unbounded_channel::<ServiceEvent>();
        let answer_events = (route == AnswerRoute::Trouter).then(|| events.clone());
        let (call_id_tx, call_id) = oneshot::channel::<String>();
        let conversation_authorization = Arc::new(Mutex::new(String::new()));
        let authorization = Arc::clone(&conversation_authorization);
        let conversation = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 4096];
                let read = stream.read(&mut chunk).await?;
                if read == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                request.extend_from_slice(&chunk[..read]);
                let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if let Some(body) = request.get(head_end + 4..head_end + 4 + length) {
                    if let Some(value) = head.lines().find_map(|line| line.strip_prefix("authorization:")) {
                        value
                            .trim()
                            .clone_into(&mut authorization.lock().expect("authorization"));
                    }
                    break serde_json::from_slice::<Value>(body).map_err(io::Error::other)?;
                }
            };
            let _ = call_id_tx.send(body["debugContent"]["callId"].as_str().unwrap_or_default().to_owned());
            let (answer, host_task) = match host {
                Some(host) => {
                    let offer = body["callInvitation"]["mediaContent"]["blob"]
                        .as_str()
                        .unwrap_or_default();
                    let pending = PendingAnswer::answer(offer, &host, &ConnectOptions::default()).await?;
                    let answer = json!({
                        "mediaAnswer": {"mediaContent": {"contentType": "application/sdp", "blob": pending.sdp()}},
                    })
                    .to_string();
                    let host_task = tokio::spawn(async move { pending.complete(&host, DEADLINE).await });
                    (answer, Some(host_task))
                }
                None => (String::new(), None),
            };
            let answer = match answer_events {
                Some(answer_events) if !answer.is_empty() => {
                    let (replied_tx, replied) = oneshot::channel();
                    answer_events
                        .send(ServiceEvent::AnswerOverTrouter(answer, replied_tx))
                        .map_err(|_| io::Error::other("the Trouter task stopped"))?;
                    // Once the client replied to the answer, it handled every callback before it.
                    replied.await.map_err(io::Error::other)?;
                    String::new()
                }
                _ => answer,
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            stream.write_all(response.as_bytes()).await?;
            Ok(host_task)
        });

        let trouter = tokio::spawn(async move {
            // The service keeps each connection for more than the hour after which the client stops returning to it.
            let since_epoch = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map_err(io::Error::other)?;
            let expiry =
                u64::try_from((since_epoch + Duration::from_secs(7200)).as_millis()).map_err(io::Error::other)?;
            let mut handshakes = Vec::new();
            if refuse_login
                && accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Refuse)
                    .await
                    .is_ok()
            {
                return Err(io::Error::other("the refused Trouter handshake succeeded"));
            }
            let mut surl = SURL;
            let description = |surl: &str, ccid: &str| json!({"id": "conn", "surl": surl, "reconnectUrl": "https://trouter.test/r", "ccid": ccid, "se": expiry});
            let mut socket = accept_trouter(
                &mut handshakes,
                &mut streams,
                TrouterAccept::Describe(description(surl, "ccid")),
            )
            .await?;
            let call_id = call_id.await.map_err(io::Error::other)?;
            let mut request_id = 0;
            // The answer's request ID, and who to tell once the client replied to it.
            let mut awaiting_reply = None;
            loop {
                tokio::select! {
                    event = service_events.recv() => {
                        let (path, body) = match event {
                            None => return Ok(handshakes),
                            Some(ServiceEvent::CallEnd(body)) => {
                                (ngc::call_link_path(&call_id, ngc::END_CALLBACK), body)
                            }
                            Some(ServiceEvent::ConversationEnd(body)) => {
                                (ngc::conversation_link_path(&call_id, ngc::CONVERSATION_END_CALLBACK), body)
                            }
                            Some(ServiceEvent::DropTrouter(next_surl)) => {
                                drop(socket);
                                surl = next_surl;
                                socket = accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Describe(description(surl, "ccid-2"))).await?;
                                continue;
                            }
                            Some(ServiceEvent::RefuseTrouter(next_surl)) => {
                                drop(socket);
                                if accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Refuse).await.is_ok() {
                                    return Err(io::Error::other("the refused Trouter handshake succeeded"));
                                }
                                surl = next_surl;
                                socket = accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Describe(description(surl, "ccid-2"))).await?;
                                continue;
                            }
                            Some(ServiceEvent::StallTrouter(next_surl)) => {
                                drop(socket);
                                // The stalled connection stays open until the client gives up on it.
                                let _stalled = accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Stall).await?;
                                surl = next_surl;
                                socket = accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Describe(description(surl, "ccid-2"))).await?;
                                continue;
                            }
                            Some(ServiceEvent::ReconnectTrouter(args, closed, next_surl)) => {
                                let reconnect = Frame::event(None, RECONNECT_EVENT, &[args]);
                                socket.send(Message::text(reconnect.encode())).await.map_err(io::Error::other)?;
                                for _ in 0..closed {
                                    drop(accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Stall).await?);
                                }
                                surl = next_surl;
                                socket = accept_trouter(&mut handshakes, &mut streams, TrouterAccept::Describe(description(surl, "ccid-2"))).await?;
                                continue;
                            }
                            Some(ServiceEvent::CallCallback(name, body)) => (ngc::call_link_path(&call_id, name), body),
                            Some(ServiceEvent::AnswerOverTrouter(body, replied)) => {
                                awaiting_reply = Some((request_id + 1, replied));
                                (ngc::call_link_path(&call_id, "mediaAnswer"), body)
                            }
                        };
                        request_id += 1;
                        let request = json!({
                            "id": request_id,
                            "method": "POST",
                            "url": format!("{surl}/{path}"),
                            "headers": {},
                            "body": body,
                        });
                        let frame = Frame {
                            kind: FrameKind::Message,
                            id: None,
                            ack_requested: false,
                            endpoint: String::new(),
                            data: request.to_string(),
                        };
                        socket.send(Message::text(frame.encode())).await.map_err(io::Error::other)?;
                    }
                    // The client's responses are read and dropped, once the reply to the answer was reported.
                    message = socket.next() => {
                        let Some(message) = message else {
                            return Ok(handshakes);
                        };
                        let replied_id = match message {
                            Ok(Message::Text(text)) => Frame::parse(text.as_str())
                                .ok()
                                .and_then(|frame| serde_json::from_str::<Value>(&frame.data).ok())
                                .and_then(|reply| reply["id"].as_i64()),
                            _ => None,
                        };
                        if let Some((answer_id, _)) = &awaiting_reply
                            && replied_id == Some(*answer_id)
                            && let Some((_, replied)) = awaiting_reply.take()
                        {
                            let _ = replied.send(());
                        }
                    }
                }
            }
        });

        let signaling = Ic3Signaling::new(config, Default::default(), connector, tokens);
        (
            signaling,
            Self {
                events,
                conversation,
                trouter,
                tokens: purposes,
                refreshed_at,
                failing_refreshes,
                stalling_refreshes,
                conversation_authorization,
            },
        )
    }
}

/// Takes the client's next Trouter connection as `accept` says, recording its handshake.
///
/// A refused connection ends with an error.
async fn accept_trouter(
    handshakes: &mut Vec<Handshake>,
    streams: &mut mpsc::UnboundedReceiver<DuplexStream>,
    accept: TrouterAccept,
) -> io::Result<WebSocketStream<DuplexStream>> {
    let stream = streams
        .recv()
        .await
        .ok_or_else(|| io::Error::other("no Trouter connection"))?;
    let refuse = matches!(accept, TrouterAccept::Refuse);
    let mut socket = tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
        let header = |name: &str| {
            request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        handshakes.push((
            request.uri().to_string(),
            header("X-ConnectionAttempts"),
            header("Authorization"),
        ));
        if refuse {
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(refusal);
        }
        Ok(response)
    })
    .await
    .map_err(io::Error::other)?;
    if let TrouterAccept::Describe(description) = accept {
        let connected = Frame::event(Some(1), CONNECTED_EVENT, &[description]);
        socket
            .send(Message::text(connected.encode()))
            .await
            .map_err(io::Error::other)?;
    }
    Ok(socket)
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant Trouter requests not checked for the call's end; neither the answer wait nor connect_session watching the termination
#[tokio::test]
async fn a_call_end_before_the_answer_fails_the_connection_with_the_mapped_reason() {
    let (mut signaling, service) = LoopbackCallingService::start(None, DEADLINE).await;
    service
        .events
        .send(ServiceEvent::CallEnd(
            json!({"callEnd": {"code": 480, "subCode": 10037, "phrase": "NoEndpointsRegistered"}}).to_string(),
        ))
        .expect("calling service");

    let error = tokio::time::timeout(
        DEADLINE,
        connect_session(
            &mut signaling,
            session_config(None),
            &identity(),
            ConnectOptions::default(),
        ),
    )
    .await
    .expect("the connect ends")
    .expect_err("the call ended");

    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(
        failure,
        ConnectFailure::Closed(CloseReason::SessionTerminated(0x8453_0011))
    );
    assert_eq!(failure.disconnect_reason(), Some(0x110F));
    drop(service.events);
    service.trouter.await.expect("Trouter task").expect("Trouter");
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant Trouter connection closed with the signalling once the data channel opened
#[tokio::test]
async fn a_call_end_after_the_channel_opened_fails_its_reads_once_the_signalling_is_gone() {
    let host = identity();
    let (mut signaling, service) = LoopbackCallingService::start(Some(host.clone()), DEADLINE).await;
    let (mut channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
    // The client keeps only the connection.
    drop(signaling);

    service
        .events
        .send(ServiceEvent::CallEnd(
            json!({"callEnd": {"code": 429, "subCode": 10110}}).to_string(),
        ))
        .expect("calling service");
    assert_read_ends(&mut channel, 0x8453_0008, 0x80F).await;
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant dropped Trouter connection not reconnected; reconnection to the connect URL; reconnection under the first attempt number
#[tokio::test]
async fn a_call_end_after_the_trouter_connection_dropped_still_ends_the_session() {
    let (handshakes, tokens, _) = end_after_trouter_event(
        ServiceEvent::DropTrouter("https://trouter.test/v4/f/other"),
        DEADLINE,
        0,
    )
    .await;

    assert_eq!(
        handshakes,
        [
            handshake("/v3/c", 1, "token-1"),
            handshake("/r?ccid=ccid", 2, "token-1")
        ]
    );
    assert_eq!(tokens, [TokenPurpose::InitialLogin]);
}

// oracle: mutant every Trouter request passed to the 32-deep answer queue, which drops what does not fit
#[tokio::test]
async fn the_answer_reaches_the_client_after_more_callbacks_than_its_queue_holds() {
    let host = identity();
    let (mut signaling, service) =
        LoopbackCallingService::start_answering(Some(host.clone()), DEADLINE, AnswerRoute::Trouter, false).await;
    // More callbacks of the call than the client queues for the answer wait, all sent before the answer, which the
    // client takes only once it handled them.
    for _ in 0..40 {
        service
            .events
            .send(ServiceEvent::CallCallback("acceptance", json!({}).to_string()))
            .expect("calling service");
    }

    let (_channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
}

/// The handshake the loopback calling service records for a Trouter connection.
fn handshake(target: &str, attempt: u32, token: &str) -> Handshake {
    (target.to_owned(), attempt.to_string(), format!("Bearer {token}"))
}

/// Opens a session through the loopback calling service, has the service act on its Trouter connection, then ends
/// the call, and returns the service's record of the Trouter handshakes and token requests once the session ended.
///
/// The first `failing_refreshes` requests for a new token fail.
async fn end_after_trouter_event(
    event: ServiceEvent,
    trouter_attempt_timeout: Duration,
    failing_refreshes: usize,
) -> (Vec<Handshake>, Vec<TokenPurpose>, Vec<Instant>) {
    let host = identity();
    let (mut signaling, service) = LoopbackCallingService::start(Some(host.clone()), trouter_attempt_timeout).await;
    service.failing_refreshes.store(failing_refreshes, Ordering::SeqCst);
    let (mut channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
    drop(signaling);

    service.events.send(event).expect("calling service");
    service
        .events
        .send(ServiceEvent::CallEnd(
            json!({"callEnd": {"code": 429, "subCode": 10110}}).to_string(),
        ))
        .expect("calling service");
    assert_read_ends(&mut channel, 0x8453_0008, 0x80F).await;

    drop(service.events);
    let handshakes = service.trouter.await.expect("Trouter task").expect("Trouter");
    let tokens = service.tokens.lock().expect("token purposes").clone();
    let refreshed_at = service.refreshed_at.lock().expect("refresh times").clone();
    (handshakes, tokens, refreshed_at)
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant refused token reused
#[tokio::test]
async fn a_trouter_connection_refused_with_401_reconnects_with_a_new_token() {
    let (handshakes, tokens, _) = end_after_trouter_event(
        ServiceEvent::RefuseTrouter("https://trouter.test/v4/f/other"),
        DEADLINE,
        0,
    )
    .await;

    assert_eq!(
        handshakes,
        [
            handshake("/v3/c", 1, "token-1"),
            handshake("/r?ccid=ccid", 2, "token-1"),
            handshake("/r?ccid=ccid", 3, "token-2"),
        ]
    );
    assert_eq!(tokens, [TokenPurpose::InitialLogin, TokenPurpose::Refresh]);
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant failed token request not repeated; token requests not spaced
#[tokio::test]
async fn a_token_request_that_fails_is_repeated_after_a_backoff() {
    let (handshakes, tokens, refreshed_at) = end_after_trouter_event(
        ServiceEvent::RefuseTrouter("https://trouter.test/v4/f/other"),
        DEADLINE,
        1,
    )
    .await;

    assert_eq!(
        handshakes,
        [
            handshake("/v3/c", 1, "token-1"),
            handshake("/r?ccid=ccid", 2, "token-1"),
            handshake("/r?ccid=ccid", 3, "token-3"),
        ]
    );
    assert_eq!(
        tokens,
        [TokenPurpose::InitialLogin, TokenPurpose::Refresh, TokenPurpose::Refresh]
    );
    // The first backoff is a second, moved by up to half of it.
    let [failed, repeated] = refreshed_at[..] else {
        panic!("two requests for a new token: {refreshed_at:?}");
    };
    assert!(
        Duration::from_millis(500) <= repeated - failed,
        "{:?}",
        repeated - failed
    );
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel (each request for a new token is bounded, and one that gets none in time is asked again)
// oracle: mutant token request without a deadline
#[tokio::test]
async fn a_token_request_that_never_answers_is_asked_again_after_its_timeout() {
    let host = identity();
    let (mut signaling, service) = LoopbackCallingService::start(Some(host.clone()), DEADLINE).await;
    service.stalling_refreshes.store(1, Ordering::SeqCst);
    let (mut channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
    drop(signaling);

    service
        .events
        .send(ServiceEvent::RefuseTrouter("https://trouter.test/v4/f/other"))
        .expect("calling service");
    service
        .events
        .send(ServiceEvent::CallEnd(
            json!({"callEnd": {"code": 429, "subCode": 10110}}).to_string(),
        ))
        .expect("calling service");
    assert_read_ends(&mut channel, 0x8453_0008, 0x80F).await;

    drop(service.events);
    let handshakes = service.trouter.await.expect("Trouter task").expect("Trouter");
    assert_eq!(handshakes.last(), Some(&handshake("/r?ccid=ccid", 3, "token-3")));
    let refreshed_at = service.refreshed_at.lock().expect("refresh times").clone();
    let [stalled, repeated] = refreshed_at[..] else {
        panic!("two requests for a new token: {refreshed_at:?}");
    };
    assert!(TOKEN_REQUEST_TIMEOUT <= repeated - stalled, "{:?}", repeated - stalled);
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant Trouter attempt never times out
#[tokio::test]
async fn a_trouter_connection_attempt_that_is_never_described_times_out() {
    let (handshakes, tokens, _) = end_after_trouter_event(
        ServiceEvent::StallTrouter("https://trouter.test/v4/f/other"),
        Duration::from_secs(2),
        0,
    )
    .await;

    assert_eq!(
        handshakes,
        [
            handshake("/v3/c", 1, "token-1"),
            handshake("/r?ccid=ccid", 2, "token-1"),
            handshake("/r?ccid=ccid", 3, "token-1"),
        ]
    );
    assert_eq!(tokens, [TokenPurpose::InitialLogin]);
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel
// oracle: mutant trouter.reconnect ignored; named URL replaced by the configured one; previous ccid kept; attempt count kept
#[tokio::test]
async fn a_trouter_reconnect_event_moves_the_connection_to_the_named_url() {
    let (handshakes, tokens, _) = end_after_trouter_event(
        ServiceEvent::ReconnectTrouter(
            json!({"target": "host", "url": "https://trouter.test/h"}),
            0,
            "https://trouter.test/v4/f/other",
        ),
        DEADLINE,
        0,
    )
    .await;

    assert_eq!(
        handshakes,
        [handshake("/v3/c", 1, "token-1"), handshake("/h", 1, "token-1")]
    );
    assert_eq!(tokens, [TokenPurpose::InitialLogin]);
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel (the client a trouter.reconnect event starts drops its URL's query from the third failure in a row on)
// oracle: mutant named URL's query kept after a trouter.reconnect event
#[tokio::test]
async fn attempts_after_a_trouter_reconnect_event_drop_the_named_urls_query_from_the_third_failure() {
    let host = identity();
    let (mut signaling, service) = LoopbackCallingService::start(Some(host.clone()), DEADLINE).await;
    let (_channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
    drop(signaling);

    service
        .events
        .send(ServiceEvent::ReconnectTrouter(
            json!({"target": "host", "url": "https://trouter.test/h?route=old"}),
            3,
            "https://trouter.test/v4/f/other",
        ))
        .expect("calling service");
    drop(service.events);
    // The three failures wait up to 1.5, 3 and 6 seconds.
    let handshakes = tokio::time::timeout(Duration::from_secs(30), service.trouter)
        .await
        .expect("the client connects again")
        .expect("Trouter task")
        .expect("Trouter");

    assert_eq!(
        handshakes,
        [
            handshake("/v3/c", 1, "token-1"),
            handshake("/h?route=old", 1, "token-1"),
            handshake("/h?route=old", 2, "token-1"),
            handshake("/h?route=old", 3, "token-1"),
            handshake("/h", 4, "token-1"),
        ]
    );
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §Trouter push channel (an attempt refused with HTTP 401 drops the token, asks for a new one and runs again)
// oracle: mutant refused login token not replaced; conversation request sent with the login's token
#[tokio::test]
async fn a_login_token_trouter_refuses_is_replaced_for_trouter_and_the_conversation_request() {
    let host = identity();
    let (mut signaling, service) =
        LoopbackCallingService::start_answering(Some(host.clone()), DEADLINE, AnswerRoute::Response, true).await;
    let (_channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;
    drop(signaling);

    drop(service.events);
    let handshakes = service.trouter.await.expect("Trouter task").expect("Trouter");
    assert_eq!(
        handshakes,
        [handshake("/v3/c", 1, "token-1"), handshake("/v3/c", 2, "token-2")]
    );
    let tokens = service.tokens.lock().expect("token purposes").clone();
    assert_eq!(tokens, [TokenPurpose::InitialLogin, TokenPurpose::Refresh]);
    let authorization = service
        .conversation_authorization
        .lock()
        .expect("authorization")
        .clone();
    assert_eq!(authorization, "bearer token-2");
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant conversationEnd callback not taken for an end
#[tokio::test]
async fn a_conversation_end_before_the_answer_fails_the_connection_with_the_mapped_reason() {
    let (mut signaling, service) = LoopbackCallingService::start(None, DEADLINE).await;
    service
        .events
        .send(ServiceEvent::ConversationEnd(
            json!({"code": 410, "subCode": 3806, "phrase": "ConnectionMediaError"}).to_string(),
        ))
        .expect("calling service");

    let error = tokio::time::timeout(
        DEADLINE,
        connect_session(
            &mut signaling,
            session_config(None),
            &identity(),
            ConnectOptions::default(),
        ),
    )
    .await
    .expect("the connect ends")
    .expect_err("the conversation ended");

    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(
        failure,
        ConnectFailure::Closed(CloseReason::SessionTerminated(0x8453_0006))
    );
    assert_eq!(failure.disconnect_reason(), Some(0x60F));
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant untyped error for an end that arrives while the session start waits for the answer
#[tokio::test]
async fn a_session_start_ended_while_waiting_for_the_answer_fails_with_the_mapped_reason() {
    let (mut signaling, service) = LoopbackCallingService::start(None, DEADLINE).await;
    service
        .events
        .send(ServiceEvent::ConversationEnd(
            json!({"code": 487, "subCode": 0}).to_string(),
        ))
        .expect("calling service");
    signaling
        .login(Some("8:client"), "ic3-token", "ring")
        .await
        .expect("login");

    let request = StartSessionRequest {
        target_id: "8:acs:host",
        avd_properties: None,
        offer: "v=0\r\n",
    };
    let error = tokio::time::timeout(DEADLINE, signaling.start_session(request))
        .await
        .expect("the session start ends")
        .expect_err("the conversation ended");

    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    let failure = ConnectFailure::from_io_error(&error).expect("typed failure");
    assert_eq!(
        failure,
        ConnectFailure::Closed(CloseReason::SessionTerminated(0x8453_0013))
    );
    assert_eq!(failure.disconnect_reason(), Some(0x130F));
}

// oracle: reference Windows App 2.0.1750.0 DirectStream.dll and 2.0.1747.0 rdclientax.dll as recorded in crates/ironrdp-directstream/PROTOCOL.md §When the connection fails
// oracle: mutant conversationEnd callback not taken for an end
#[tokio::test]
async fn a_conversation_end_after_the_channel_opened_fails_its_reads_with_the_mapped_reason() {
    let host = identity();
    let (mut signaling, service) = LoopbackCallingService::start(Some(host.clone()), DEADLINE).await;
    let (mut channel, _host_channel) = open_session(&mut signaling, &host, service.conversation).await;

    service
        .events
        .send(ServiceEvent::ConversationEnd(
            json!({"code": 430, "subCode": 10065}).to_string(),
        ))
        .expect("calling service");
    assert_read_ends(&mut channel, 0x8453_000E, 0xE0F).await;
}

/// Connects through the loopback calling service, checks that RDP bytes from the session host reach the client, and
/// returns the client's channel and the host's, which must stay open.
async fn open_session(
    signaling: &mut Ic3Signaling,
    host: &DtlsIdentity,
    conversation: JoinHandle<io::Result<Option<JoinHandle<io::Result<DataChannel>>>>>,
) -> (SessionChannel, DataChannel) {
    let connection = tokio::time::timeout(
        DEADLINE,
        connect_session(
            signaling,
            session_config(Some(host)),
            &identity(),
            ConnectOptions::default(),
        ),
    )
    .await
    .expect("the connect ends")
    .expect("connected");
    let mut host_channel = conversation
        .await
        .expect("conversation task")
        .expect("conversation")
        .expect("answered")
        .await
        .expect("host task")
        .expect("host channel");
    let mut channel = SessionChannel::new(connection.channel, connection.termination);

    host_channel.write_all(b"pdu").await.expect("write");
    let mut received = [0u8; 3];
    channel.read_exact(&mut received).await.expect("read before the end");
    assert_eq!(&received, b"pdu");
    (channel, host_channel)
}
