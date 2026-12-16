//! MS-RDPEMT tunnel over the AVD Nano side transport, beside a connection that stays on the gateway.
//!
//! Off by default: it needs the `nano-side` feature and the `ironrdp_nano_side_transport:i:1` property.
//!
//! A session host with ICE appends its ICE session description to the MS-RDPBCGR Initiate Multitransport Request
//! when the `CONCTRL` capabilities were not confirmed by the end of licensing, which is always the case here: the
//! client never advertises them, so the host sends only that request and moves channels with the MS-RDPEDYC
//! Soft-Sync Request, both of which the client already handles for RDP-UDP.
//! With the property set, the client:
//!
//! 1. joins the `CONCTRL` static channel;
//! 2. answers a request carrying a description with `S_OK`, which only tells the host it may move the channels once
//!    the tunnel is up, and goes on with the connection;
//! 3. gathers ICE candidates and sends its own description as `CONCTRL` type 21, which the host takes before any
//!    capabilities exchange;
//! 4. runs ICE as the controlled agent, the side transport over the selected path, then TLS, pinned to the main
//!    connection's certificate, and the Tunnel Create exchange;
//!    the host runs SMILES V1, without a header, unless its AVD configuration selects SMILES V2 for the connection,
//!    so the side transport learns the framing from the host's SYN+ACK;
//! 5. hands the tunnel to the session as its reliable UDP tunnel, onto which the host's Soft-Sync Request moves the
//!    channels.
//!
//! A request without a description, or any failure, leaves the session on the gateway.
//! See "Host side" in `crates/ironrdp-rdpnano/PROTOCOL.md` for the evidence.
//!
//! UNTESTED: no session host was reached this way. The client sends no STUN or TURN servers, and the side transport's
//! correlation ID is left zero, which the host logs and accepts.

use core::fmt;
use core::time::Duration;

use ironrdp_core::{AsAny, encode_vec};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_rdpeudp_tokio::{
    IceConnection, IceCredentials, IceGatherConfig, IceRole, RemoteIceDescription, StreamTunnelConfig, TunnelConfig,
    UdpTlsConfig, UdpTransport,
};
use ironrdp_rdpnano::conctrl::MultitransportInitiate;
use ironrdp_rdpnano::raw_udp::cookie_hash_property;
use ironrdp_rdpnano::side_connection::{SideTransportConfig, SmilesFraming};
use ironrdp_rdpnano::signaling::{ICE_MESSAGE_SESSION_DESCRIPTION, IceInfoPdu, SidebandSource, SidebandType};
use ironrdp_rdpnano_tokio::bridge::BridgeDatagrams;
use ironrdp_rdpnano_tokio::ice::{IceCandidate, IceSessionDescription};
use ironrdp_svc::{SvcClientProcessor, SvcMessage, SvcProcessor};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// `.rdp` property enabling the side transport tunnel.
pub const NANO_SIDE_TRANSPORT_PROPERTY: &str = "ironrdp_nano_side_transport";

/// `requestedProtocol` of the request the host attaches its description to: UDP-FEC-R.
const UDP_FEC_R: u16 = 1;

/// Limit on each step: candidate gathering, ICE checks, side transport, TLS and the Tunnel Create exchange.
///
/// The host gives the whole exchange 120 seconds unless a policy says otherwise.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether the configuration opts into the side transport tunnel.
pub(crate) fn enabled(properties: &ironrdp_propertyset::PropertySet) -> bool {
    properties.get::<i64>(NANO_SIDE_TRANSPORT_PROPERTY) == Some(1)
}

/// The `CONCTRL` static virtual channel.
///
/// It carries the client's ICE description and nothing else: without the capabilities exchange the host sends no
/// `CONCTRL` PDU, and any it sends is ignored.
#[derive(Debug, Default)]
pub struct ConnectionControlChannel;

impl ConnectionControlChannel {
    const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"CONCTRL\0");
}

impl AsAny for ConnectionControlChannel {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

impl SvcProcessor for ConnectionControlChannel {
    fn channel_name(&self) -> ChannelName {
        Self::CHANNEL_NAME
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        debug!(
            pdu_type = ironrdp_rdpnano::conctrl::pdu_type(payload),
            "Ignoring a connection control PDU"
        );
        Ok(Vec::new())
    }
}

impl SvcClientProcessor for ConnectionControlChannel {}

/// The part of an Initiate Multitransport Request the tunnel needs.
#[derive(Clone)]
pub struct SideTunnelRequest {
    request_id: u32,
    security_cookie: [u8; 16],
    host_description: IceSessionDescription,
}

impl fmt::Debug for SideTunnelRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SideTunnelRequest")
            .field("request_id", &self.request_id)
            .field("host_description", &self.host_description)
            .finish_non_exhaustive()
    }
}

