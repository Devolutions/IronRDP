use core::mem;
use core::net::SocketAddr;
use std::sync::Arc;

use ironrdp_core::{WriteBuf, decode};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{PduHint, gcc, mcs, nego, rdp};
use ironrdp_svc::{StaticChannelSet, StaticVirtualChannel};
use tracing::{debug, error, info, warn};

use super::{ConnectionResult, encode_send_data_request};
use crate::channel_connection::{ChannelConnectionSequence, ChannelConnectionState};
use crate::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationSequence, ConnectionActivationState,
};
use crate::license_exchange::{LicenseExchangeSequence, NoopLicenseCache};
use crate::{
    Config, ConnectorError, ConnectorErrorExt as _, ConnectorErrorKind, ConnectorResult, Effect, NegotiationFailure,
    Sequence as _, State as _, Written, encode_x224_packet, general_err, reason_err,
};

/// Protocols advertised in the X.224 connection request of a vmconnect session.
///
/// We offer the same set a standard client would (matching mstsc/FreeRDP), but a Direct Approach
/// host must still answer with plain `HYBRID` — see [`VMCONNECT_CREDSSP_PROTOCOL`] and the check in
/// the vmconnect Connection Initiation phase.
const HYPERV_SECURITY_PROTOCOL: nego::SecurityProtocol = nego::SecurityProtocol::HYBRID_EX
    .union(nego::SecurityProtocol::SSL)
    .union(nego::SecurityProtocol::HYBRID);

/// CredSSP semantics used by vmconnect.
///
/// CredSSP runs before X.224 negotiation, so no protocol has been selected yet; the host expects
/// plain HYBRID-style CredSSP (no Early User Authorization Result).
const VMCONNECT_CREDSSP_PROTOCOL: nego::SecurityProtocol = nego::SecurityProtocol::HYBRID;

/// Data shared across the phases of a single connection.
///
/// The phases are otherwise independent; anything one phase computes that a later phase needs (the
/// negotiated protocol, the channel IDs, the final result) is deposited here.
#[derive(Debug)]
pub(crate) struct ConnectionContext {
    pub config: Config,
    /// The client address to be used in the Client Info PDU.
    pub client_addr: SocketAddr,
    pub static_channels: StaticChannelSet,
    pub selected_protocol: Option<nego::SecurityProtocol>,
    /// MCS channel ID of the message channel, once negotiated.
    pub message_channel_id: Option<u16>,
    pub io_channel_id: Option<u16>,
    pub user_channel_id: Option<u16>,
    pub result: Option<ConnectionResult>,
    /// Which profile the connector is walking; the Connection Initiation and CredSSP phases behave
    /// differently for `vmconnect`.
    pub profile_kind: ProfileKind,
}

/// The connection ordering (profile) the connector is walking.
///
/// Only the front phases (Connection Initiation, CredSSP) differ between the two; the tail is
/// identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileKind {
    Standard,
    VmConnect,
}

/// One stage of the connection sequence.
///
/// A phase owns whatever micro-state it needs to run its own PDU exchange, then tells the connector
/// whether to keep stepping it ([`PhaseStep::Stay`]) or move on ([`PhaseStep::Advance`] /
/// [`PhaseStep::Handoff`]).
pub(crate) trait Phase: Send + core::fmt::Debug {
    fn name(&self) -> &'static str;

    fn next_pdu_hint(&self) -> Option<&dyn PduHint>;

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep>;

    fn effect(&self, _ctx: &ConnectionContext) -> Effect {
        Effect::None
    }

    /// The security protocol whose CredSSP semantics apply while this phase is the CredSSP phase.
    ///
    /// Non-CredSSP phases return `None`.
    fn credssp_protocol(&self, _ctx: &ConnectionContext) -> Option<nego::SecurityProtocol> {
        None
    }
}

