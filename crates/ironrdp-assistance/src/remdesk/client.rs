//! Expert-side (client) processor for the `remdesk` channel.
//!
//! The expert waits for the novice's `REMOTEDESKTOP_CTL_SERVER_ANNOUNCE`, then proves it holds the invitation:
//!
//! - version 1 ([MS-RA] 3.3.5): `REMOTEDESKTOP_CTL_VERSIONINFO` and `REMOTEDESKTOP_CTL_AUTHENTICATE`, then, once the novice accepts them,
//!   `REMOTEDESKTOP_CTL_REMOTE_CONTROL_DESKTOP`;
//! - version 2 ([MS-RA] 3.5.5): `REMOTEDESKTOP_EXPERT_ON_VISTA` and `REMOTEDESKTOP_CTL_VERIFY_PASSWORD`.
//!
//! The session is established when the novice answers the last request with `SAFERROR_NOERROR`.
//! Like FreeRDP's client, the processor also answers a `REMOTEDESKTOP_CTL_VERSIONINFO` that arrives before the announcement.
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/

use alloc::borrow::ToOwned as _;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_svc::{SvcClientProcessor, SvcMessage, SvcProcessor, SvcProcessorMessages};
use tracing::{debug, warn};

use super::pdu::{CtlPdu, OtherChannelPacket, RaErrorCode, RaProtocolVersion, RemdeskPdu, VersionInfo};
use crate::invitation::{Invitation, InvitationError, InvitationResult, build_expert_blob, hex_encode};

pub(crate) const STATIC_CHANNEL_NAME: ChannelName = ChannelName::from_static(b"remdesk\0");

/// What the expert presents to the novice.
#[derive(Clone, PartialEq, Eq)]
pub struct RemdeskClientConfig {
    pub version: RaProtocolVersion,
    /// The Remote Assistance connection string, sent in version 1 messages.
    pub ra_connection_string: String,
    /// Display name sent in the expert blob's `NAME` property.
    pub expert_name: String,
    /// The PassStub encrypted with the invitation password ([`crate::invitation::encrypt_pass_stub`]).
    pub encrypted_pass_stub: Vec<u8>,
}

impl RemdeskClientConfig {
    /// Builds the configuration from an invitation and its password.
    ///
    /// The protocol version follows the invitation's connection string ([`Invitation::protocol_version`]).
    pub fn from_invitation(
        invitation: &Invitation,
        password: &str,
        expert_name: impl Into<String>,
    ) -> InvitationResult<Self> {
        let ra_connection_string = invitation
            .ra_connection_string()
            .ok_or(InvitationError::MissingAttribute("RCTICKET"))?
            .to_owned();
        let encrypted_pass_stub = invitation
            .encrypted_pass_stub(password)
            .ok_or(InvitationError::MissingAttribute("PassStub"))?;
        Ok(Self {
            version: invitation.protocol_version(),
            ra_connection_string,
            expert_name: expert_name.into(),
            encrypted_pass_stub,
        })
    }

    /// The expert blob: the `NAME` property and the encrypted PassStub, in hexadecimal, as the `PASS` property.
    pub fn expert_blob(&self) -> String {
        build_expert_blob(&self.expert_name, &hex_encode(&self.encrypted_pass_stub))
    }
}

impl fmt::Debug for RemdeskClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The connection string and the encrypted PassStub are secrets.
        f.debug_struct("RemdeskClientConfig")
            .field("version", &self.version)
            .field("expert_name", &self.expert_name)
            .finish_non_exhaustive()
    }
}

/// Progress of the expert's session initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemdeskClientState {
    /// Waiting for the novice to announce itself.
    WaitingForAnnounce,
    /// The credentials were sent; waiting for the novice to accept them.
    Authenticating,
    /// Version 1: control was requested; waiting for the novice to consent.
    RequestingControl,
    /// The novice accepted the expert.
    Established,
    /// Session initialization failed with this code, reported by the novice or, for an incompatible version, by the expert.
    Failed(RaErrorCode),
    /// A disconnection was sent or received.
    Disconnected,
}

