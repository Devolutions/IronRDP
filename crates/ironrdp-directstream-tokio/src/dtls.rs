use core::fmt;
use core::net::SocketAddr;
use core::time::Duration;
use std::io;
use std::sync::Arc;
use std::time::Instant;

use dimpl::{Config, Dtls, DtlsCertificate, Output, SrtpProfile};
use ironrdp_directstream::pin::Fingerprint;
use ironrdp_directstream::srtp;
use ironrdp_directstream::xdata;
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, trace};

/// Largest datagram read from the transport.
const MAX_DATAGRAM: usize = 2048;

/// Records queued in each direction between the DTLS engine and its users.
const QUEUE_DEPTH: usize = 256;

/// Times the closing alert is sent, and the pause before each repetition.
///
/// DTLS does not retransmit alerts ([RFC 6347] section 4.1.2.7), yet the closing alert is the only end-of-stream
/// signal of the data channel's RTP mode, so one lost datagram would leave the peer waiting for good.
/// A peer that already closed ignores the repetitions.
///
/// [RFC 6347]: https://www.rfc-editor.org/rfc/rfc6347#section-4.1.2.7
const CLOSE_NOTIFY_SENDS: [Duration; 3] = [Duration::ZERO, Duration::from_millis(20), Duration::from_millis(100)];

/// A DTLS certificate and its private key.
#[derive(Clone)]
pub struct DtlsIdentity {
    certificate: Vec<u8>,
    private_key: Vec<u8>,
}

impl fmt::Debug for DtlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DtlsIdentity")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl DtlsIdentity {
    /// Wraps a DER certificate and its DER private key (PKCS#8 or SEC1), on curve P-256 or P-384.
    pub fn new(certificate_der: Vec<u8>, private_key_der: Vec<u8>) -> Self {
        Self {
            certificate: certificate_der,
            private_key: private_key_der,
        }
    }

    /// The DER certificate, as advertised in orchestration and presented in the handshake.
    pub fn certificate_der(&self) -> &[u8] {
        &self.certificate
    }

    /// SHA-256 fingerprint of the certificate.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_certificate(&self.certificate)
    }
}

/// DTLS role of the local endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Sends the first handshake flight (DTLS client).
    Active,
    /// Answers the peer's handshake (DTLS server).
    Passive,
}

/// A datagram path to the peer: a connected UDP socket or an ICE connection.
pub trait DatagramTransport: Send + Sync + 'static {
    /// Sends one datagram.
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;

    /// Receives one datagram.
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;

    /// Address of the peer, when known.
    fn peer_addr(&self) -> Option<SocketAddr>;
}

impl DatagramTransport for UdpSocket {
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send {
        UdpSocket::send(self, buf)
    }

    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send {
        UdpSocket::recv(self, buf)
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        UdpSocket::peer_addr(self).ok()
    }
}

impl DatagramTransport for ironrdp_rdpeudp_tokio::IceConnection {
    fn send(&self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send {
        ironrdp_rdpeudp_tokio::IceConnection::send(self, buf)
    }

    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send {
        ironrdp_rdpeudp_tokio::IceConnection::recv(self, buf)
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        ironrdp_rdpeudp_tokio::IceConnection::peer_addr(self)
    }
}

/// DTLS-SRTP keying material and the profile the handshake selected.
#[derive(Clone)]
pub struct SrtpKeys {
    pub material: Vec<u8>,
    /// IANA profile identifier ([RFC 5764] section 4.1.2), for example 1 for `SRTP_AES128_CM_HMAC_SHA1_80`.
    ///
    /// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.1.2
    pub profile: u16,
}

impl fmt::Debug for SrtpKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpKeys")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

/// An established DTLS association carrying application data records, with SRTP datagrams split off.
///
/// Datagrams are told apart by their first byte ([RFC 7983] section 7): 20 to 63 are DTLS records, 128 to 191 are
/// RTP or RTCP.
/// RTP of the data channel's RTP mode (payload types 126 and 127) goes to [`Self::take_data_media`], other RTP to
/// [`Self::take_media`], and RTCP to both.
///
/// [RFC 7983]: https://www.rfc-editor.org/rfc/rfc7983#section-7
pub struct DtlsAssociation {
    pub(crate) outgoing: mpsc::Sender<Vec<u8>>,
    pub(crate) incoming: Mutex<mpsc::Receiver<Vec<u8>>>,
    datagrams: mpsc::Sender<Vec<u8>>,
    media: std::sync::Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    data_media: std::sync::Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    peer_certificate: Vec<u8>,
    srtp: Option<SrtpKeys>,
    role: Role,
    peer_addr: Option<SocketAddr>,
    driver: JoinHandle<()>,
}

impl fmt::Debug for DtlsAssociation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DtlsAssociation")
            .field("role", &self.role)
            .field("peer", &Fingerprint::of_certificate(&self.peer_certificate))
            .field("srtp", &self.srtp)
            .finish_non_exhaustive()
    }
}