pub(crate) enum PhaseStep {
    /// Remain in this phase; its micro-state advanced internally.
    Stay(Written),
    /// This phase is done; the connector builds the next phase from the profile.
    Advance(Written),
    /// This phase is done and hands a pre-built successor to the connector.
    ///
    /// Used when the successor can't be rebuilt from the [`ConnectionContext`] alone, because it
    /// already consumed the PDU that was just read (the mid-PDU licensing start).
    Handoff(Written, Box<dyn Phase>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PhaseKind {
    ConnectionInitiation,
    SecurityUpgrade,
    Credssp,
    BasicSettings,
    ChannelConnection,
    SecureSettings,
    AutoDetect,
    Licensing,
    Activation,
}

/// Builds a fresh phase for `kind` from the current context.
///
/// # Panics
///
/// Panics if the context is missing data the phase needs (e.g. building the CredSSP phase before a
/// protocol has been negotiated), which would only happen if the profile ordering were wrong.
pub(crate) fn build_phase(kind: PhaseKind, ctx: &ConnectionContext) -> Box<dyn Phase> {
    match kind {
        PhaseKind::ConnectionInitiation => {
            let mode = match ctx.profile_kind {
                ProfileKind::Standard => InitiationMode::Standard,
                ProfileKind::VmConnect => InitiationMode::VmConnect,
            };
            Box::new(ConnectionInitiationPhase::new(mode))
        }
        PhaseKind::SecurityUpgrade => Box::new(SecurityUpgradePhase),
        PhaseKind::Credssp => match ctx.profile_kind {
            ProfileKind::Standard => {
                let selected_protocol = ctx
                    .selected_protocol
                    .expect("selected protocol set before CredSSP phase");

                // NOTE: we assume the selected protocol is never the standard RDP security (RC4).
                if selected_protocol.intersects(nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX) {
                    debug!("Begin NLA using CredSSP");
                } else {
                    debug!("CredSSP is disabled, skipping NLA");
                }

                Box::new(CredsspPhase { forced_protocol: None })
            }
            // vmconnect runs CredSSP before X.224 negotiation, so no protocol has been selected
            // yet; the host expects plain HYBRID CredSSP regardless of `ctx.selected_protocol`.
            ProfileKind::VmConnect => {
                debug!("Begin NLA using CredSSP");
                Box::new(CredsspPhase {
                    forced_protocol: Some(VMCONNECT_CREDSSP_PROTOCOL),
                })
            }
        },
        PhaseKind::BasicSettings => Box::new(BasicSettingsPhase::new()),
        // ChannelConnection is entered only through a `Handoff` from BasicSettings, which carries
        // the already-built sequence, so the profile never has to build it from scratch.
        PhaseKind::ChannelConnection => unreachable!("ChannelConnection is handed off from BasicSettings"),
        PhaseKind::SecureSettings => Box::new(SecureSettingsPhase),
        PhaseKind::AutoDetect => Box::new(AutoDetectPhase {
            message_channel_id: ctx.message_channel_id,
        }),
        PhaseKind::Licensing => {
            let io_channel_id = ctx.io_channel_id.expect("io channel id set before licensing phase");
            Box::new(LicensingPhase {
                inner: new_license_exchange(ctx, io_channel_id),
            })
        }
        PhaseKind::Activation => Box::new(ActivationPhase {
            inner: ConnectionActivationSequence::new(
                ctx.config.clone(),
                ctx.io_channel_id.expect("io channel id set before activation phase"),
                ctx.user_channel_id
                    .expect("user channel id set before activation phase"),
            ),
        }),
    }
}

//== Connection Initiation ==//
// Exchange supported security protocols and a few other connection flags.

#[derive(Debug, Clone, Copy)]
enum ConnectionInitiationMicro {
    SendRequest,
    WaitConfirm { requested_protocol: nego::SecurityProtocol },
}

/// How Connection Initiation advertises and validates the security protocol.
#[derive(Debug, Clone, Copy)]
enum InitiationMode {
    /// Advertise from the config (`enable_tls`/`enable_credssp`); require the server's selection to
    /// intersect what we requested.
    Standard,
    /// Advertise the Hyper-V set; require the server to select exactly `HYBRID`.
    VmConnect,
}

#[derive(Debug)]
pub(crate) struct ConnectionInitiationPhase {
    mode: InitiationMode,
    micro: ConnectionInitiationMicro,
}

impl ConnectionInitiationPhase {
    fn new(mode: InitiationMode) -> Self {
        Self {
            mode,
            micro: ConnectionInitiationMicro::SendRequest,
        }
    }
}

impl Phase for ConnectionInitiationPhase {
    fn name(&self) -> &'static str {
        match self.micro {
            ConnectionInitiationMicro::SendRequest => "ConnectionInitiationSendRequest",
            ConnectionInitiationMicro::WaitConfirm { .. } => "ConnectionInitiationWaitResponse",
        }
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        match self.micro {
            ConnectionInitiationMicro::SendRequest => None,
            ConnectionInitiationMicro::WaitConfirm { .. } => Some(&ironrdp_pdu::X224_HINT),
        }
    }

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep> {
        match self.micro {
            ConnectionInitiationMicro::SendRequest => {
                debug!("Connection Initiation");

                let security_protocol = match self.mode {
                    InitiationMode::Standard => {
                        let mut security_protocol = nego::SecurityProtocol::empty();

                        if ctx.config.enable_tls {
                            security_protocol.insert(nego::SecurityProtocol::SSL);
                        }

                        if ctx.config.enable_credssp {
                            // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/902b090b-9cb3-4efc-92bf-ee13373371e3
                            // The spec is stating that `PROTOCOL_SSL` "SHOULD" also be set when using `PROTOCOL_HYBRID`.
                            // > PROTOCOL_HYBRID (0x00000002)
                            // > Credential Security Support Provider protocol (CredSSP) (section 5.4.5.2).
                            // > If this flag is set, then the PROTOCOL_SSL (0x00000001) flag SHOULD also be set
                            // > because Transport Layer Security (TLS) is a subset of CredSSP.
                            // However, crucially, it’s not strictly required (not "MUST").
                            // In fact, we purposefully choose to not set `PROTOCOL_SSL` unless `enable_winlogon` is `true`.
                            // This tells the server that we are not going to accept downgrading NLA to TLS security.
                            security_protocol
                                .insert(nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX);
                        }

                        if security_protocol.is_standard_rdp_security() {
                            return Err(reason_err!("Initiation", "standard RDP security is not supported",));
                        }

                        security_protocol
                    }
                    InitiationMode::VmConnect => HYPERV_SECURITY_PROTOCOL,
                };

                let connection_request = nego::ConnectionRequest {
                    nego_data: ctx.config.request_data.clone().or_else(|| {
                        ctx.config
                            .credentials
                            .username()
                            .map(|username| nego::NegoRequestData::cookie(username.to_owned()))
                    }),
                    flags: nego::RequestFlags::empty(),
                    protocol: security_protocol,
                };

                debug!(message = ?connection_request, "Send");

                let written =
                    ironrdp_core::encode_buf(&X224(connection_request), output).map_err(ConnectorError::encode)?;

                self.micro = ConnectionInitiationMicro::WaitConfirm {
                    requested_protocol: security_protocol,
                };

                Ok(PhaseStep::Stay(Written::from_size(written)?))
            }
            ConnectionInitiationMicro::WaitConfirm { requested_protocol } => {
                let connection_confirm = decode::<X224<nego::ConnectionConfirm>>(input)
                    .map_err(ConnectorError::decode)
                    .map(|p| p.0)?;

                debug!(message = ?connection_confirm, "Received");

                let (flags, selected_protocol) = match connection_confirm {
                    nego::ConnectionConfirm::Response { flags, protocol } => (flags, protocol),
                    nego::ConnectionConfirm::Failure { code } => {
                        error!(?code, "Received connection failure code");
                        return Err(ConnectorError::new(
                            "negotiation failure",
                            ConnectorErrorKind::Negotiation(NegotiationFailure::from(code)),
                        ));
                    }
                };

                info!(?selected_protocol, ?flags, "Server confirmed connection");

                match self.mode {
                    InitiationMode::Standard => {
                        if !selected_protocol.intersects(requested_protocol) {
                            return Err(reason_err!(
                                "Initiation",
                                "client advertised {requested_protocol}, but server selected {selected_protocol}",
                            ));
                        }

                        ctx.selected_protocol = Some(selected_protocol);
                    }
                    InitiationMode::VmConnect => {
                        // Direct Approach ran plain HYBRID CredSSP before this exchange, so the host
                        // must select exactly HYBRID here (MS-RDPBCGR 5.4.2.2). Anything else — SSL, or
                        // HYBRID_EX which would imply an Early User Authorization Result we never
                        // negotiated — would be echoed into Client Core Data as a protocol we did not
                        // actually perform.
                        if selected_protocol != VMCONNECT_CREDSSP_PROTOCOL {
                            return Err(reason_err!(
                                "Initiation",
                                "vmconnect requires the server to select {VMCONNECT_CREDSSP_PROTOCOL}, but it selected {selected_protocol}",
                            ));
                        }

                        ctx.selected_protocol = Some(VMCONNECT_CREDSSP_PROTOCOL);
                    }
                }

                Ok(PhaseStep::Advance(Written::Nothing))
            }
        }
    }
}

//== Upgrade to Enhanced RDP Security ==//
// NOTE: we assume the selected protocol is never the standard RDP security (RC4).
// User code should perform the appropriate upgrade (TLS handshake, etc) while this effect is pending.

#[derive(Debug)]
pub(crate) struct SecurityUpgradePhase;

impl Phase for SecurityUpgradePhase {
    fn name(&self) -> &'static str {
        "EnhancedSecurityUpgrade"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        None
    }