/// Receives what the novice reports.
///
/// The processor calls it from the session loop, so it must return promptly.
pub trait RemdeskClientHandler: Send {
    /// The novice accepted the expert; the session is established.
    fn established(&mut self) {}

    /// Session initialization failed, for example with [`RaErrorCode::HELPEE_SAID_NO`] or [`RaErrorCode::PASSWORDS_DONT_MATCH`].
    fn rejected(&mut self, _result: RaErrorCode) {}

    /// The novice sent a result outside session initialization, such as a `SAFERROR_SHADOWEND_*` code.
    fn result(&mut self, _result: RaErrorCode) {}

    /// The novice disconnected.
    fn disconnected(&mut self) {}

    /// The novice sent its name, as received.
    fn novice_name(&mut self, _name: &[u8]) {}

    /// The novice sent an authorization token, as received.
    fn token(&mut self, _token: &[u8]) {}

    /// A packet for another Remote Assistance channel, such as chat (`70`) or share control (`71`), arrived.
    fn other_channel_packet(&mut self, _packet: &OtherChannelPacket) {}
}

/// Expert-side processor for the `remdesk` static virtual channel.
pub struct RemdeskClient {
    config: RemdeskClientConfig,
    handler: Box<dyn RemdeskClientHandler>,
    state: RemdeskClientState,
}

impl RemdeskClient {
    pub fn new(config: RemdeskClientConfig, handler: Box<dyn RemdeskClientHandler>) -> Self {
        Self {
            config,
            handler,
            state: RemdeskClientState::WaitingForAnnounce,
        }
    }

    pub fn state(&self) -> RemdeskClientState {
        self.state
    }

    pub fn config(&self) -> &RemdeskClientConfig {
        &self.config
    }

    /// Tells the novice that the expert is ending the session ([MS-RA] 2.2.1.5).
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    pub fn disconnect(&mut self) -> SvcProcessorMessages<Self> {
        self.state = RemdeskClientState::Disconnected;
        SvcProcessorMessages::new(vec![SvcMessage::from(RemdeskPdu::Ctl(CtlPdu::Disconnect))])
    }

    /// Keep-alive that a version 1 expert may send every 30 seconds over an idle connection ([MS-RA] 3.3.5).
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    pub fn keep_alive(&self) -> SvcProcessorMessages<Self> {
        SvcProcessorMessages::new(vec![SvcMessage::from(RemdeskPdu::Ctl(CtlPdu::IsConnected))])
    }

    fn handshake(&self) -> Vec<CtlPdu> {
        match self.config.version {
            RaProtocolVersion::V1 => vec![
                CtlPdu::VersionInfo(VersionInfo::SUPPORTED),
                CtlPdu::Authenticate {
                    ra_connection_string: self.config.ra_connection_string.clone(),
                    expert_blob: self.config.expert_blob(),
                },
            ],
            // FreeRDP's client sends these two in this order.
            RaProtocolVersion::V2 => vec![
                CtlPdu::ExpertOnVista {
                    encrypted_password: self.config.encrypted_pass_stub.clone(),
                },
                CtlPdu::VerifyPassword {
                    expert_blob: self.config.expert_blob(),
                },
            ],
        }
    }

    fn fail(&mut self, result: RaErrorCode) {
        self.state = RemdeskClientState::Failed(result);
        self.handler.rejected(result);
    }

