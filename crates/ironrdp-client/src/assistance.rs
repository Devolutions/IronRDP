//! Windows Remote Assistance, with this client as the expert.
//!
//! A [`RemoteAssistance`] built from the novice's invitation ([MS-RAI]) changes how the client connects, as FreeRDP's
//! `/assistance` option does:
//!
//! - the client tries all of the novice's addresses from the invitation at once and keeps the first connection;
//! - it uses TLS without CredSSP, since the novice's listener accepts no network logon;
//! - the Client Info PDU carries the novice's user name, `*` as the password and the alternate shell, and the help
//!   session ID as the working directory;
//! - the `remdesk` channel proves to the novice that the expert holds the invitation ([MS-RA]);
//! - the `encomsp` channel reports what the novice shares and carries control requests ([MS-RDPEMC]).
//!
//! The novice's TLS certificate goes through the configured certificate validation.
//! The `KH` and `KH2` key hashes of a second-type invitation are not checked: they hash the server certificate of
//! the Server Security Data ([MS-RAI] 2.2.2), which a TLS connection does not carry ([MS-RDPBCGR] 2.2.1.4.3), and
//! FreeRDP does not check them either.
//!
//! The session reports progress as [`RdpOutputEvent::RemoteAssistance`] events, and
//! [`RdpInputSender::remote_assistance_control`](crate::rdp::RdpInputSender::remote_assistance_control) asks the novice
//! for control of the shared desktop or gives it back.
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
//! [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
//! [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/

use core::fmt;

use anyhow::Context as _;

use ironrdp_assistance::encomsp::client::{EncomspClient, EncomspClientHandler};
use ironrdp_assistance::encomsp::pdu::{
    ChangeParticipantControlLevelResponsePdu, ControlLevelFlags, ParticipantCreatedPdu, ParticipantFlags,
    ParticipantRemovedPdu,
};
pub use ironrdp_assistance::invitation::{Invitation, InvitationError, MachineAddress};
pub use ironrdp_assistance::remdesk::RaErrorCode;
use ironrdp_assistance::remdesk::{RemdeskClient, RemdeskClientConfig, RemdeskClientHandler};
use tracing::{debug, warn};

use crate::output_channel::OutputEventSender;
use crate::rdp::{RdpInputSender, RdpOutputEvent};

/// The expert name FreeRDP sends when it has no user name.
const DEFAULT_EXPERT_NAME: &str = "Expert";

/// A Remote Assistance invitation and what the expert needs to answer it.
#[derive(Clone)]
pub struct RemoteAssistance {
    invitation: Invitation,
    remdesk: RemdeskClientConfig,
    request_control: bool,
}

impl RemoteAssistance {
    /// Builds the expert's side of `invitation`, protected by `password`.
    ///
    /// The invitation needs a PassStub and a connection string, and at least one address of the novice's machine.
    pub fn new(invitation: Invitation, password: impl Into<String>) -> anyhow::Result<Self> {
        let password = password.into();
        anyhow::ensure!(
            !invitation.addresses.is_empty(),
            "the Remote Assistance invitation lists no address of the novice's machine"
        );
        let remdesk = RemdeskClientConfig::from_invitation(&invitation, &password, DEFAULT_EXPERT_NAME.to_owned())
            .context("unusable Remote Assistance invitation")?;
        Ok(Self {
            invitation,
            remdesk,
            request_control: false,
        })
    }

    /// Parses an invitation file (`.msrcincident`) and builds the expert's side of it.
    ///
    /// `password` also decrypts the ticket of a second-type invitation.
    pub fn from_invitation_file(document: &[u8], password: impl Into<String>) -> anyhow::Result<Self> {
        let password = password.into();
        let invitation =
            Invitation::parse_bytes(document, Some(&password)).context("invalid Remote Assistance invitation")?;
        Self::new(invitation, password)
    }

    /// Asks for control of the shared desktop as soon as the novice lets this expert view it.
    ///
    /// Like FreeRDP's `/remote-assist-request-control`, the request is made once per connection.
    #[must_use]
    pub fn with_request_control(mut self, enabled: bool) -> Self {
        self.request_control = enabled;
        self
    }

    /// The addresses of the novice's machine, which the client tries all at once.
    pub fn addresses(&self) -> &[MachineAddress] {
        &self.invitation.addresses
    }

    /// The user name the Client Info PDU carries: the novice's, when the invitation names one.
    pub(crate) fn username(&self) -> Option<String> {
        self.invitation.username.clone()
    }

    /// The alternate shell the Client Info PDU carries.
    ///
    /// [MS-RA] 2.2.7.2 puts the password there for a password-protected invitation, but FreeRDP's
    /// `rdp_write_info_packet` sends `*` whenever the invitation has a PassStub, and the remdesk channel proves
    /// knowledge of the password instead.
    /// [`RemoteAssistance::new`] accepts only invitations with a PassStub, so the client always sends `*`.
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    pub(crate) const ALTERNATE_SHELL: &str = "*";

    /// The working directory the Client Info PDU carries: the help session ID.
    pub(crate) fn session_id(&self) -> &str {
        &self.invitation.ra_session_id
    }

    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub fn __test_processors(
        &self,
        output_event_sender: &OutputEventSender,
        input_sender: &RdpInputSender,
    ) -> (RemdeskClient, EncomspClient) {
        self.processors(output_event_sender, input_sender)
    }