    fn step(
        &mut self,
        _ctx: &mut ConnectionContext,
        _input: &[u8],
        _output: &mut WriteBuf,
    ) -> ConnectorResult<PhaseStep> {
        Ok(PhaseStep::Advance(Written::Nothing))
    }

    fn effect(&self, _ctx: &ConnectionContext) -> Effect {
        Effect::SecurityUpgrade
    }
}

//== CredSSP ==//

#[derive(Debug)]
pub(crate) struct CredsspPhase {
    /// `None` for the standard profile: the effect and CredSSP protocol derive from the negotiated
    /// `ctx.selected_protocol`. `Some(p)` for vmconnect, where CredSSP runs before X.224
    /// negotiation, so the effect is always CredSSP and the protocol is the forced `p`.
    forced_protocol: Option<nego::SecurityProtocol>,
}

impl Phase for CredsspPhase {
    fn name(&self) -> &'static str {
        "Credssp"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        None
    }

    fn step(
        &mut self,
        _ctx: &mut ConnectionContext,
        _input: &[u8],
        _output: &mut WriteBuf,
    ) -> ConnectorResult<PhaseStep> {
        Ok(PhaseStep::Advance(Written::Nothing))
    }

    fn effect(&self, ctx: &ConnectionContext) -> Effect {
        match self.forced_protocol {
            Some(_) => Effect::Credssp,
            None => {
                if ctx
                    .selected_protocol
                    .is_some_and(|p| p.intersects(nego::SecurityProtocol::HYBRID | nego::SecurityProtocol::HYBRID_EX))
                {
                    Effect::Credssp
                } else {
                    Effect::None
                }
            }
        }
    }

    fn credssp_protocol(&self, ctx: &ConnectionContext) -> Option<nego::SecurityProtocol> {
        self.forced_protocol.or(ctx.selected_protocol)
    }
}

