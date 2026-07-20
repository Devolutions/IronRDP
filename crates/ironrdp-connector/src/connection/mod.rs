mod phase;

use core::net::SocketAddr;
use std::borrow::Cow;

use ironrdp_core::{Encode, WriteBuf, encode_vec};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{PduHint, mcs, nego, rdp};
use ironrdp_svc::{StaticChannelSet, SvcClientProcessor};

use self::phase::{ConnectionContext, Phase, PhaseKind, PhaseStep, ProfileKind, build_phase};
use crate::connection_activation::ConnectionActivationFactory;
use crate::{
    Config, ConnectorError, ConnectorErrorExt as _, ConnectorResult, Credentials, DesktopSize, Effect, Sequence, State,
    Written, general_err,
};

#[derive(Debug)]
pub struct ConnectionResult {
    pub io_channel_id: u16,
    pub user_channel_id: u16,
    /// MCS channel ID of the message channel, when one was negotiated.
    pub message_channel_id: Option<u16>,
    pub share_id: u32,
    pub static_channels: StaticChannelSet,
    pub desktop_size: DesktopSize,
    pub enable_server_pointer: bool,
    pub pointer_software_rendering: bool,
    /// Factory for producing connection activation sequences.
    ///
    /// Used to drive the [Deactivation-Reactivation Sequence] when a Server Deactivate All PDU is
    /// received: produce a fresh sequence, drive it to completion, then drop it.
    ///
    /// [Deactivation-Reactivation Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
    pub activation_factory: ConnectionActivationFactory,
    /// The bulk compression type that was negotiated, if any.
    pub compression_type: Option<rdp::client_info::CompressionType>,
}

/// The standard RDP connection ordering.
///
/// Connection ordering is data: the connector walks this list of phases. `vmconnect` (Stage C) will
/// be a different ordering of the same phases.
const STANDARD_PROFILE: [PhaseKind; 9] = [
    PhaseKind::ConnectionInitiation,
    PhaseKind::SecurityUpgrade,
    PhaseKind::Credssp,
    PhaseKind::BasicSettings,
    PhaseKind::ChannelConnection,
    PhaseKind::SecureSettings,
    PhaseKind::AutoDetect,
    PhaseKind::Licensing,
    PhaseKind::Activation,
];

/// The `vmconnect` (Hyper-V) connection ordering.
///
/// Same phases as [`STANDARD_PROFILE`], but the security upgrade and CredSSP run first (the driver
/// sends the preconnection blob carrying the VM ID before the handshake), and X.224 negotiation
/// happens afterwards over the secured transport.
const VMCONNECT_PROFILE: [PhaseKind; 9] = [
    PhaseKind::SecurityUpgrade,
    PhaseKind::Credssp,
    PhaseKind::ConnectionInitiation,
    PhaseKind::BasicSettings,
    PhaseKind::ChannelConnection,
    PhaseKind::SecureSettings,
    PhaseKind::AutoDetect,
    PhaseKind::Licensing,
    PhaseKind::Activation,
];

/// The `&dyn State` a [`ClientConnector`] reports for tracing / FFI.
///
/// It is a flat snapshot of the current phase's name and terminal-ness so we don't have to make
/// every phase a `State`.
#[derive(Debug)]
struct ConnectorState {
    name: &'static str,
    terminal: bool,
}