impl DtlsAssociation {
    /// The DER certificate the peer presented in the handshake.
    pub fn peer_certificate(&self) -> &[u8] {
        &self.peer_certificate
    }

    /// The local DTLS role.
    pub fn role(&self) -> Role {
        self.role
    }

    /// DTLS-SRTP keying material, when the handshake negotiated an SRTP profile.
    pub fn srtp_keys(&self) -> Option<&SrtpKeys> {
        self.srtp.as_ref()
    }

    /// The negotiated SRTP profile, this end's DTLS side, and the keying material, to key SRTP and SRTCP contexts.
    pub(crate) fn srtp_context(&self) -> io::Result<(srtp::SrtpProfile, srtp::DtlsSide, &[u8])> {
        let keys = self
            .srtp_keys()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "DTLS handshake negotiated no SRTP profile"))?;
        let profile = srtp::SrtpProfile::from_id(keys.profile).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("SRTP profile {:#06x} is not supported", keys.profile),
            )
        })?;
        let side = match self.role {
            Role::Active => srtp::DtlsSide::Client,
            Role::Passive => srtp::DtlsSide::Server,
        };
        Ok((profile, side, &keys.material))
    }

    /// Address of the peer, when the transport knows it.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_addr
    }

    /// Takes the receiver of SRTP and SRTCP datagrams; later calls return `None`.
    pub fn take_media(&self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.media.lock().ok()?.take()
    }

    /// Takes the receiver of the data channel's SRTP datagrams in the RTP mode, and of SRTCP; later calls return
    /// `None`.
    pub fn take_data_media(&self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.data_media.lock().ok()?.take()
    }

    /// Sends one SRTP or SRTCP datagram as is.
    pub async fn send_datagram(&self, datagram: Vec<u8>) -> io::Result<()> {
        self.datagrams
            .send(datagram)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "DTLS association closed"))
    }

    /// Sends one application data record.
    pub async fn send(&self, record: Vec<u8>) -> io::Result<()> {
        self.outgoing
            .send(record)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "DTLS association closed"))
    }

    /// Receives one application data record; `None` once the peer closed the association.
    pub async fn recv(&self) -> Option<Vec<u8>> {
        self.incoming.lock().await.recv().await
    }

    /// Whether the task driving the association has stopped.
    pub fn is_finished(&self) -> bool {
        self.driver.is_finished()
    }
}