//== Basic Settings Exchange ==//
// Exchange basic settings including Core Data, Security Data and Network Data.

#[derive(Debug, Default)]
enum BasicSettingsMicro {
    #[default]
    Consumed,
    SendInitial,
    WaitResponse {
        connect_initial: Box<mcs::ConnectInitial>,
    },
}

#[derive(Debug)]
pub(crate) struct BasicSettingsPhase {
    micro: BasicSettingsMicro,
}

impl BasicSettingsPhase {
    fn new() -> Self {
        Self {
            micro: BasicSettingsMicro::SendInitial,
        }
    }
}

impl Phase for BasicSettingsPhase {
    fn name(&self) -> &'static str {
        match self.micro {
            BasicSettingsMicro::Consumed => "Consumed",
            BasicSettingsMicro::SendInitial => "BasicSettingsExchangeSendInitial",
            BasicSettingsMicro::WaitResponse { .. } => "BasicSettingsExchangeWaitResponse",
        }
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        match self.micro {
            BasicSettingsMicro::Consumed | BasicSettingsMicro::SendInitial => None,
            BasicSettingsMicro::WaitResponse { .. } => Some(&ironrdp_pdu::X224_HINT),
        }
    }

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep> {
        match mem::take(&mut self.micro) {
            BasicSettingsMicro::Consumed => Err(general_err!("basic settings state is consumed (this is a bug)")),
            BasicSettingsMicro::SendInitial => {
                debug!("Basic Settings Exchange");

                let selected_protocol = ctx
                    .selected_protocol
                    .expect("selected protocol set before basic settings");

                let client_gcc_blocks =
                    create_gcc_blocks(&ctx.config, selected_protocol, ctx.static_channels.values())?;

                let connect_initial =
                    mcs::ConnectInitial::with_gcc_blocks(client_gcc_blocks).map_err(ConnectorError::decode)?;

                debug!(message = ?connect_initial, "Send");

                let written = encode_x224_packet(&connect_initial, output)?;

                self.micro = BasicSettingsMicro::WaitResponse {
                    connect_initial: Box::new(connect_initial),
                };

                Ok(PhaseStep::Stay(Written::from_size(written)?))
            }
            BasicSettingsMicro::WaitResponse { connect_initial } => {
                let x224_payload = decode::<X224<crate::x224::X224Data<'_>>>(input)
                    .map_err(ConnectorError::decode)
                    .map(|p| p.0)?;
                let connect_response =
                    decode::<mcs::ConnectResponse>(x224_payload.data.as_ref()).map_err(ConnectorError::decode)?;

                debug!(message = ?connect_response, "Received");

                let client_gcc_blocks = connect_initial.conference_create_request.gcc_blocks();

                let server_gcc_blocks = connect_response.conference_create_response.into_gcc_blocks();

                if client_gcc_blocks.security == gcc::ClientSecurityData::no_security()
                    && server_gcc_blocks.security != gcc::ServerSecurityData::no_security()
                {
                    return Err(general_err!("can't satisfy server security settings"));
                }

                ctx.message_channel_id = server_gcc_blocks
                    .message_channel
                    .as_ref()
                    .map(|data| data.mcs_message_channel_id);

                if server_gcc_blocks.multi_transport_channel.is_some() {
                    warn!("Unexpected MultiTransportChannelData GCC block (not supported)");
                }

                let static_channel_ids = server_gcc_blocks.network.channel_ids;
                let io_channel_id = server_gcc_blocks.network.io_channel;

                debug!(?static_channel_ids, io_channel_id);

                let zipped: Vec<_> = ctx
                    .static_channels
                    .type_ids()
                    .zip(static_channel_ids.iter().copied())
                    .collect();

                zipped.into_iter().for_each(|(channel, channel_id)| {
                    ctx.static_channels.attach_channel_id(channel, channel_id);
                });

                let skip_channel_join = server_gcc_blocks
                    .core
                    .optional_data
                    .early_capability_flags
                    .is_some_and(|c| c.contains(gcc::ServerEarlyCapabilityFlags::SKIP_CHANNELJOIN_SUPPORTED));

                ctx.io_channel_id = Some(io_channel_id);

                let channel_connection = if skip_channel_join {
                    ChannelConnectionSequence::skip_channel_join()
                } else {
                    let mut join_channel_ids = static_channel_ids;
                    join_channel_ids.extend(ctx.message_channel_id);
                    ChannelConnectionSequence::new(io_channel_id, join_channel_ids)
                };

                Ok(PhaseStep::Handoff(
                    Written::Nothing,
                    Box::new(ChannelConnectionPhase {
                        inner: channel_connection,
                    }),
                ))
            }
        }
    }
}