impl SideTunnelRequest {
    /// Reads a UDP-FEC-R request body (after the security header) that carries the host's ICE description.
    pub fn from_request_data(data: &[u8]) -> Option<Self> {
        let request = ironrdp_core::decode::<MultitransportInitiate>(data).ok()?;
        if request.requested_protocol != UDP_FEC_R {
            return None;
        }
        let json = request.ice_session_description()?;
        let host_description = match IceSessionDescription::from_json(json) {
            Ok(description) => description,
            Err(error) => {
                warn!(%error, "Initiate Multitransport Request carries an ICE description IronRDP cannot read");
                return None;
            }
        };
        Some(Self {
            request_id: request.request_id,
            security_cookie: request.security_cookie,
            host_description,
        })
    }
}

/// What the tunnel needs from the main connection.
#[derive(Clone)]
pub struct SideTunnelSettings {
    /// Name the tunnel's TLS handshake presents.
    pub server_name: String,
    /// Validation policy of the tunnel's TLS handshake.
    pub tls: UdpTlsConfig,
    /// DER certificate of the main connection, which the tunnel's must equal.
    pub main_server_certificate: Vec<u8>,
}

impl fmt::Debug for SideTunnelSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SideTunnelSettings")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// Progress of a side transport tunnel.
#[derive(Debug)]
pub enum SideTunnelEvent {
    /// A `CONCTRL` PDU to send to the session host.
    ConnectionControl(Vec<u8>),
    /// The tunnel is up.
    Established(UdpTransport),
    /// The tunnel could not be set up; the session stays on the main connection.
    Failed,
}

/// Sets up the tunnel, reporting each `CONCTRL` PDU to send on `events` before going on.
///
/// # Errors
///
/// Fails when a step fails or times out; the caller then stays on the main connection.
pub async fn run_side_tunnel(
    request: SideTunnelRequest,
    settings: SideTunnelSettings,
    events: &mpsc::Sender<SideTunnelEvent>,
) -> Result<UdpTransport, String> {
    let gathered = ironrdp_rdpeudp_tokio::gather_ice_candidates(IceGatherConfig {
        servers: Vec::new(),
        timeout: STEP_TIMEOUT,
    })
    .await
    .map_err(|error| format!("gather ICE candidates: {error}"))?;
    let description = IceSessionDescription {
        username: gathered.credentials().username_fragment.clone(),
        password: gathered.credentials().password.clone(),
        pacing_ms: None,
        stun_timeout_ms: None,
        stun_retry_count: None,
        candidates: gathered
            .candidates()
            .iter()
            .filter_map(|candidate| IceCandidate::from_sdp(candidate))
            .collect(),
    };
    if description.candidates.is_empty() {
        return Err("no local ICE candidate translates to the session description".to_owned());
    }
    let pdu = encode_vec(&IceInfoPdu {
        sideband_type: SidebandType::new(SidebandSource::Ice, ICE_MESSAGE_SESSION_DESCRIPTION, 0),
        data: description.to_json(),
    })
    .map_err(|error| format!("encode ICE description: {error}"))?;
    events
        .send(SideTunnelEvent::ConnectionControl(pdu))
        .await
        .map_err(|_| "session ended".to_owned())?;

    let host = request.host_description;
    let connection = ironrdp_rdpeudp_tokio::connect_ice(
        gathered,
        RemoteIceDescription {
            credentials: IceCredentials {
                username_fragment: host.username.clone(),
                password: host.password.clone(),
            },
            candidates: host.to_sdp_candidates(),
        },
        IceRole::Controlled,
        STEP_TIMEOUT,
    )
    .await
    .map_err(|error| format!("ICE: {error}"))?;
    debug!(peer = ?connection.peer_addr(), "ICE selected a path to the session host");

    let side_config = SideTransportConfig {
        smiles_framing: SmilesFraming::Detect,
        ..SideTransportConfig::client(cookie_hash_property(&request.security_cookie), [0; 16], rand::random())
    };
    let stream =
        ironrdp_rdpnano_tokio::side_transport::connect_side_transport(IceLink(connection), side_config, STEP_TIMEOUT)
            .await
            .map_err(|error| format!("side transport: {error}"))?;

    let tunnel = ironrdp_rdpeudp_tokio::connect_tunnel_over_stream(
        stream,
        StreamTunnelConfig {
            server_name: settings.server_name,
            tls: settings.tls,
            tunnel_config: TunnelConfig {
                request_id: request.request_id,
                security_cookie: request.security_cookie,
            },
            main_server_certificate: Some(settings.main_server_certificate),
            tls_timeout: STEP_TIMEOUT,
            tunnel_timeout: STEP_TIMEOUT,
        },
    )
    .await
    .map_err(|error| format!("tunnel: {error}"))?;
    info!("MS-RDPEMT tunnel is up over the side transport");
    Ok(UdpTransport::from(tunnel))
}