/// Runs a DTLS 1.2 handshake over a datagram transport.
///
/// `verify_peer` sees the peer's DER certificate before the handshake completes; an error from it aborts the handshake.
/// The handshake fails with [`io::ErrorKind::TimedOut`] if it has not completed by `deadline`.
pub async fn establish<T: DatagramTransport>(
    transport: T,
    role: Role,
    identity: &DtlsIdentity,
    verify_peer: &mut (dyn FnMut(&[u8]) -> io::Result<()> + Send),
    deadline: Instant,
) -> io::Result<DtlsAssociation> {
    let certificate = DtlsCertificate {
        certificate: identity.certificate.clone(),
        private_key: identity.private_key.clone(),
    };
    // The media stack opens its DTLS pipe with DTLS 1.2.
    let mut dtls = Dtls::new_12(Arc::new(Config::default()), certificate, Instant::now());
    if role == Role::Active {
        dtls.set_active(true);
    }
    // dimpl initializes its handshake state, such as the server random, on the first timeout.
    dtls.handle_timeout(Instant::now()).map_err(dtls_error)?;
    let peer_addr = transport.peer_addr();
    let mut engine = Engine {
        dtls,
        transport,
        out: vec![0; MAX_DATAGRAM],
        next_timeout: None,
    };
    let (media_tx, media_rx) = mpsc::channel(QUEUE_DEPTH);
    let (data_media_tx, data_media_rx) = mpsc::channel(QUEUE_DEPTH);
    let media = MediaQueues {
        media: media_tx,
        data: data_media_tx,
    };

    let mut events = Vec::new();
    let mut peer_certificate = None;
    let mut srtp = None;
    let mut early_data = Vec::new();
    let mut datagram = vec![0; MAX_DATAGRAM];
    engine.flush(&mut events).await?;
    loop {
        let mut connected = false;
        for event in events.drain(..) {
            match event {
                Event::PeerCertificate(der) => {
                    verify_peer(&der)?;
                    peer_certificate = Some(der);
                }
                Event::Keys(keys) => srtp = Some(keys),
                Event::Connected => connected = true,
                Event::Data(data) => early_data.push(data),
                Event::CloseNotify => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "peer closed the DTLS association during the handshake",
                    ));
                }
            }
        }
        if connected {
            break;
        }

        let timer = engine.next_timeout;
        let wake = tokio::select! {
            received = engine.transport.recv(&mut datagram) => Wake::Datagram(received?),
            () = sleep_until_opt(timer) => Wake::Timer,
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Wake::Deadline,
        };
        match wake {
            Wake::Datagram(len) => engine.receive(&datagram[..len], &media)?,
            Wake::Timer => engine.dtls.handle_timeout(Instant::now()).map_err(dtls_error)?,
            Wake::Deadline | Wake::Local(_) | Wake::Raw(_) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "DTLS handshake timed out"));
            }
        }
        engine.flush(&mut events).await?;
    }

    // dimpl reports the peer certificate before completing a certificate-authenticated handshake.
    let peer_certificate = peer_certificate.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "DTLS handshake completed without a peer certificate",
        )
    })?;

    let (outgoing_tx, outgoing_rx) = mpsc::channel(QUEUE_DEPTH);
    let (incoming_tx, incoming_rx) = mpsc::channel(QUEUE_DEPTH);
    let (datagrams_tx, datagrams_rx) = mpsc::channel(QUEUE_DEPTH);
    for data in early_data {
        let _ = incoming_tx.try_send(data);
    }
    let driver = tokio::spawn(async move {
        if let Err(error) = engine.drive(outgoing_rx, incoming_tx, datagrams_rx, media).await {
            debug!(%error, "DirectStream DTLS association stopped");
        }
    });

    Ok(DtlsAssociation {
        outgoing: outgoing_tx,
        incoming: Mutex::new(incoming_rx),
        datagrams: datagrams_tx,
        media: std::sync::Mutex::new(Some(media_rx)),
        data_media: std::sync::Mutex::new(Some(data_media_rx)),
        peer_certificate,
        srtp,
        role,
        peer_addr,
        driver,
    })
}

enum Event {
    Connected,
    PeerCertificate(Vec<u8>),
    Keys(SrtpKeys),
    Data(Vec<u8>),
    CloseNotify,
}

enum Wake {
    Datagram(usize),
    Local(Option<Vec<u8>>),
    Raw(Option<Vec<u8>>),
    Timer,
    Deadline,
}

/// Where received SRTP and SRTCP datagrams go.
struct MediaQueues {
    media: mpsc::Sender<Vec<u8>>,
    data: mpsc::Sender<Vec<u8>>,
}

impl MediaQueues {
    fn route(&self, datagram: &[u8]) {
        let rtcp = xdata::is_rtcp(datagram);
        let data = xdata::is_data_rtp(datagram);
        if (rtcp || !data) && self.media.try_send(datagram.to_vec()).is_err() {
            trace!("Dropping a media datagram: no reader or queue full");
        }
        if (rtcp || data) && self.data.try_send(datagram.to_vec()).is_err() {
            trace!("Dropping a data channel datagram: no reader or queue full");
        }
    }
}

struct Engine<T> {
    dtls: Dtls,
    transport: T,
    out: Vec<u8>,
    next_timeout: Option<Instant>,
}

impl<T: DatagramTransport> Engine<T> {
    /// Hands a datagram to DTLS, or to the media queues when it is RTP or RTCP.
    fn receive(&mut self, datagram: &[u8], media: &MediaQueues) -> io::Result<()> {
        match datagram.first() {
            Some(20..=63) => self.dtls.handle_packet(datagram).map_err(dtls_error),
            Some(128..=191) => {
                media.route(datagram);
                Ok(())
            }
            _ => {
                trace!("Ignoring a datagram that is neither DTLS nor RTP");
                Ok(())
            }
        }
    }