//== Channel Connection ==//
// Connect every individual channel.

#[derive(Debug)]
pub(crate) struct ChannelConnectionPhase {
    inner: ChannelConnectionSequence,
}

impl Phase for ChannelConnectionPhase {
    fn name(&self) -> &'static str {
        "ChannelConnection"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        self.inner.next_pdu_hint()
    }

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep> {
        debug!("Channel Connection");

        let written = self.inner.step(input, output)?;

        if let ChannelConnectionState::AllJoined { user_channel_id } = &self.inner.state {
            debug_assert!(self.inner.state.is_terminal());
            ctx.user_channel_id = Some(*user_channel_id);
            Ok(PhaseStep::Advance(written))
        } else {
            Ok(PhaseStep::Stay(written))
        }
    }
}

//== Secure Settings Exchange ==//
// Send Client Info PDU (information about supported types of compression, username, password, etc).

#[derive(Debug)]
pub(crate) struct SecureSettingsPhase;

impl Phase for SecureSettingsPhase {
    fn name(&self) -> &'static str {
        "SecureSettingsExchange"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        None
    }

    fn step(
        &mut self,
        ctx: &mut ConnectionContext,
        _input: &[u8],
        output: &mut WriteBuf,
    ) -> ConnectorResult<PhaseStep> {
        debug!("Secure Settings Exchange");

        let io_channel_id = ctx.io_channel_id.expect("io channel id set before secure settings");
        let user_channel_id = ctx.user_channel_id.expect("user channel id set before secure settings");

        let client_info = create_client_info_pdu(&ctx.config, &ctx.client_addr);

        debug!(message = ?client_info, "Send");

        let written = encode_send_data_request(user_channel_id, io_channel_id, &client_info, output)?;

        Ok(PhaseStep::Advance(Written::from_size(written)?))
    }
}

//== Optional Connect-Time Auto-Detection ==//

#[derive(Debug)]
pub(crate) struct AutoDetectPhase {
    message_channel_id: Option<u16>,
}

impl Phase for AutoDetectPhase {
    fn name(&self) -> &'static str {
        "ConnectTimeAutoDetection"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        // Wait for input only when a message channel was negotiated, so we can receive
        // connect-time auto-detect requests there. With a message channel the server always sends a
        // PDU next in this phase (a connect-time Auto-Detect Request on the message channel, or the
        // first licensing PDU on the I/O channel), so waiting here cannot stall. Without one, this
        // phase reads nothing and transitions straight to licensing.
        if self.message_channel_id.is_some() {
            Some(&ironrdp_pdu::X224_HINT)
        } else {
            None
        }
    }

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep> {
        let io_channel_id = ctx.io_channel_id.expect("io channel id set before auto-detect");
        let user_channel_id = ctx.user_channel_id.expect("user channel id set before auto-detect");

        // The server may run Optional Connect-Time Auto-Detection on the message channel before
        // licensing ([MS-RDPBCGR] 1.3.8). When a message channel was negotiated we wait for a PDU
        // here and demux by MCS channel: a PDU on the message channel is never a licensing PDU, so
        // it must not be handed to the licensing sequence. An auto-detect request is answered and we
        // keep listening; any other message-channel PDU is not ours to act on in this phase and is
        // ignored. The first PDU that is not on the message channel (the licensing PDU on the I/O
        // channel) ends the phase. Without a message channel nothing is read and we go straight to
        // licensing, as before.
        let message_channel_pdu = self.message_channel_id.and_then(|message_channel_id| {
            let mcs = decode::<X224<mcs::McsMessage<'_>>>(input).ok()?;
            match mcs.0 {
                mcs::McsMessage::SendDataIndication(data) if data.channel_id == message_channel_id => {
                    Some((message_channel_id, data))
                }
                _ => None,
            }
        });

        if let Some((message_channel_id, data)) = message_channel_pdu {
            if let Ok(autodetect) = decode::<rdp::autodetect::AutoDetectReqPdu>(&data.user_data) {
                let written = respond_to_connect_time_autodetect(
                    autodetect.request,
                    message_channel_id,
                    user_channel_id,
                    output,
                )?;
                Ok(PhaseStep::Stay(written))
            } else {
                // A message-channel PDU we do not handle in this phase (per the canonical sequence
                // multitransport bootstrap is Phase 8 and heartbeat is post-connection, both after
                // licensing). Ignore it and keep listening rather than decoding it as a licensing PDU.
                Ok(PhaseStep::Stay(Written::Nothing))
            }
        } else if self.message_channel_id.is_some() {
            // A PDU was read (message channel present) and it is the first licensing PDU; start the
            // licensing sequence with it now, so the terminal-state transition lives in one place.
            let license_exchange = new_license_exchange(ctx, io_channel_id);
            start_licensing(license_exchange, ctx, input, output)
        } else {
            // Nothing was read; the licensing sequence runs from its first step when the next PDU
            // arrives. The profile builds a fresh licensing phase.
            Ok(PhaseStep::Advance(Written::Nothing))
        }
    }
}

