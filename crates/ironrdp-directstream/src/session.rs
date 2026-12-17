//! Client DirectStream connection state machine.
//!
//! [`ClientSession`] reproduces the order in which the Windows App client drives the DirectStream stack:
//! acquire an IC3 token, log in, start the session with the target identifier (pinning the peer certificate when
//! required), and hand the data channel to RDP once it opens, all within a connect budget.
//! It performs no I/O: each input returns the [`Action`]s the caller must carry out.

use core::fmt;
use core::time::Duration;
use std::time::Instant;

use crate::ic3;
use crate::orchestration::DirectStreamParameters;
use crate::pin::{CertificatePin, PinError};

/// Connect budget when neither the service nor a registry override sets one.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(15_000);

/// Received data-channel messages the client buffers before it stops reading from the channel.
pub const RECEIVE_QUEUE_CAPACITY: usize = 1500;

/// Result code Windows App ends the session with when the connect budget runs out.
pub const CONNECT_TIMEOUT_HRESULT: u32 = 0x8453_0002;

/// Disconnect reason Windows App reports when its transport connection timer fires while the connection is still being
/// set up.
pub const CONNECTION_TIMEOUT_DISCONNECT_REASON: u32 = 0x204;

/// Disconnect reason Windows App reports for a session result code it has no mapping for.
pub const UNMAPPED_DISCONNECT_REASON: u32 = 1;

/// Maps the result code a DirectStream session ended with to the disconnect reason Windows App reports.
///
/// `0x8453000N` maps to `(N << 8) | 0x0F` for `N` from 1 to `0x18` except 9, and every other code, a success code
/// included, to [`UNMAPPED_DISCONNECT_REASON`].
/// See [When the connection fails] in `PROTOCOL.md`.
///
/// [When the connection fails]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#when-the-connection-fails
pub fn disconnect_reason(hresult: u32) -> u32 {
    match hresult.checked_sub(0x8453_0000) {
        Some(n @ (1..=8 | 10..=0x18)) => (n << 8) | 0x0F,
        _ => UNMAPPED_DISCONNECT_REASON,
    }
}

/// Parameters of one DirectStream connection attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    /// Session host endpoint to start the session with.
    pub target_id: String,
    /// Opaque properties forwarded with the session start, absent when the service sent none.
    pub avd_properties: Option<String>,
    /// Client identity for the IC3 login.
    pub client_mri: Option<String>,
    /// IC3 ring for the login.
    pub ic3_ring: String,
    /// Certificate the session host must present, when pinning is in effect.
    pub peer_certificate: Option<CertificatePin>,
    /// Time allowed between starting the session and the data channel opening.
    pub connect_timeout: Duration,
}

