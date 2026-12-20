use core::fmt;
use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::time::Instant;

use ironrdp_directstream::pin::Fingerprint;
use ironrdp_directstream::sdp::{
    DataAnswer, DataOffer, DataProtocol, DataProtocols, DataSsrcs, IceCandidate, SessionDescription, Setup,
};
use ironrdp_directstream::session::{
    Action, CONNECTION_TIMEOUT_DISCONNECT_REASON, ChannelEvent, ClientSession, CloseReason, InvalidState,
    SessionConfig, TokenPurpose,
};
use ironrdp_rdpeudp_tokio::{
    IceCredentials, IceGatherConfig, IceGatheredCandidates, IceRole, IceServerConfig, RemoteIceDescription,
    connect_ice, gather_ice_candidates,
};
use tracing::debug;

use crate::data_channel::{DataChannel, open_data_channel};
use crate::dtls::{DtlsAssociation, DtlsIdentity, Role, establish};
use crate::media::VideoStream;
use crate::rtp_channel::{RtpDataParams, open_rtp_data_channel};
use crate::termination::SessionTermination;

/// What the client sends the signalling service when it starts the session.
#[derive(Debug, Clone, Copy)]
pub struct StartSessionRequest<'a> {
    /// Session host endpoint from orchestration.
    pub target_id: &'a str,
    /// Opaque properties from orchestration.
    pub avd_properties: Option<&'a str>,
    /// The SDP offer.
    pub offer: &'a str,
}

/// The session host's answer to a session start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAnswer {
    /// The SDP answer.
    pub sdp: String,
}

/// Signalling operations of a DirectStream connection.
///
/// [`crate::Ic3Signaling`] implements them against the Microsoft calling service.
pub trait Signaling {
    /// Acquires an Entra ID token for the calling service.
    fn acquire_token(&mut self, purpose: TokenPurpose) -> impl Future<Output = io::Result<String>> + Send;

    /// Logs in to the calling service.
    fn login(
        &mut self,
        client_mri: Option<&str>,
        token: &str,
        ic3_ring: &str,
    ) -> impl Future<Output = io::Result<()>> + Send;

    /// Sends the offer to the session host and returns its answer.
    fn start_session(
        &mut self,
        request: StartSessionRequest<'_>,
    ) -> impl Future<Output = io::Result<SessionAnswer>> + Send;

    /// Reports the session's result code once the signalling service ends the session.
    ///
    /// [`connect_session`] asks for it after the login, when it starts the session, and hands it to the connection.
    /// The termination keeps the connection that reports the end open, so ask for it after the login and keep it for as
    /// long as the session runs; see [`SessionTermination`].
    /// Signalling that cannot learn of an end returns [`SessionTermination::never`], as the default does.
    fn termination(&self) -> SessionTermination {
        SessionTermination::never()
    }
}

/// Network options of a connection.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// STUN and TURN servers for candidate gathering.
    pub ice_servers: Vec<IceServerConfig>,
    /// Longest time candidate gathering may take.
    pub gather_timeout: Duration,
    /// Data protocols to offer, or to accept when answering; both by default.
    pub data_protocols: DataProtocols,
    /// The protocol taken when both sides list both; SCTP by default, as the media stack takes for its pre-setup
    /// (`wb`) calls.
    pub preferred_data_protocol: DataProtocol,
    /// Longest time from the token request to the open data channel; 180 seconds by default, as Windows App's
    /// transport connection timer.
    ///
    /// It bounds the token and the login, which come before the connect budget starts, and the connect budget cannot
    /// outlast it.
    /// Windows App arms its timer once the token has arrived and leaves the token to its overall connection timeout;
    /// IronRDP counts the token too, so that a token that never comes fails the connection, but without the timer's
    /// [`ConnectFailure::ConnectionTimeout`].
    pub connection_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            gather_timeout: Duration::from_secs(5),
            data_protocols: DataProtocols::BOTH,
            preferred_data_protocol: DataProtocol::Sctp,
            connection_timeout: Duration::from_secs(180),
        }
    }
}

/// Why [`connect_session`] gave up, carried by the [`io::Error`] it returns.
///
/// It names the endings for which Windows App reports a disconnect reason; read it back with
/// [`ConnectFailure::from_io_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    /// [`ConnectOptions::connection_timeout`] ran out after the token arrived, as Windows App's transport connection
    /// timer fires.
    ConnectionTimeout,
    /// The session state machine ended the connection.
    Closed(CloseReason),
}