//== Licensing ==//
// Server is sending information regarding licensing.
// Typically useful when support for more than two simultaneous connections is required (terminal server).

#[derive(Debug)]
pub(crate) struct LicensingPhase {
    inner: LicenseExchangeSequence,
}

impl Phase for LicensingPhase {
    fn name(&self) -> &'static str {
        "LicensingExchange"
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        self.inner.next_pdu_hint()
    }

    fn step(
        &mut self,
        _ctx: &mut ConnectionContext,
        input: &[u8],
        output: &mut WriteBuf,
    ) -> ConnectorResult<PhaseStep> {
        debug!("Licensing Exchange");

        let written = self.inner.step(input, output)?;

        if self.inner.state.is_terminal() {
            Ok(PhaseStep::Advance(written))
        } else {
            Ok(PhaseStep::Stay(written))
        }
    }
}

//== Capabilities Exchange + Connection Finalization ==//
// The old MultitransportBootstrapping no-op state is folded away here: when licensing terminates,
// the next phase is Activation directly, and building the sequence is Activation's entry.

#[derive(Debug)]
pub(crate) struct ActivationPhase {
    inner: ConnectionActivationSequence,
}

impl Phase for ActivationPhase {
    fn name(&self) -> &'static str {
        self.inner.state().name()
    }

    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        self.inner.next_pdu_hint()
    }

    fn step(&mut self, ctx: &mut ConnectionContext, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<PhaseStep> {
        let written = self.inner.step(input, output)?;

        match self.inner.connection_activation_state() {
            // The inner sequence stays in CapabilitiesExchange when it receives a Server Deactivate
            // All PDU before the Server Demand Active PDU (sent by e.g. Windows Server and
            // gnome-remote-desktop); the transition into ConnectionFinalization and every
            // intermediate finalization step likewise wait for the next input.
            ConnectionActivationState::CapabilitiesExchange
            | ConnectionActivationState::ConnectionFinalization { .. } => Ok(PhaseStep::Stay(written)),
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
            } => {
                ctx.result = Some(ConnectionResult {
                    io_channel_id: self.inner.io_channel_id(),
                    user_channel_id: self.inner.user_channel_id(),
                    message_channel_id: ctx.message_channel_id,
                    share_id,
                    static_channels: mem::take(&mut ctx.static_channels),
                    desktop_size,
                    enable_server_pointer,
                    pointer_software_rendering,
                    activation_factory: ConnectionActivationFactory::new(
                        ctx.config.clone(),
                        self.inner.io_channel_id(),
                        self.inner.user_channel_id(),
                    ),
                    compression_type: ctx.config.compression_type,
                });

                Ok(PhaseStep::Advance(written))
            }
            ConnectionActivationState::Consumed => Err(general_err!("invalid state (this is a bug)")),
        }
    }
}

fn new_license_exchange(ctx: &ConnectionContext, io_channel_id: u16) -> LicenseExchangeSequence {
    LicenseExchangeSequence::new(
        io_channel_id,
        ctx.config.credentials.username().unwrap_or("").to_owned(),
        ctx.config.domain.clone(),
        ctx.config.hardware_id.unwrap_or_default(),
        ctx.config
            .license_cache
            .clone()
            .unwrap_or_else(|| Arc::new(NoopLicenseCache)),
    )
}

/// Steps a freshly built licensing sequence with the just-read licensing PDU, then hands over the
/// right successor: the licensing phase if it is still running, or the activation phase if the
/// single-step licensing already completed (folding away the old MultitransportBootstrapping).
fn start_licensing(
    mut license_exchange: LicenseExchangeSequence,
    ctx: &ConnectionContext,
    input: &[u8],
    output: &mut WriteBuf,
) -> ConnectorResult<PhaseStep> {
    let written = license_exchange.step(input, output)?;

    if license_exchange.state.is_terminal() {
        Ok(PhaseStep::Handoff(written, build_phase(PhaseKind::Activation, ctx)))
    } else {
        Ok(PhaseStep::Handoff(
            written,
            Box::new(LicensingPhase {
                inner: license_exchange,
            }),
        ))
    }
}