    fn process_ctl(&mut self, ctl: CtlPdu) -> Vec<CtlPdu> {
        match ctl {
            CtlPdu::VersionInfo(version)
                if self.config.version == RaProtocolVersion::V1 && version != VersionInfo::SUPPORTED =>
            {
                // A version 1 expert must refuse any version other than 1.2 ([MS-RA] 3.3.5).
                warn!(
                    major = version.major,
                    minor = version.minor,
                    "Novice sent an incompatible version"
                );
                self.fail(RaErrorCode::INCOMPATIBLE_VERSION);
                vec![CtlPdu::Result(RaErrorCode::INCOMPATIBLE_VERSION)]
            }
            CtlPdu::ServerAnnounce | CtlPdu::VersionInfo(_) => {
                if self.state == RemdeskClientState::WaitingForAnnounce {
                    debug!(version = ?self.config.version, "Novice announced; sending the expert's credentials");
                    self.state = RemdeskClientState::Authenticating;
                    self.handshake()
                } else {
                    Vec::new()
                }
            }
            CtlPdu::Result(result) => match self.state {
                RemdeskClientState::Authenticating if result.is_success() => match self.config.version {
                    RaProtocolVersion::V1 => {
                        // The novice ignores this connection string and starts shadowing once its user consents ([MS-RA] 3.3.5).
                        self.state = RemdeskClientState::RequestingControl;
                        vec![CtlPdu::RemoteControlDesktop {
                            ra_connection_string: self.config.ra_connection_string.clone(),
                        }]
                    }
                    RaProtocolVersion::V2 => {
                        self.state = RemdeskClientState::Established;
                        self.handler.established();
                        Vec::new()
                    }
                },
                RemdeskClientState::RequestingControl if result.is_success() => {
                    self.state = RemdeskClientState::Established;
                    self.handler.established();
                    Vec::new()
                }
                RemdeskClientState::Authenticating | RemdeskClientState::RequestingControl => {
                    warn!(?result, "Novice rejected the expert");
                    self.fail(result);
                    Vec::new()
                }
                _ => {
                    debug!(?result, "Novice sent a result");
                    self.handler.result(result);
                    Vec::new()
                }
            },
            CtlPdu::Disconnect => {
                debug!("Novice disconnected");
                self.state = RemdeskClientState::Disconnected;
                self.handler.disconnected();
                Vec::new()
            }
            CtlPdu::IsConnected => Vec::new(),
            CtlPdu::NoviceName { name } => {
                self.handler.novice_name(&name);
                Vec::new()
            }
            CtlPdu::Token { token } => {
                self.handler.token(&token);
                Vec::new()
            }
            CtlPdu::RemoteControlDesktop { .. }
            | CtlPdu::Authenticate { .. }
            | CtlPdu::VerifyPassword { .. }
            | CtlPdu::ExpertOnVista { .. }
            | CtlPdu::ExpertName { .. } => {
                warn!(?ctl, "Ignoring an expert-to-novice message sent by the novice");
                Vec::new()
            }
        }
    }
}

impl fmt::Debug for RemdeskClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemdeskClient")
            .field("config", &self.config)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl_as_any!(RemdeskClient);

impl SvcProcessor for RemdeskClient {
    fn channel_name(&self) -> ChannelName {
        STATIC_CHANNEL_NAME
    }

    /// The options FreeRDP's client registers the channel with.
    fn channel_options(&self) -> ChannelOptions {
        ChannelOptions::INITIALIZED
            | ChannelOptions::ENCRYPT_RDP
            | ChannelOptions::COMPRESS_RDP
            | ChannelOptions::SHOW_PROTOCOL
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        // The novice speaks first.
        self.state = RemdeskClientState::WaitingForAnnounce;
        Ok(Vec::new())
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let pdu: RemdeskPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed Remote Assistance packet");
                return Ok(Vec::new());
            }
        };
        let responses = match pdu {
            RemdeskPdu::Ctl(ctl) => self.process_ctl(ctl),
            RemdeskPdu::Other(packet) => {
                self.handler.other_channel_packet(&packet);
                Vec::new()
            }
        };
        Ok(responses
            .into_iter()
            .map(|ctl| SvcMessage::from(RemdeskPdu::Ctl(ctl)))
            .collect())
    }
}

impl SvcClientProcessor for RemdeskClient {}
