//! Windows Remote Assistance, with this client as the expert.
//!
//! A [`RemoteAssistance`] built from the novice's invitation ([MS-RAI]) changes how the client connects, as FreeRDP's
//! `/assistance` option does:
//!
//! - the client tries the novice's addresses from the invitation in the order listed;
//! - it uses TLS without CredSSP, since the novice's listener accepts no network logon;
//! - the Client Info PDU carries the novice's user name, `*` as the password, `*` as the alternate shell when the
//!   invitation has a PassStub (the password otherwise), and the help session ID as the working directory;
//! - the `remdesk` channel proves to the novice that the expert holds the invitation ([MS-RA]);
//! - the `encomsp` channel reports what the novice shares and carries control requests ([MS-RDPEMC]).
//!
//! The session reports progress as [`RdpOutputEvent::RemoteAssistance`] events, and
//! [`RdpInputSender::remote_assistance_control`](crate::rdp::RdpInputSender::remote_assistance_control) asks the novice
//! for control of the shared desktop or gives it back.
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
//! [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
//! [MS-RDPEMC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpemc/

use core::fmt;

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
    password: String,
    expert_name: String,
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
        // Fail now rather than when the remdesk channel is built.
        RemdeskClientConfig::from_invitation(&invitation, &password, DEFAULT_EXPERT_NAME.to_owned())
            .map_err(|error| anyhow::anyhow!("unusable Remote Assistance invitation: {error}"))?;
        Ok(Self {
            invitation,
            password,
            expert_name: DEFAULT_EXPERT_NAME.to_owned(),
            request_control: false,
        })
    }

    /// Parses an invitation file (`.msrcincident`) and builds the expert's side of it.
    ///
    /// `password` also decrypts the ticket of a second-type invitation.
    pub fn from_invitation_file(document: &[u8], password: impl Into<String>) -> anyhow::Result<Self> {
        let password = password.into();
        let invitation = Invitation::parse_bytes(document, Some(&password))
            .map_err(|error| anyhow::anyhow!("invalid Remote Assistance invitation: {error}"))?;
        Self::new(invitation, password)
    }

    /// Sets the name shown to the novice, `Expert` by default.
    #[must_use]
    pub fn with_expert_name(mut self, name: impl Into<String>) -> Self {
        self.expert_name = name.into();
        self
    }

    /// Asks for control of the shared desktop as soon as the novice lets this expert view it.
    ///
    /// Like FreeRDP's `/remote-assist-request-control`, the request is made once per connection.
    #[must_use]
    pub fn with_request_control(mut self, enabled: bool) -> Self {
        self.request_control = enabled;
        self
    }

    pub fn invitation(&self) -> &Invitation {
        &self.invitation
    }

    pub fn expert_name(&self) -> &str {
        &self.expert_name
    }

    pub fn request_control(&self) -> bool {
        self.request_control
    }

    /// The addresses of the novice's machine, in the order the client tries them.
    pub fn addresses(&self) -> &[MachineAddress] {
        &self.invitation.addresses
    }

    /// The user name the Client Info PDU carries: the novice's, when the invitation names one.
    pub(crate) fn username(&self) -> Option<String> {
        self.invitation.username.clone()
    }

    /// The alternate shell the Client Info PDU carries.
    ///
    /// FreeRDP sends `*` when the invitation has a PassStub, which the remdesk channel then proves knowledge of, and
    /// the invitation password otherwise.
    pub(crate) fn alternate_shell(&self) -> String {
        if self.invitation.pass_stub.is_some() {
            "*".to_owned()
        } else {
            self.password.clone()
        }
    }

    /// The working directory the Client Info PDU carries: the help session ID.
    pub(crate) fn session_id(&self) -> &str {
        &self.invitation.ra_session_id
    }

    fn remdesk_config(&self) -> RemdeskClientConfig {
        RemdeskClientConfig::from_invitation(&self.invitation, &self.password, self.expert_name.clone())
            .expect("INVARIANT: `RemoteAssistance::new` checked that the invitation builds a remdesk configuration")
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
            self.remdesk_config(),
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
        // The password is a secret, and `Invitation`'s own `Debug` already hides the tickets and the PassStub.
        f.debug_struct("RemoteAssistance")
            .field("invitation", &self.invitation)
            .field("expert_name", &self.expert_name)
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

impl RemdeskEvents {
    fn report(&self, event: RemoteAssistanceEvent) {
        self.output_event_sender.defer(RdpOutputEvent::RemoteAssistance(event));
    }
}

impl RemdeskClientHandler for RemdeskEvents {
    fn established(&mut self) {
        self.report(RemoteAssistanceEvent::Established);
    }

    fn rejected(&mut self, result: RaErrorCode) {
        warn!(result = result.0, "The novice refused the Remote Assistance expert");
        self.report(RemoteAssistanceEvent::Rejected(result));
    }

    fn result(&mut self, result: RaErrorCode) {
        self.report(RemoteAssistanceEvent::Result(result));
    }

    fn disconnected(&mut self) {
        self.report(RemoteAssistanceEvent::Disconnected);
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

impl EncomspEvents {
    fn report(&self, event: RemoteAssistanceEvent) {
        self.output_event_sender.defer(RdpOutputEvent::RemoteAssistance(event));
    }
}

impl EncomspClientHandler for EncomspEvents {
    fn participant_created(&mut self, pdu: ParticipantCreatedPdu) {
        if !pdu.flags.contains(ParticipantFlags::IS_PARTICIPANT) {
            return;
        }
        let may_view = pdu.flags.contains(ParticipantFlags::MAY_VIEW);
        let may_interact = pdu.flags.contains(ParticipantFlags::MAY_INTERACT);
        self.report(RemoteAssistanceEvent::Permissions { may_view, may_interact });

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
        self.report(RemoteAssistanceEvent::ControlRequestAnswered {
            view: pdu.flags.contains(ControlLevelFlags::REQUEST_VIEW),
            interact: pdu.flags.contains(ControlLevelFlags::REQUEST_INTERACT),
            reason_code: pdu.reason_code,
        });
    }

    fn graphics_stream_paused(&mut self) {
        self.report(RemoteAssistanceEvent::SharingPaused);
    }

    fn graphics_stream_resumed(&mut self) {
        self.report(RemoteAssistanceEvent::SharingResumed);
    }
}