fn respond_to_connect_time_autodetect(
    request: rdp::autodetect::AutoDetectRequest,
    message_channel_id: u16,
    user_channel_id: u16,
    output: &mut WriteBuf,
) -> ConnectorResult<Written> {
    use ironrdp_pdu::rdp::autodetect::{AutoDetectRequest, AutoDetectResponse, AutoDetectRspPdu};

    match request {
        AutoDetectRequest::RttRequest { sequence_number, .. } => {
            let response = AutoDetectRspPdu::new(AutoDetectResponse::RttResponse { sequence_number });
            let written = encode_send_data_request(user_channel_id, message_channel_id, &response, output)?;
            Written::from_size(written)
        }
        // Only RTT is answered at connect time. A connect-time Bandwidth Measure
        // Stop ([MS-RDPBCGR] 2.2.14.1.4) is defined to warrant a Bandwidth Measure
        // Results reply, and the Network Characteristics Result is informational.
        // We deliberately send neither: connect-time auto-detect is informational
        // and the server proceeds to licensing whether or not it receives them, so
        // skipping them does not stall the sequence. Full connect-time bandwidth
        // measurement (replying to Bandwidth Measure Stop with Bandwidth Measure
        // Results) is left for a follow-up.
        _ => Ok(Written::Nothing),
    }
}

#[expect(single_use_lifetimes)] // anonymous lifetimes in `impl Trait` are unstable
fn create_gcc_blocks<'a>(
    config: &Config,
    selected_protocol: nego::SecurityProtocol,
    static_channels: impl Iterator<Item = &'a StaticVirtualChannel>,
) -> ConnectorResult<gcc::ClientGccBlocks> {
    use ironrdp_pdu::gcc::{
        ClientCoreData, ClientCoreOptionalData, ClientEarlyCapabilityFlags, ClientGccBlocks, ClientNetworkData,
        ClientSecurityData, ColorDepth, ConnectionType, EncryptionMethod, HighColorDepth, MonitorOrientation,
        RdpVersion, SecureAccessSequence, SupportedColorDepths,
    };

    let max_color_depth = config.bitmap.as_ref().map(|bitmap| bitmap.color_depth).unwrap_or(32);

    // Derive the preferred depth indicator. 32bpp has no highColorDepth value; it is
    // expressed via WANT_32_BPP_SESSION in earlyCapabilityFlags instead.
    let high_color_depth = match max_color_depth {
        15 => HighColorDepth::Rgb555Bpp16,
        16 => HighColorDepth::Rgb565Bpp16,
        24 | 32 => HighColorDepth::Bpp24,
        _ => {
            return Err(reason_err!(
                "create gcc blocks",
                "unsupported color depth: {max_color_depth}"
            ));
        }
    };

    // Advertise all colour depth capabilities unconditionally. The preferred depth is
    // expressed via highColorDepth and WANT_32_BPP_SESSION, not by restricting this
    // bitmask. This lets servers negotiate down without resetting the connection.
    let supported_color_depths = SupportedColorDepths::BPP32
        | SupportedColorDepths::BPP24
        | SupportedColorDepths::BPP16
        | SupportedColorDepths::BPP15;

    let channels = static_channels
        .map(ironrdp_svc::make_channel_definition)
        .collect::<Vec<_>>();

    Ok(ClientGccBlocks {
        core: ClientCoreData {
            version: RdpVersion::V5_PLUS,
            desktop_width: config.desktop_size.width,
            desktop_height: config.desktop_size.height,
            color_depth: ColorDepth::Bpp8, // ignored because we use the optional core data below
            sec_access_sequence: SecureAccessSequence::Del,
            keyboard_layout: config.keyboard_layout,
            client_build: config.client_build,
            client_name: config.client_name.clone(),
            keyboard_type: config.keyboard_type,
            keyboard_subtype: config.keyboard_subtype,
            keyboard_functional_keys_count: config.keyboard_functional_keys_count,
            ime_file_name: config.ime_file_name.clone(),
            optional_data: ClientCoreOptionalData {
                post_beta2_color_depth: Some(ColorDepth::Bpp8), // ignored because we set high_color_depth
                client_product_id: Some(1),
                serial_number: Some(0),
                high_color_depth: Some(high_color_depth),
                supported_color_depths: Some(supported_color_depths),
                early_capability_flags: {
                    let mut early_capability_flags = ClientEarlyCapabilityFlags::VALID_CONNECTION_TYPE
                        | ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU
                        | ClientEarlyCapabilityFlags::STRONG_ASYMMETRIC_KEYS
                        | ClientEarlyCapabilityFlags::SUPPORT_NET_CHAR_AUTODETECT
                        | ClientEarlyCapabilityFlags::SUPPORT_SKIP_CHANNELJOIN;

                    // TODO(#136): support for ClientEarlyCapabilityFlags::SUPPORT_STATUS_INFO_PDU

                    if max_color_depth == 32 {
                        early_capability_flags |= ClientEarlyCapabilityFlags::WANT_32_BPP_SESSION;
                    }

                    Some(early_capability_flags)
                },
                dig_product_id: Some(config.dig_product_id.clone()),
                connection_type: Some(ConnectionType::Lan),
                server_selected_protocol: Some(selected_protocol),
                desktop_physical_width: Some(0),  // 0 per FreeRDP
                desktop_physical_height: Some(0), // 0 per FreeRDP
                desktop_orientation: if config.desktop_size.width > config.desktop_size.height {
                    Some(MonitorOrientation::Landscape.as_u16())
                } else {
                    Some(MonitorOrientation::Portrait.as_u16())
                },
                desktop_scale_factor: Some(config.desktop_scale_factor),
                device_scale_factor: if config.desktop_scale_factor >= 100 && config.desktop_scale_factor <= 500 {
                    Some(100)
                } else {
                    Some(0)
                },
            },
        },
        security: ClientSecurityData {
            encryption_methods: EncryptionMethod::empty(),
            ext_encryption_methods: 0,
        },
        network: if channels.is_empty() {
            None
        } else {
            Some(ClientNetworkData { channels })
        },
        // TODO(#139): support for Some(ClientClusterData { flags: RedirectionFlags::REDIRECTION_SUPPORTED, redirection_version: RedirectionVersion::V4, redirected_session_id: 0, }),
        cluster: None,
        monitor: None,
        // Request the MCS message channel, which carries network auto-detect
        // ([MS-RDPBCGR] 2.2.14) and the multitransport / heartbeat PDUs. The
        // server assigns its ID in Server Message Channel Data.
        message_channel: Some(gcc::ClientMessageChannelData),
        multi_transport_channel: config
            .multitransport_flags
            .map(|flags| gcc::MultiTransportChannelData { flags }),
        monitor_extended: None,
    })
}