impl ConnectFailure {
    /// The failure an error of [`connect_session`] carries, if any.
    pub fn from_io_error(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }

    /// The disconnect reason Windows App reports for this failure, when it reports one.
    ///
    /// The connection timeout reports [`CONNECTION_TIMEOUT_DISCONNECT_REASON`]; see [`CloseReason::disconnect_reason`]
    /// for the others.
    pub fn disconnect_reason(self) -> Option<u32> {
        match self {
            Self::ConnectionTimeout => Some(CONNECTION_TIMEOUT_DISCONNECT_REASON),
            Self::Closed(reason) => reason.disconnect_reason(),
        }
    }

    fn kind(self) -> io::ErrorKind {
        match self {
            Self::ConnectionTimeout | Self::Closed(CloseReason::ConnectTimeout) => io::ErrorKind::TimedOut,
            Self::Closed(
                CloseReason::PeerCertificateMismatch
                | CloseReason::PeerCertificateNotVerified
                | CloseReason::LoginFailed,
            ) => io::ErrorKind::PermissionDenied,
            Self::Closed(CloseReason::SessionTerminated(_)) => io::ErrorKind::ConnectionAborted,
        }
    }
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionTimeout => f.write_str("DirectStream connection did not complete in time")?,
            Self::Closed(CloseReason::ConnectTimeout) => f.write_str("DirectStream connect budget exhausted")?,
            Self::Closed(CloseReason::PeerCertificateMismatch) => {
                f.write_str("DirectStream peer certificate does not match the pinned certificate")?
            }
            Self::Closed(CloseReason::PeerCertificateNotVerified) => {
                f.write_str("DirectStream data channel opened before the peer certificate was verified")?
            }
            Self::Closed(CloseReason::LoginFailed) => f.write_str("DirectStream login failed")?,
            Self::Closed(CloseReason::SessionTerminated(code)) => {
                write!(f, "DirectStream session terminated with code {code:#010x}")?
            }
        }
        match self.disconnect_reason() {
            Some(reason) => write!(f, " (disconnect reason {reason})"),
            None => Ok(()),
        }
    }
}

impl core::error::Error for ConnectFailure {}

impl From<ConnectFailure> for io::Error {
    fn from(failure: ConnectFailure) -> Self {
        Self::new(failure.kind(), failure)
    }
}

/// An open DirectStream connection.
#[derive(Debug)]
pub struct DirectStreamConnection {
    /// The data channel carrying the RDP byte stream.
    pub channel: DataChannel,
    /// The application sharing video stream the answer offered, when it offered one.
    pub video: Option<VideoStream>,
    /// Reports when the signalling service ends the session after the data channel opened.
    ///
    /// [`crate::SessionChannel`] fails the data channel's reads with it.
    pub termination: SessionTermination,
}