    /// Builds the `remdesk` and `encomsp` channel processors for one connection.
    pub(crate) fn processors(
        &self,
        output_event_sender: &OutputEventSender,
        input_sender: &RdpInputSender,
    ) -> (RemdeskClient, EncomspClient) {
        let remdesk = RemdeskClient::new(
            self.remdesk.clone(),
            Box::new(RemdeskEvents {
                output_event_sender: output_event_sender.clone(),
            }),
        );
        let encomsp = EncomspClient::new(Box::new(EncomspEvents {
            output_event_sender: output_event_sender.clone(),
            input_sender: input_sender.clone(),
            request_control: self.request_control,
        }));
        (remdesk, encomsp)
    }
}

impl fmt::Debug for RemoteAssistance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The remdesk configuration carries the encrypted PassStub, and `Invitation`'s own `Debug` already hides the
        // tickets and the PassStub.
        f.debug_struct("RemoteAssistance")
            .field("invitation", &self.invitation)
            .field("request_control", &self.request_control)
            .finish_non_exhaustive()
    }
}

/// What the novice reports during a Remote Assistance session.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteAssistanceEvent {
    /// The novice accepted the expert.
    Established,
    /// The novice refused the expert, for example with [`RaErrorCode::HELPEE_SAID_NO`] or
    /// [`RaErrorCode::PASSWORDS_DONT_MATCH`].
    Rejected(RaErrorCode),
    /// The novice sent a result outside session initialization, such as a `SAFERROR_SHADOWEND_*` code.
    Result(RaErrorCode),
    /// The novice ended the Remote Assistance session.
    Disconnected,
    /// The novice changed what this expert may do with the shared desktop.
    Permissions { may_view: bool, may_interact: bool },
    /// The novice answered a control request: `reason_code` is 0 when it granted the request.
    ControlRequestAnswered {
        view: bool,
        interact: bool,
        reason_code: u32,
    },
    /// The novice paused sharing its desktop.
    SharingPaused,
    /// The novice resumed sharing its desktop.
    SharingResumed,
}

/// Reports the novice's `remdesk` messages as output events.
struct RemdeskEvents {
    output_event_sender: OutputEventSender,
}

impl RemdeskClientHandler for RemdeskEvents {
    fn established(&mut self) {
        report(&self.output_event_sender, RemoteAssistanceEvent::Established);
    }

    fn rejected(&mut self, result: RaErrorCode) {
        warn!(result = result.0, "The novice refused the Remote Assistance expert");
        report(&self.output_event_sender, RemoteAssistanceEvent::Rejected(result));
    }

    fn result(&mut self, result: RaErrorCode) {
        report(&self.output_event_sender, RemoteAssistanceEvent::Result(result));
    }

    fn disconnected(&mut self) {
        report(&self.output_event_sender, RemoteAssistanceEvent::Disconnected);
    }
}

/// Reports the sharing manager's `encomsp` orders that concern this expert as output events.
struct EncomspEvents {
    output_event_sender: OutputEventSender,
    input_sender: RdpInputSender,
    /// Whether control is still to be requested once the novice lets this expert view its desktop.
    request_control: bool,
}

impl fmt::Debug for EncomspEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncomspEvents")
            .field("request_control", &self.request_control)
            .finish_non_exhaustive()
    }
}

/// Hands a Remote Assistance event to the embedder once the current batch of outputs is processed.
fn report(output_event_sender: &OutputEventSender, event: RemoteAssistanceEvent) {
    output_event_sender.defer(RdpOutputEvent::RemoteAssistance(event));
}

impl EncomspClientHandler for EncomspEvents {
    fn participant_created(&mut self, pdu: ParticipantCreatedPdu) {
        if !pdu.flags.contains(ParticipantFlags::IS_PARTICIPANT) {
            return;
        }
        let may_view = pdu.flags.contains(ParticipantFlags::MAY_VIEW);
        let may_interact = pdu.flags.contains(ParticipantFlags::MAY_INTERACT);
        report(
            &self.output_event_sender,
            RemoteAssistanceEvent::Permissions { may_view, may_interact },
        );

        // FreeRDP asks once, when the novice first lets the expert view without interacting; asking again each time
        // the novice takes control back would override the novice's choice.
        if self.request_control && may_view && !may_interact {
            self.request_control = false;
            debug!("Requesting control of the shared desktop");
            if self.input_sender.remote_assistance_control(true).is_err() {
                warn!("Unable to request control of the shared desktop: the session is closing");
            }
        }
    }

    fn participant_removed(&mut self, pdu: ParticipantRemovedPdu) {
        debug!(
            participant_id = pdu.participant_id,
            disc_code = pdu.disc_code,
            "A Remote Assistance participant left"
        );
    }

    fn control_level_change_response(&mut self, pdu: ChangeParticipantControlLevelResponsePdu) {
        report(
            &self.output_event_sender,
            RemoteAssistanceEvent::ControlRequestAnswered {
                view: pdu.flags.contains(ControlLevelFlags::REQUEST_VIEW),
                interact: pdu.flags.contains(ControlLevelFlags::REQUEST_INTERACT),
                reason_code: pdu.reason_code,
            },
        );
    }

    fn graphics_stream_paused(&mut self) {
        report(&self.output_event_sender, RemoteAssistanceEvent::SharingPaused);
    }

    fn graphics_stream_resumed(&mut self) {
        report(&self.output_event_sender, RemoteAssistanceEvent::SharingResumed);
    }
}