impl SessionConfig {
    /// Builds the configuration for negotiated parameters, an optional ring override, and the default budget.
    pub fn new(parameters: &DirectStreamParameters, ring_override: Option<&str>) -> Self {
        Self {
            target_id: parameters.target_id.clone(),
            avd_properties: parameters.avd_properties.clone(),
            client_mri: parameters.client_mri.clone(),
            ic3_ring: ic3::select_ring(ring_override, parameters.ic3_ring.as_deref()).to_owned(),
            peer_certificate: parameters.peer_certificate.clone(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

/// Why a token is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenPurpose {
    /// The first token, used to log in.
    InitialLogin,
    /// The stack reported that its token is about to expire.
    Refresh,
}

/// Why the connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The data channel did not open within the connect budget.
    ConnectTimeout,
    /// The peer presented a certificate other than the pinned one.
    PeerCertificateMismatch,
    /// The data channel opened before the peer certificate was checked against the pin.
    PeerCertificateNotVerified,
    /// The IC3 login failed.
    LoginFailed,
    /// The DirectStream stack ended the session with the given result code.
    SessionTerminated(u32),
}

impl CloseReason {
    /// The disconnect reason Windows App reports for this ending, when it reports one.
    ///
    /// An exhausted connect budget reports the mapping of [`CONNECT_TIMEOUT_HRESULT`], and a terminated session the
    /// mapping of its result code, both through [`disconnect_reason`].
    /// The other endings were not traced to a reason.
    pub fn disconnect_reason(self) -> Option<u32> {
        match self {
            Self::ConnectTimeout => Some(disconnect_reason(CONNECT_TIMEOUT_HRESULT)),
            Self::SessionTerminated(code) => Some(disconnect_reason(code)),
            Self::PeerCertificateMismatch | Self::PeerCertificateNotVerified | Self::LoginFailed => None,
        }
    }
}

/// Work the caller must perform for the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Acquire an Entra ID token for the IC3 resource and pass it to [`ClientSession::token_acquired`].
    AcquireToken(TokenPurpose),
    /// Log the stack in to the calling service.
    Login {
        client_mri: Option<String>,
        token: String,
        ic3_ring: String,
    },
    /// Hand a refreshed token to the logged-in stack.
    UpdateToken { token: String },
    /// Start the session with the session host, pinning its certificate when one is given.
    StartSession {
        target_id: String,
        avd_properties: Option<String>,
        expected_peer_certificate: Option<CertificatePin>,
    },
    /// The data channel is open: RDP may start on it.
    Connected,
    /// Tear the session down.
    Terminate(CloseReason),
}

/// A data channel event, as the DirectStream stack reports it to the RDP stream adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelEvent {
    /// The channel opened and accepts data.
    Opened,
    /// The channel stopped accepting data until [`ChannelEvent::BufferAvailable`].
    Paused,
    /// The channel's bandwidth estimate changed.
    AvailableBandwidthChanged,
    /// The channel accepts data again.
    BufferAvailable,
}

/// Connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not started.
    Idle,
    /// Waiting for the login token.
    AwaitingToken,
    /// Waiting for the login to complete.
    LoggingIn,
    /// Session started, waiting for the data channel.
    Connecting,
    /// The data channel carries RDP.
    Open,
    /// The connection ended.
    Closed(CloseReason),
}

/// An input arrived in a state that does not accept it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidState {
    /// The input that was rejected.
    pub input: &'static str,
    /// The state at the time.
    pub state: State,
}

impl fmt::Display for InvalidState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not valid in state {:?}", self.input, self.state)
    }
}

impl core::error::Error for InvalidState {}

/// Client DirectStream connection state machine.
#[derive(Debug)]
pub struct ClientSession {
    config: SessionConfig,
    state: State,
    /// Deadline of the connect budget while connecting.
    deadline: Option<Instant>,
    /// Whether the peer certificate matched the pin.
    peer_verified: bool,
    /// Whether a refresh token was requested and not yet delivered.
    refresh_pending: bool,
    /// Whether the channel accepts data.
    writable: bool,
}

