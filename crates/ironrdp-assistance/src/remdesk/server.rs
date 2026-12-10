//! Novice-side (server) processor for the `remdesk` channel.
//!
//! The novice announces itself with `REMOTEDESKTOP_CTL_SERVER_ANNOUNCE` and `REMOTEDESKTOP_CTL_VERSIONINFO` when the channel starts
//! ([MS-RA] 3.6.5).
//! An expert that answers with `REMOTEDESKTOP_CTL_VERSIONINFO` runs version 1, and one that answers with `REMOTEDESKTOP_EXPERT_ON_VISTA`
//! runs version 2.
//! The processor asks its handler to judge the expert's credentials and requests, and sends the handler's verdict back in a
//! `REMOTEDESKTOP_CTL_RESULT`.
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcProcessorMessages, SvcServerProcessor};
use tracing::{debug, warn};

use super::pdu::{CtlPdu, OtherChannelPacket, RaErrorCode, RaProtocolVersion, RemdeskPdu, VersionInfo};
use super::{CHANNEL_NAME, ctl_message, decode_packet};
use crate::CHANNEL_OPTIONS;

/// Judges the expert's credentials and requests, and receives what the expert reports.
///
/// The processor calls it from the session loop, so it must return promptly.
/// [`crate::invitation::ExpertBlob`] and [`crate::invitation::verify_encrypted_pass_stub`] help check credentials.
pub trait RemdeskServerHandler: Send {
    /// Version 1: the expert authenticates ([MS-RA] 3.4.5).
    ///
    /// Return [`RaErrorCode::NO_ERROR`] to accept, or [`RaErrorCode::INVALID_PASSWORD`] when the connection string or the expert blob's
    /// `PASS` property is wrong.
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    fn authenticate(&mut self, ra_connection_string: &str, expert_blob: &str) -> RaErrorCode;

    /// Version 2: the expert asks to be accepted ([MS-RA] 3.6.5).
    ///
    /// `encrypted_password` is the PassStub the expert encrypted in its `REMOTEDESKTOP_EXPERT_ON_VISTA`, if it sent one.
    /// Return [`RaErrorCode::NO_ERROR`] to accept, [`RaErrorCode::PASSWORDS_DONT_MATCH`] when the password is wrong, or
    /// [`RaErrorCode::HELPEE_SAID_NO`] when the novice's user declines.
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    fn verify_password(&mut self, expert_blob: &str, encrypted_password: Option<&[u8]>) -> RaErrorCode;

    /// Version 1: the expert asks to view the desktop ([MS-RA] 3.4.5).
    ///
    /// The processor calls it only once [`Self::authenticate`] accepted the expert, and refuses the request with
    /// [`RaErrorCode::INVALID_PASSWORD`] otherwise.
    /// Return [`RaErrorCode::NO_ERROR`] once the novice's user consents, or [`RaErrorCode::HELPEE_SAID_NO`].
    /// The default accepts, as FreeRDP's server does.
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    fn remote_control_desktop(&mut self, _ra_connection_string: &str) -> RaErrorCode {
        RaErrorCode::NO_ERROR
    }

    /// The expert was accepted; the novice can start shadowing.
    fn established(&mut self) {}

    /// The expert sent a result, such as [`RaErrorCode::INCOMPATIBLE_VERSION`].
    fn result(&mut self, _result: RaErrorCode) {}

    /// The expert disconnected.
    fn disconnected(&mut self) {}

    /// The expert sent its name, as received.
    fn expert_name(&mut self, _name: &[u8]) {}

    /// The expert sent an authorization token, as received.
    fn token(&mut self, _token: &[u8]) {}

    /// A packet for another Remote Assistance channel, such as chat (`70`) or share control (`71`), arrived.
    fn other_channel_packet(&mut self, _packet: &OtherChannelPacket) {}
}

/// Novice-side processor for the `remdesk` static virtual channel.
pub struct RemdeskServer {
    handler: Box<dyn RemdeskServerHandler>,
    version: Option<RaProtocolVersion>,
    encrypted_password: Option<Vec<u8>>,
    /// Whether the expert's version 1 `REMOTEDESKTOP_CTL_AUTHENTICATE` was accepted.
    authenticated: bool,
    /// Whether the expert sent a version other than 1.2, after which the novice disconnected.
    incompatible: bool,
    established: bool,
}

impl RemdeskServer {
    pub fn new(handler: Box<dyn RemdeskServerHandler>) -> Self {
        Self {
            handler,
            version: None,
            encrypted_password: None,
            authenticated: false,
            incompatible: false,
            established: false,
        }
    }

    /// The version the expert chose, once its first message shows it.
    pub fn protocol_version(&self) -> Option<RaProtocolVersion> {
        self.version
    }

    /// Whether the expert was accepted.
    pub fn is_established(&self) -> bool {
        self.established
    }

    /// Tells the expert that the novice is ending the session ([MS-RA] 2.2.1.5).
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    pub fn disconnect(&mut self) -> SvcProcessorMessages<Self> {
        self.authenticated = false;
        self.established = false;
        SvcProcessorMessages::new(vec![ctl_message(CtlPdu::Disconnect)])
    }