/// Connects a DirectStream session and returns its open data channel.
///
/// The steps follow [`ClientSession`]: token, login, then an SDP offer for the data section with freshly gathered ICE
/// candidates, ICE connectivity checks against the answer, a DTLS handshake in the role the answer leaves to the
/// client, and the data channel in the protocol the answer selects: `main-channel` over SCTP, or the RTP data mode.
/// The peer must present the certificate whose fingerprint the answer carries and, when orchestration pinned one, the
/// pinned certificate.
/// Everything from the token request to the open channel must complete within [`ConnectOptions::connection_timeout`],
/// and everything from the session start to the open channel must also fit in the configured connect budget, so a
/// signalling service that stops answering fails the connection rather than holding it.
/// When the signalling service ends the session before the data channel opened, the connection fails too.
/// Those timeouts and ends, and the endings of the session state machine, fail with an error carrying a
/// [`ConnectFailure`], which says the disconnect reason Windows App reports for them.
/// A token that does not arrive within the connection timeout is the exception: it fails with an
/// [`io::ErrorKind::TimedOut`] error without a [`ConnectFailure`], since Windows App's timer starts only once the token
/// has arrived.
// UNTESTED: interoperability with a Microsoft session host; see `PROTOCOL.md` for what is not recovered.
pub async fn connect_session<S: Signaling>(
    signaling: &mut S,
    config: SessionConfig,
    identity: &DtlsIdentity,
    options: ConnectOptions,
) -> io::Result<DirectStreamConnection> {
    let mut session = ClientSession::new(config);
    let mut actions = VecDeque::from(session.start().map_err(state_error)?);
    let connection_deadline = tokio::time::Instant::now() + options.connection_timeout;

    while let Some(action) = actions.pop_front() {
        match action {
            Action::AcquireToken(purpose) => {
                // Windows App's transport connection timer starts only once the token has arrived, so a token that
                // never comes does not end with that timer's failure.
                let token = tokio::time::timeout_at(connection_deadline, signaling.acquire_token(purpose))
                    .await
                    .unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "DirectStream token did not arrive within the connection timeout",
                        ))
                    })?;
                actions.extend(session.token_acquired(token).map_err(state_error)?);
            }
            Action::Login {
                client_mri,
                token,
                ic3_ring,
            } => {
                let login = signaling.login(client_mri.as_deref(), &token, &ic3_ring);
                let login = tokio::time::timeout_at(connection_deadline, login)
                    .await
                    .unwrap_or_else(|_| Err(ConnectFailure::ConnectionTimeout.into()));
                if let Err(error) = login {
                    let _ = session.login_failed();
                    return Err(error);
                }
                actions.extend(session.logged_in(Instant::now()).map_err(state_error)?);
            }
            Action::StartSession {
                target_id,
                avd_properties,
                expected_peer_certificate,
            } => {
                // The signalling service can end the session from here on; until the data channel opens, that ends the
                // connection attempt.
                let mut termination = signaling.termination();
                let connect = async {
                    let budget = session
                        .poll_timeout()
                        .ok_or_else(|| io::Error::other("connect budget is not running"))?;
                    let connection_deadline = connection_deadline.into_std();
                    // Whichever of the connection timeout and the connect budget runs out first ends the attempt.
                    let connection_timeout_first = connection_deadline < budget;
                    let deadline = budget.min(connection_deadline);
                    let attempt = async {
                        let local = gather(&options).await?;
                        let local_ssrcs = options.data_protocols.rtp.then(RtpDataParams::random_local);
                        let offer = build_offer(&local, identity, Setup::ActPass, options.data_protocols, local_ssrcs);
                        let request = StartSessionRequest {
                            target_id: &target_id,
                            avd_properties: avd_properties.as_deref(),
                            offer: &offer,
                        };
                        let answer = signaling.start_session(request).await?;
                        let answer = DataAnswer::from_sdp(&answer.sdp).map_err(invalid_data)?;
                        if let Some(pin) = &expected_peer_certificate
                            && pin.fingerprint() != answer.fingerprint
                        {
                            return Err(close_error(CloseReason::PeerCertificateMismatch));
                        }
                        let role = match answer.setup.offerer_role() {
                            Some(Setup::Active) => Role::Active,
                            _ => Role::Passive,
                        };
                        let video = answer.video.as_ref().and_then(VideoStream::from_section);
                        let protocol = answer
                            .selected_protocol(options.data_protocols, options.preferred_data_protocol)
                            .map_err(invalid_data)?;
                        let data = match (protocol, local_ssrcs) {
                            (DataProtocol::Rtp, Some(local)) => DataParams::Rtp(RtpDataParams {
                                local,
                                remote: answer.ssrcs,
                            }),
                            _ => DataParams::Sctp,
                        };
                        let ice = connect_ice(
                            local,
                            remote_description(&answer),
                            IceRole::Controlling,
                            remaining(deadline),
                        )
                        .await
                        .map_err(io::Error::other)?;
                        debug!(peer = ?ice.peer_addr(), ?role, ?protocol, "DirectStream ICE connected");
                        Ok((ice, role, answer.fingerprint, video, data))
                    };
                    let (ice, role, answer_fingerprint, video, data) =
                        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), attempt).await {
                            Ok(result) => result?,
                            Err(_) => return Err(timed_out(&mut session, connection_timeout_first)),
                        };

                    let mut verify_peer = |der: &[u8]| -> io::Result<()> {
                        if Fingerprint::of_certificate(der) != answer_fingerprint {
                            return Err(close_error(CloseReason::PeerCertificateMismatch));
                        }
                        match session.peer_certificate(der).map_err(state_error)?.first() {
                            Some(Action::Terminate(reason)) => Err(close_error(*reason)),
                            _ => Ok(()),
                        }
                    };
                    let association = match establish(ice, role, identity, &mut verify_peer, deadline).await {
                        Ok(association) => association,
                        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                            return Err(timed_out(&mut session, connection_timeout_first));
                        }
                        Err(error) => return Err(error),
                    };
                    let channel = match tokio::time::timeout_at(
                        tokio::time::Instant::from_std(deadline),
                        open_channel(association, data),
                    )
                    .await
                    {
                        Ok(channel) => channel?,
                        Err(_) => return Err(timed_out(&mut session, connection_timeout_first)),
                    };

                    match session
                        .channel_event(ChannelEvent::Opened)
                        .map_err(state_error)?
                        .first()
                    {
                        Some(Action::Connected) => Ok((channel, video)),
                        Some(Action::Terminate(reason)) => Err(close_error(*reason)),
                        _ => Err(io::Error::other("data channel opened without a connection")),
                    }
                };
                return tokio::select! {
                    biased;
                    code = termination.wait() => {
                        debug!(
                            code = format_args!("{code:#010x}"),
                            "Signalling ended the session while connecting"
                        );
                        session.session_terminated(code);
                        Err(close_error(CloseReason::SessionTerminated(code)))
                    }
                    connected = connect => {
                        let (channel, video) = connected?;
                        Ok(DirectStreamConnection {
                            channel,
                            video,
                            termination,
                        })
                    }
                };
            }
            Action::UpdateToken { .. } | Action::Connected => {}
            Action::Terminate(reason) => return Err(close_error(reason)),
        }
    }

    Err(io::Error::other(
        "DirectStream session ended before its data channel opened",
    ))
}