/// A tunnel being set up in the background of the session.
#[derive(Debug, Default)]
pub(crate) struct SideTunnelTask {
    events: Option<mpsc::Receiver<SideTunnelEvent>>,
}

impl SideTunnelTask {
    /// Starts setting up the tunnel when the connection got a request for one.
    pub(crate) fn start(plan: Option<(SideTunnelRequest, SideTunnelSettings)>) -> Self {
        let Some((request, settings)) = plan else {
            return Self::default();
        };
        let (sender, receiver) = mpsc::channel(4);
        tokio::spawn(async move {
            match run_side_tunnel(request, settings, &sender).await {
                Ok(transport) => {
                    let _ = sender.send(SideTunnelEvent::Established(transport)).await;
                }
                Err(error) => {
                    warn!(%error, "Side transport tunnel failed; staying on the main connection");
                    let _ = sender.send(SideTunnelEvent::Failed).await;
                }
            }
        });
        Self { events: Some(receiver) }
    }

    /// Waits for the next event; never returns once the task ended or when there is none.
    pub(crate) async fn next_event(&mut self) -> SideTunnelEvent {
        if let Some(events) = &mut self.events {
            if let Some(event) = events.recv().await {
                return event;
            }
            self.events = None;
        }
        core::future::pending().await
    }
}

/// Applies an event to the session: sends a `CONCTRL` PDU, or makes the tunnel the session's reliable UDP tunnel.
pub(crate) fn apply_event(
    event: SideTunnelEvent,
    active_stage: &mut ironrdp_session::ActiveStage,
    transport: &mut Option<UdpTransport>,
) -> ironrdp_session::SessionResult<Vec<ironrdp_session::ActiveStageOutput>> {
    match event {
        SideTunnelEvent::ConnectionControl(pdu) => {
            let frame = active_stage.process_svc_processor_messages(ironrdp_svc::SvcProcessorMessages::<
                ConnectionControlChannel,
            >::new(vec![SvcMessage::from(pdu)]))?;
            Ok(vec![ironrdp_session::ActiveStageOutput::ResponseFrame(frame)])
        }
        SideTunnelEvent::Established(established) => {
            if transport.is_some() {
                warn!("A reliable UDP tunnel is already up; dropping the side transport tunnel");
                return settled(active_stage, true);
            }
            *transport = Some(established);
            settled(active_stage, true)
        }
        // A reliable UDP tunnel already up stays ready.
        SideTunnelEvent::Failed => settled(active_stage, transport.is_some()),
    }
}

/// Answers a Soft-Sync request the host sent while the tunnel was being set up.
fn settled(
    active_stage: &mut ironrdp_session::ActiveStage,
    ready: bool,
) -> ironrdp_session::SessionResult<Vec<ironrdp_session::ActiveStageOutput>> {
    match active_stage.settle_reliable_udp_dvc_tunnel(ready)? {
        Some(frame) => Ok(vec![ironrdp_session::ActiveStageOutput::ResponseFrame(frame)]),
        None => Ok(Vec::new()),
    }
}

/// An ICE path as a side transport link: one SMILES packet per datagram.
struct IceLink(IceConnection);

impl BridgeDatagrams for IceLink {
    async fn send<'a>(&'a self, datagram: &'a [u8]) -> std::io::Result<()> {
        self.0.send(datagram).await.map(|_| ())
    }

    async fn recv<'a>(&'a self, buffer: &'a mut [u8]) -> std::io::Result<usize> {
        self.0.recv(buffer).await
    }
}