fn create_client_info_pdu(config: &Config, client_addr: &SocketAddr) -> rdp::ClientInfoPdu {
    use ironrdp_pdu::rdp::ClientInfoPdu;
    use ironrdp_pdu::rdp::client_info::{
        AddressFamily, ClientInfo, ClientInfoFlags, CompressionType, Credentials, ExtendedClientInfo,
        ExtendedClientOptionalInfo,
    };
    use ironrdp_pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};

    let security_header = BasicSecurityHeader {
        flags: BasicSecurityHeaderFlags::INFO_PKT,
    };

    // Default flags for all sessions
    let mut flags = ClientInfoFlags::MOUSE
        | ClientInfoFlags::MOUSE_HAS_WHEEL
        | ClientInfoFlags::UNICODE
        | ClientInfoFlags::DISABLE_CTRL_ALT_DEL
        | ClientInfoFlags::LOGON_NOTIFY
        | ClientInfoFlags::LOGON_ERRORS
        | ClientInfoFlags::VIDEO_DISABLE
        | ClientInfoFlags::ENABLE_WINDOWS_KEY
        | ClientInfoFlags::MAXIMIZE_SHELL;

    if config.autologon {
        flags |= ClientInfoFlags::AUTOLOGON;
    }

    if let crate::Credentials::SmartCard { .. } = &config.credentials {
        flags |= ClientInfoFlags::PASSWORD_IS_SC_PIN;
    }

    if !config.enable_audio_playback {
        flags |= ClientInfoFlags::NO_AUDIO_PLAYBACK;
    }

    // Advertise bulk compression support if configured
    let compression_type = if let Some(ct) = config.compression_type {
        flags |= ClientInfoFlags::COMPRESSION;
        info!(compression_type = ?ct, "Advertising bulk compression in Client Info PDU");
        ct
    } else {
        CompressionType::K8 // ignored if ClientInfoFlags::COMPRESSION is not set
    };

    let client_info = ClientInfo {
        credentials: Credentials {
            username: config.credentials.username().unwrap_or("").to_owned(),
            password: config.credentials.secret().to_owned(),
            domain: config.domain.clone(),
        },
        code_page: 0, // ignored if the keyboardLayout field of the Client Core Data is set to zero
        flags,
        compression_type,
        alternate_shell: config.alternate_shell.clone(),
        work_dir: config.work_dir.clone(),
        extra_info: ExtendedClientInfo {
            address_family: match client_addr {
                SocketAddr::V4(_) => AddressFamily::INET,
                SocketAddr::V6(_) => AddressFamily::INET_6,
            },
            address: client_addr.ip().to_string(),
            dir: config.client_dir.clone(),
            optional_data: ExtendedClientOptionalInfo::builder()
                .timezone(config.timezone_info.clone())
                .session_id(0)
                .performance_flags(config.performance_flags)
                .build(),
        },
    };

    ClientInfoPdu {
        security_header,
        client_info,
    }
}