impl State for ConnectorState {
    fn name(&self) -> &'static str {
        self.name
    }

    fn is_terminal(&self) -> bool {
        self.terminal
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[derive(Debug)]
pub struct ClientConnector {
    ctx: ConnectionContext,
    profile: Vec<PhaseKind>,
    cursor: usize,
    current: Box<dyn Phase>,
    connected: bool,
    connector_state: ConnectorState,
}

impl ClientConnector {
    pub fn new(config: Config, client_addr: SocketAddr) -> Self {
        let ctx = ConnectionContext {
            config,
            client_addr,
            static_channels: StaticChannelSet::new(),
            selected_protocol: None,
            message_channel_id: None,
            io_channel_id: None,
            user_channel_id: None,
            result: None,
            profile_kind: ProfileKind::Standard,
        };

        let profile = STANDARD_PROFILE.to_vec();
        let current = build_phase(PhaseKind::ConnectionInitiation, &ctx);

        let mut connector = Self {
            ctx,
            profile,
            cursor: 0,
            current,
            connected: false,
            connector_state: ConnectorState {
                name: "Consumed",
                terminal: false,
            },
        };
        connector.sync_state();
        connector
    }

    /// Builds a connector for a Hyper-V `vmconnect` session.
    ///
    /// The connector walks [`VMCONNECT_PROFILE`]: it starts parked at the enhanced security upgrade,
    /// runs CredSSP with forced HYBRID semantics, and only then performs X.224 negotiation over the
    /// secured transport. The caller (driver) is responsible for delivering the preconnection blob
    /// carrying the VM ID before the handshake — directly via `send_pcb`, or through the RDCleanPath
    /// request's pcb field.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured credentials are not username/password: `vmconnect` runs
    /// NTLM CredSSP against the host and has no other credential path.
    pub fn new_vmconnect(config: Config, client_addr: SocketAddr) -> ConnectorResult<Self> {
        if !matches!(config.credentials, Credentials::UsernamePassword { .. }) {
            return Err(general_err!("vmconnect requires username/password credentials"));
        }

        let ctx = ConnectionContext {
            config,
            client_addr,
            static_channels: StaticChannelSet::new(),
            selected_protocol: None,
            message_channel_id: None,
            io_channel_id: None,
            user_channel_id: None,
            result: None,
            profile_kind: ProfileKind::VmConnect,
        };

        let profile = VMCONNECT_PROFILE.to_vec();
        let current = build_phase(PhaseKind::SecurityUpgrade, &ctx);

        let mut connector = Self {
            ctx,
            profile,
            cursor: 0,
            current,
            connected: false,
            connector_state: ConnectorState {
                name: "Consumed",
                terminal: false,
            },
        };
        connector.sync_state();
        Ok(connector)
    }

    #[must_use]
    pub fn with_static_channel<T>(mut self, channel: T) -> Self
    where
        T: SvcClientProcessor + 'static,
    {
        self.ctx.static_channels.insert(channel);
        self
    }

    pub fn attach_static_channel<T>(&mut self, channel: T)
    where
        T: SvcClientProcessor + 'static,
    {
        self.ctx.static_channels.insert(channel);
    }

    pub fn get_static_channel_processor<T>(&mut self) -> Option<&T>
    where
        T: SvcClientProcessor + 'static,
    {
        self.ctx
            .static_channels
            .get_by_type::<T>()
            .and_then(|channel| channel.channel_processor_downcast_ref())
    }

    pub fn get_static_channel_processor_mut<T>(&mut self) -> Option<&mut T>
    where
        T: SvcClientProcessor + 'static,
    {
        self.ctx
            .static_channels
            .get_by_type_mut::<T>()
            .and_then(|channel| channel.channel_processor_downcast_mut())
    }

    /// The out-of-band step the driver must perform before the sequence can proceed, if any.
    pub fn pending_effect(&self) -> Effect {
        self.current.effect(&self.ctx)
    }

    /// Whether the connection sequence has reached its terminal state.
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Takes the [`ConnectionResult`] out once [`is_connected`](Self::is_connected) is true.
    pub fn take_result(&mut self) -> Option<ConnectionResult> {
        self.ctx.result.take()
    }

    /// Builds a connector parked at the connect-time auto-detection phase, for tests.
    #[doc(hidden)]
    pub fn __seed_autodetect(
        config: Config,
        client_addr: SocketAddr,
        io_channel_id: u16,
        user_channel_id: u16,
        message_channel_id: Option<u16>,
    ) -> Self {
        Self::seed_at(
            PhaseKind::AutoDetect,
            ConnectionContext {
                config,
                client_addr,
                static_channels: StaticChannelSet::new(),
                selected_protocol: None,
                message_channel_id,
                io_channel_id: Some(io_channel_id),
                user_channel_id: Some(user_channel_id),
                result: None,
                profile_kind: ProfileKind::Standard,
            },
        )
    }

    /// Builds a connector parked at the capabilities-exchange (activation) phase, for tests.
    #[doc(hidden)]
    pub fn __seed_capabilities(
        config: Config,
        client_addr: SocketAddr,
        io_channel_id: u16,
        user_channel_id: u16,
    ) -> Self {
        Self::seed_at(
            PhaseKind::Activation,
            ConnectionContext {
                config,
                client_addr,
                static_channels: StaticChannelSet::new(),
                selected_protocol: None,
                message_channel_id: None,
                io_channel_id: Some(io_channel_id),
                user_channel_id: Some(user_channel_id),
                result: None,
                profile_kind: ProfileKind::Standard,
            },
        )
    }

    fn seed_at(kind: PhaseKind, ctx: ConnectionContext) -> Self {
        let profile = STANDARD_PROFILE.to_vec();
        let cursor = profile
            .iter()
            .position(|k| core::mem::discriminant(k) == core::mem::discriminant(&kind))
            .expect("seed phase in profile");
        let current = build_phase(kind, &ctx);

        let mut connector = Self {
            ctx,
            profile,
            cursor,
            current,
            connected: false,
            connector_state: ConnectorState {
                name: "Consumed",
                terminal: false,
            },
        };
        connector.sync_state();
        connector
    }

    fn sync_state(&mut self) {
        self.connector_state = if self.connected {
            ConnectorState {
                name: "Connected",
                terminal: true,
            }
        } else {
            ConnectorState {
                name: self.current.name(),
                terminal: false,
            }
        };
    }

    fn advance(&mut self) -> ConnectorResult<()> {
        // Activation is the only phase that produces a result; once it has, the pipeline is done
        // regardless of where the cursor sits (a mid-PDU licensing start can leave it behind).
        if self.ctx.result.is_some() {
            self.connected = true;
            return Ok(());
        }

        self.cursor += 1;
        let kind = *self
            .profile
            .get(self.cursor)
            .ok_or_else(|| general_err!("phase pipeline exhausted (this is a bug)"))?;
        self.current = build_phase(kind, &self.ctx);
        Ok(())
    }

    // The security phases (TLS upgrade, CredSSP) of the connection sequence are driven externally
    // by the async/blocking drivers; these methods are how a driver inspects and advances them.

    pub fn should_perform_security_upgrade(&self) -> bool {
        self.current.effect(&self.ctx) == Effect::SecurityUpgrade
    }

    /// # Panics
    ///
    /// Panics if the connector is not waiting for the enhanced security upgrade.
    pub fn mark_security_upgrade_as_done(&mut self) {
        assert!(self.should_perform_security_upgrade());
        self.step(&[], &mut WriteBuf::new()).expect("transition to next state");
        debug_assert!(!self.should_perform_security_upgrade());
    }

    pub fn should_perform_credssp(&self) -> bool {
        self.current.effect(&self.ctx) == Effect::Credssp
    }

    /// The security protocol whose CredSSP semantics apply, while CredSSP is pending.
    ///
    /// For the standard connector this is the negotiated protocol. For vmconnect, CredSSP runs
    /// before negotiation, so this is the plain HYBRID semantics the host expects there.
    pub fn credssp_protocol(&self) -> Option<nego::SecurityProtocol> {
        if self.should_perform_credssp() {
            self.current.credssp_protocol(&self.ctx)
        } else {
            None
        }
    }

    /// # Panics
    ///
    /// Panics if the connector is not waiting for CredSSP.
    pub fn mark_credssp_as_done(&mut self) {
        assert!(self.should_perform_credssp());
        let res = self.step(&[], &mut WriteBuf::new()).expect("transition to next state");
        debug_assert!(!self.should_perform_credssp());
        assert_eq!(res, Written::Nothing);
    }

    pub fn config(&self) -> &Config {
        &self.ctx.config
    }
}

impl Sequence for ClientConnector {
    fn next_pdu_hint(&self) -> Option<&dyn PduHint> {
        if self.connected {
            None
        } else {
            self.current.next_pdu_hint()
        }
    }

    fn state(&self) -> &dyn State {
        &self.connector_state
    }

    fn step(&mut self, input: &[u8], output: &mut WriteBuf) -> ConnectorResult<Written> {
        if self.connected {
            return Err(general_err!("already connected"));
        }

        let outcome = self.current.step(&mut self.ctx, input, output)?;

        let written = match outcome {
            PhaseStep::Stay(written) => written,
            PhaseStep::Advance(written) => {
                self.advance()?;
                written
            }
            PhaseStep::Handoff(written, next) => {
                self.cursor += 1;
                self.current = next;
                written
            }
        };

        self.sync_state();

        Ok(written)
    }
}

pub fn encode_send_data_request<T: Encode>(
    initiator_id: u16,
    channel_id: u16,
    user_msg: &T,
    buf: &mut WriteBuf,
) -> ConnectorResult<usize> {
    let user_data = encode_vec(user_msg).map_err(ConnectorError::encode)?;

    let pdu = mcs::SendDataRequest {
        initiator_id,
        channel_id,
        user_data: Cow::Owned(user_data),
    };

    let written = ironrdp_core::encode_buf(&X224(pdu), buf).map_err(ConnectorError::encode)?;

    Ok(written)
}