/// How the data channel travels once DTLS is up.
#[derive(Debug, Clone, Copy)]
enum DataParams {
    Sctp,
    Rtp(RtpDataParams),
}

async fn open_channel(association: DtlsAssociation, data: DataParams) -> io::Result<DataChannel> {
    match data {
        DataParams::Sctp => open_data_channel(association).await,
        DataParams::Rtp(params) => open_rtp_data_channel(association, params),
    }
}

/// The session host side of [`connect_session`], for loopback peers: answers an offer, then completes the connection.
#[derive(Debug)]
pub struct PendingAnswer {
    local: IceGatheredCandidates,
    remote: RemoteIceDescription,
    offer_fingerprint: Fingerprint,
    sdp: String,
    data: DataParams,
}

impl PendingAnswer {
    /// The SDP answer to return through signalling.
    pub fn sdp(&self) -> &str {
        &self.sdp
    }

    /// The data protocol the answer selected.
    pub fn data_protocol(&self) -> DataProtocol {
        match self.data {
            DataParams::Sctp => DataProtocol::Sctp,
            DataParams::Rtp(_) => DataProtocol::Rtp,
        }
    }

    /// Gathers candidates and answers a client's offer, taking the passive DTLS role.
    ///
    /// The answer lists the one data protocol it selects among those both sides accept, as the media stack's answers
    /// do.
    pub async fn answer(offer: &str, identity: &DtlsIdentity, options: &ConnectOptions) -> io::Result<Self> {
        let description = SessionDescription::parse(offer).map_err(invalid_data)?;
        let data = description
            .media(ironrdp_directstream::sdp::DATA_MEDIA)
            .ok_or_else(|| invalid_data("offer has no data section"))?;
        let attribute = |name: &str| {
            data.attribute(name)
                .map(str::trim)
                .ok_or_else(|| invalid_data(format!("offer has no {name}")))
        };
        let offer_fingerprint =
            Fingerprint::from_sdp_value(attribute("fingerprint")?).ok_or_else(|| invalid_data("offer fingerprint"))?;
        let remote = RemoteIceDescription {
            credentials: IceCredentials {
                username_fragment: attribute("ice-ufrag")?.to_owned(),
                password: attribute("ice-pwd")?.to_owned(),
            },
            candidates: data
                .attributes("candidate")
                .filter_map(IceCandidate::parse)
                .filter(|candidate| candidate.is_udp() && candidate.component == 1)
                .map(|candidate| candidate.to_attribute_value())
                .collect(),
        };
        let offered = DataProtocols::parse(data.attribute("x-data-protocol").unwrap_or_default());
        let protocol = options
            .data_protocols
            .select(offered, options.preferred_data_protocol)
            .ok_or_else(|| invalid_data("offer shares no data protocol"))?;
        let (protocols, data_params, local_ssrcs) = match protocol {
            DataProtocol::Sctp => (DataProtocols::SCTP, DataParams::Sctp, None),
            DataProtocol::Rtp => {
                let local_ssrcs = RtpDataParams::random_local();
                let params = RtpDataParams {
                    local: local_ssrcs,
                    remote: DataSsrcs::from_media(data),
                };
                (DataProtocols::RTP, DataParams::Rtp(params), Some(local_ssrcs))
            }
        };
        let local = gather(options).await?;
        let sdp = build_offer(&local, identity, Setup::Passive, protocols, local_ssrcs);
        Ok(Self {
            local,
            remote,
            offer_fingerprint,
            sdp,
            data: data_params,
        })
    }