    /// Sends pending records and collects events until the engine asks to wait.
    async fn flush(&mut self, events: &mut Vec<Event>) -> io::Result<()> {
        let Self {
            dtls,
            transport,
            out,
            next_timeout,
        } = self;
        loop {
            match dtls.poll_output(out) {
                Output::Packet(packet) => {
                    transport.send(packet).await?;
                }
                Output::BufferTooSmall { needed } => out.resize(needed, 0),
                Output::Timeout(at) => {
                    *next_timeout = Some(at);
                    return Ok(());
                }
                Output::Connected => events.push(Event::Connected),
                Output::PeerCert(der) => events.push(Event::PeerCertificate(der.to_vec())),
                Output::KeyingMaterial(material, profile) => events.push(Event::Keys(SrtpKeys {
                    material: material.to_vec(),
                    profile: profile_id(profile),
                })),
                Output::ApplicationData(data) => events.push(Event::Data(data.to_vec())),
                Output::CloseNotify => events.push(Event::CloseNotify),
                _ => {}
            }
        }
    }

    /// Sends the closing alert the engine queued, repeated as [`CLOSE_NOTIFY_SENDS`] says.
    async fn send_close_notify(&mut self) -> io::Result<()> {
        let mut alert = Vec::new();
        loop {
            match self.dtls.poll_output(&mut self.out) {
                Output::Packet(packet) => alert.push(packet.to_vec()),
                Output::BufferTooSmall { needed } => self.out.resize(needed, 0),
                Output::Timeout(_) => break,
                _ => {}
            }
        }
        for pause in CLOSE_NOTIFY_SENDS {
            tokio::time::sleep(pause).await;
            for packet in &alert {
                self.transport.send(packet).await?;
            }
        }
        Ok(())
    }

    /// Moves records between the transport and the queues until either side closes.
    async fn drive(
        mut self,
        mut outgoing: mpsc::Receiver<Vec<u8>>,
        incoming: mpsc::Sender<Vec<u8>>,
        mut raw: mpsc::Receiver<Vec<u8>>,
        media: MediaQueues,
    ) -> io::Result<()> {
        let mut events = Vec::new();
        let mut datagram = vec![0; MAX_DATAGRAM];
        let mut raw_open = true;
        loop {
            let timer = self.next_timeout;
            let wake = tokio::select! {
                received = self.transport.recv(&mut datagram) => Wake::Datagram(received?),
                record = outgoing.recv() => Wake::Local(record),
                datagram = raw.recv(), if raw_open => Wake::Raw(datagram),
                () = sleep_until_opt(timer) => Wake::Timer,
            };
            match wake {
                Wake::Datagram(len) => self.receive(&datagram[..len], &media)?,
                Wake::Raw(Some(datagram)) => {
                    self.transport.send(&datagram).await?;
                    continue;
                }
                Wake::Raw(None) => {
                    raw_open = false;
                    continue;
                }
                Wake::Local(None) => {
                    self.dtls.close().map_err(dtls_error)?;
                    return self.send_close_notify().await;
                }
                Wake::Local(Some(record)) => {
                    self.dtls.send_application_data(&record).map_err(dtls_error)?;
                }
                Wake::Timer | Wake::Deadline => self.dtls.handle_timeout(Instant::now()).map_err(dtls_error)?,
            }
            self.flush(&mut events).await?;

            for event in events.drain(..) {
                match event {
                    Event::Data(data) => {
                        if incoming.send(data).await.is_err() {
                            return Ok(());
                        }
                    }
                    Event::CloseNotify => return Ok(()),
                    Event::Connected | Event::PeerCertificate(_) | Event::Keys(_) => {}
                }
            }
        }
    }
}

fn profile_id(profile: SrtpProfile) -> u16 {
    match profile {
        SrtpProfile::AES128_CM_SHA1_80 => 0x0001,
        SrtpProfile::AEAD_AES_128_GCM => 0x0007,
        SrtpProfile::AEAD_AES_256_GCM => 0x0008,
        _ => 0,
    }
}

/// Sleeps until `at`, or forever when there is no time.
pub(crate) async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => core::future::pending().await,
    }
}

fn dtls_error(error: dimpl::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("DTLS: {error}"))
}