    /// Sends a result outside session initialization, such as a `SAFERROR_SHADOWEND_*` code.
    pub fn send_result(&self, result: RaErrorCode) -> SvcProcessorMessages<Self> {
        SvcProcessorMessages::new(vec![ctl_message(CtlPdu::Result(result))])
    }

    fn accept_if(&mut self, result: RaErrorCode) -> Vec<CtlPdu> {
        if result.is_success() && !self.established {
            self.established = true;
            self.handler.established();
        }
        vec![CtlPdu::Result(result)]
    }

    fn process_ctl(&mut self, ctl: CtlPdu) -> Vec<CtlPdu> {
        let credentials = matches!(
            ctl,
            CtlPdu::Authenticate { .. } | CtlPdu::VerifyPassword { .. } | CtlPdu::RemoteControlDesktop { .. }
        );
        if self.incompatible && credentials {
            warn!("Ignoring a request from an expert whose version was refused");
            return Vec::new();
        }

        match ctl {
            CtlPdu::VersionInfo(version) => {
                self.version.get_or_insert(RaProtocolVersion::V1);
                if version == VersionInfo::SUPPORTED {
                    Vec::new()
                } else {
                    // A version 1 novice refuses any version other than 1.2 ([MS-RA] 3.4.5) and disconnects
                    // ([MS-RA] 2.2.1.8).
                    warn!(
                        major = version.major,
                        minor = version.minor,
                        "Expert sent an incompatible version"
                    );
                    self.incompatible = true;
                    self.authenticated = false;
                    self.established = false;
                    vec![CtlPdu::Result(RaErrorCode::INCOMPATIBLE_VERSION), CtlPdu::Disconnect]
                }
            }
            CtlPdu::ExpertOnVista { encrypted_password } => {
                self.version = Some(RaProtocolVersion::V2);
                self.encrypted_password = Some(encrypted_password);
                Vec::new()
            }
            CtlPdu::Authenticate {
                ra_connection_string,
                expert_blob,
            } => {
                let result = self.handler.authenticate(&ra_connection_string, &expert_blob);
                debug!(?result, "Expert authenticated");
                self.authenticated = result.is_success();
                vec![CtlPdu::Result(result)]
            }
            CtlPdu::VerifyPassword { expert_blob } => {
                let result = self
                    .handler
                    .verify_password(&expert_blob, self.encrypted_password.as_deref());
                debug!(?result, "Expert verified its password");
                self.accept_if(result)
            }
            CtlPdu::RemoteControlDesktop { ra_connection_string } => {
                // The expert must authenticate with the connection string before it can view the desktop ([MS-RA] 3.4.5).
                if !self.authenticated {
                    warn!("Refusing a control request from an expert that has not authenticated");
                    return vec![CtlPdu::Result(RaErrorCode::INVALID_PASSWORD)];
                }
                let result = self.handler.remote_control_desktop(&ra_connection_string);
                debug!(?result, "Expert requested control");
                self.accept_if(result)
            }
            CtlPdu::Result(result) => {
                self.handler.result(result);
                Vec::new()
            }
            CtlPdu::Disconnect => {
                debug!("Expert disconnected");
                self.authenticated = false;
                self.established = false;
                self.handler.disconnected();
                Vec::new()
            }
            CtlPdu::IsConnected => Vec::new(),
            CtlPdu::ExpertName { name } => {
                self.handler.expert_name(&name);
                Vec::new()
            }
            CtlPdu::Token { token } => {
                self.handler.token(&token);
                Vec::new()
            }
            CtlPdu::ServerAnnounce | CtlPdu::NoviceName { .. } => {
                warn!(?ctl, "Ignoring a novice-to-expert message sent by the expert");
                Vec::new()
            }
        }
    }
}

impl fmt::Debug for RemdeskServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemdeskServer")
            .field("version", &self.version)
            .field("established", &self.established)
            .finish_non_exhaustive()
    }
}

impl_as_any!(RemdeskServer);

impl SvcProcessor for RemdeskServer {
    fn channel_name(&self) -> ChannelName {
        CHANNEL_NAME
    }

    fn channel_options(&self) -> ChannelOptions {
        CHANNEL_OPTIONS
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.version = None;
        self.encrypted_password = None;
        self.authenticated = false;
        self.incompatible = false;
        self.established = false;
        Ok(vec![
            ctl_message(CtlPdu::ServerAnnounce),
            ctl_message(CtlPdu::VersionInfo(VersionInfo::SUPPORTED)),
        ])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let Some(pdu) = decode_packet(payload)? else {
            return Ok(Vec::new());
        };
        let responses = match pdu {
            RemdeskPdu::Ctl(ctl) => self.process_ctl(ctl),
            RemdeskPdu::Other(packet) => {
                self.handler.other_channel_packet(&packet);
                Vec::new()
            }
        };
        Ok(responses.into_iter().map(ctl_message).collect())
    }
}

impl SvcServerProcessor for RemdeskServer {}