    /// Completes ICE, DTLS and the data channel.
    pub async fn complete(self, identity: &DtlsIdentity, timeout: Duration) -> io::Result<DataChannel> {
        let deadline = Instant::now() + timeout;
        let ice = connect_ice(self.local, self.remote, IceRole::Controlled, timeout)
            .await
            .map_err(io::Error::other)?;
        let expected = self.offer_fingerprint;
        let mut verify_peer = |der: &[u8]| -> io::Result<()> {
            if Fingerprint::of_certificate(der) == expected {
                Ok(())
            } else {
                Err(close_error(CloseReason::PeerCertificateMismatch))
            }
        };
        let association = establish(ice, Role::Passive, identity, &mut verify_peer, deadline).await?;
        open_channel(association, self.data).await
    }
}

async fn gather(options: &ConnectOptions) -> io::Result<IceGatheredCandidates> {
    gather_ice_candidates(IceGatherConfig {
        servers: options.ice_servers.clone(),
        timeout: options.gather_timeout,
    })
    .await
    .map_err(io::Error::other)
}

fn build_offer(
    local: &IceGatheredCandidates,
    identity: &DtlsIdentity,
    setup: Setup,
    protocols: DataProtocols,
    ssrcs: Option<DataSsrcs>,
) -> String {
    let first = local
        .candidates()
        .iter()
        .find_map(|candidate| IceCandidate::parse(candidate));
    DataOffer {
        connection_address: first
            .as_ref()
            .map_or_else(|| String::from("0.0.0.0"), |candidate| candidate.address.clone()),
        port: first.as_ref().map_or(9, |candidate| candidate.port),
        ice_ufrag: local.credentials().username_fragment.clone(),
        ice_pwd: local.credentials().password.clone(),
        candidates: local.candidates().to_vec(),
        fingerprint: identity.fingerprint(),
        setup,
        protocols,
        ssrcs,
    }
    .to_sdp()
}

fn remote_description(answer: &DataAnswer) -> RemoteIceDescription {
    RemoteIceDescription {
        credentials: IceCredentials {
            username_fragment: answer.ice_ufrag.clone(),
            password: answer.ice_pwd.clone(),
        },
        candidates: answer.candidates.iter().map(IceCandidate::to_attribute_value).collect(),
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1))
}

/// Returns the error for an exhausted deadline: the connection timeout's when it ran out first, and otherwise the
/// connect budget's, ending the session.
fn timed_out(session: &mut ClientSession, connection_timeout_first: bool) -> io::Error {
    if connection_timeout_first {
        return ConnectFailure::ConnectionTimeout.into();
    }
    let deadline = session.poll_timeout().unwrap_or_else(Instant::now);
    match session.handle_timeout(deadline.max(Instant::now())).first() {
        Some(Action::Terminate(reason)) => close_error(*reason),
        _ => close_error(CloseReason::ConnectTimeout),
    }
}

fn close_error(reason: CloseReason) -> io::Error {
    ConnectFailure::Closed(reason).into()
}

fn invalid_data(error: impl Into<Box<dyn core::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn state_error(error: InvalidState) -> io::Error {
    io::Error::other(error)
}