impl ClientSession {
    /// Creates an idle session.
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            state: State::Idle,
            deadline: None,
            peer_verified: false,
            refresh_pending: false,
            writable: false,
        }
    }

    /// The current state.
    pub fn state(&self) -> State {
        self.state
    }

    /// The configuration this session was created with.
    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// Whether the data channel currently accepts data.
    pub fn is_writable(&self) -> bool {
        self.state == State::Open && self.writable
    }

    /// Deadline at which [`ClientSession::handle_timeout`] must be called, if any.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.deadline
    }

    /// Starts the connection by requesting the login token.
    pub fn start(&mut self) -> Result<Vec<Action>, InvalidState> {
        self.expect("start", State::Idle)?;
        self.state = State::AwaitingToken;
        Ok(vec![Action::AcquireToken(TokenPurpose::InitialLogin)])
    }

    /// Delivers a token requested through [`Action::AcquireToken`].
    pub fn token_acquired(&mut self, token: String) -> Result<Vec<Action>, InvalidState> {
        match self.state {
            State::AwaitingToken => {
                self.state = State::LoggingIn;
                Ok(vec![Action::Login {
                    client_mri: self.config.client_mri.clone(),
                    token,
                    ic3_ring: self.config.ic3_ring.clone(),
                }])
            }
            State::LoggingIn | State::Connecting | State::Open if self.refresh_pending => {
                self.refresh_pending = false;
                Ok(vec![Action::UpdateToken { token }])
            }
            state => Err(InvalidState {
                input: "token_acquired",
                state,
            }),
        }
    }

    /// Reports that the stack asked for a fresh token.
    pub fn token_required(&mut self) -> Result<Vec<Action>, InvalidState> {
        match self.state {
            State::LoggingIn | State::Connecting | State::Open => {
                if self.refresh_pending {
                    return Ok(Vec::new());
                }
                self.refresh_pending = true;
                Ok(vec![Action::AcquireToken(TokenPurpose::Refresh)])
            }
            state => Err(InvalidState {
                input: "token_required",
                state,
            }),
        }
    }

    /// Reports that the login succeeded; the session starts and the connect budget begins.
    pub fn logged_in(&mut self, now: Instant) -> Result<Vec<Action>, InvalidState> {
        self.expect("logged_in", State::LoggingIn)?;
        self.state = State::Connecting;
        self.deadline = Some(now + self.config.connect_timeout);
        Ok(vec![Action::StartSession {
            target_id: self.config.target_id.clone(),
            avd_properties: self.config.avd_properties.clone(),
            expected_peer_certificate: self.config.peer_certificate.clone(),
        }])
    }

    /// Reports that the login failed.
    pub fn login_failed(&mut self) -> Result<Vec<Action>, InvalidState> {
        self.expect("login_failed", State::LoggingIn)?;
        Ok(self.close(CloseReason::LoginFailed))
    }

    /// Checks the certificate the peer presented in the DTLS handshake against the pin.
    ///
    /// Without a pin every certificate is accepted.
    pub fn peer_certificate(&mut self, der: &[u8]) -> Result<Vec<Action>, InvalidState> {
        self.expect("peer_certificate", State::Connecting)?;
        let verdict: Result<(), PinError> = self
            .config
            .peer_certificate
            .as_ref()
            .map_or(Ok(()), |pin| pin.verify(der));
        if verdict.is_ok() {
            self.peer_verified = true;
            Ok(Vec::new())
        } else {
            Ok(self.close(CloseReason::PeerCertificateMismatch))
        }
    }

    /// Reports a data channel event.
    ///
    /// When a pin is configured, the channel may only open after [`ClientSession::peer_certificate`] accepted the
    /// peer, so a transport that skips the check cannot carry RDP.
    pub fn channel_event(&mut self, event: ChannelEvent) -> Result<Vec<Action>, InvalidState> {
        match (self.state, event) {
            (State::Connecting, ChannelEvent::Opened) => {
                if self.config.peer_certificate.is_some() && !self.peer_verified {
                    return Ok(self.close(CloseReason::PeerCertificateNotVerified));
                }
                self.state = State::Open;
                self.deadline = None;
                self.writable = true;
                Ok(vec![Action::Connected])
            }
            (State::Open, ChannelEvent::Paused) => {
                self.writable = false;
                Ok(Vec::new())
            }
            (State::Open, ChannelEvent::BufferAvailable) => {
                self.writable = true;
                Ok(Vec::new())
            }
            (State::Open, ChannelEvent::AvailableBandwidthChanged) => Ok(Vec::new()),
            (state, _) => Err(InvalidState {
                input: "channel_event",
                state,
            }),
        }
    }

    /// Ends the connection when the connect budget ran out before the data channel opened.
    pub fn handle_timeout(&mut self, now: Instant) -> Vec<Action> {
        match self.deadline {
            Some(deadline) if self.state == State::Connecting && deadline <= now => {
                self.close(CloseReason::ConnectTimeout)
            }
            _ => Vec::new(),
        }
    }

    /// Reports that the stack ended the session with the given result code.
    pub fn session_terminated(&mut self, code: u32) {
        if !matches!(self.state, State::Closed(_)) {
            self.state = State::Closed(CloseReason::SessionTerminated(code));
            self.deadline = None;
            self.writable = false;
        }
    }

    fn close(&mut self, reason: CloseReason) -> Vec<Action> {
        self.state = State::Closed(reason);
        self.deadline = None;
        self.writable = false;
        vec![Action::Terminate(reason)]
    }

    fn expect(&self, input: &'static str, expected: State) -> Result<(), InvalidState> {
        if self.state == expected {
            Ok(())
        } else {
            Err(InvalidState {
                input,
                state: self.state,
            })
        }
    }
}
