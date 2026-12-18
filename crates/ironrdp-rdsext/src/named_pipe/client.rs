//! Client state machine for the named pipe redirection dynamic channel.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use super::CHANNEL_NAME;
use super::pdu::{
    INITIALIZE_FIXED_FIELD, MAX_MESSAGE_SIZE, NamedPipePdu, PROTOCOL_VERSION_1, PipeId, PipeName, declared_length,
};

/// Host side of the shared pipes: the processor reports server events here, and the host moves the bytes between
/// the channel and the local pipes.
///
/// The processor calls these methods from the session loop, so they must return promptly.
pub trait NamedPipeHandler: Send {
    /// The server announced a nonzero version and the client answered; pipes can now be shared.
    fn ready(&mut self, version: u32) {
        let _ = version;
    }

    /// The server answered an open pipe request.
    ///
    /// A failure HRESULT (high bit set) also removes the pipe from the shared set.
    fn open_pipe_result(&mut self, pipe_id: PipeId, hresult: u32);

    /// A session process connected to the shared pipe.
    ///
    /// Windows App opens its local end of the pipe at this point.
    fn pipe_connected(&mut self, pipe_id: PipeId);

    /// The session end of the pipe disconnected and the pipe is no longer shared.
    fn pipe_disconnected(&mut self, pipe_id: PipeId);

    /// The session wrote a message to the pipe.
    fn message_received(&mut self, pipe_id: PipeId, data: &[u8]);

    /// The channel closed; every shared pipe is gone.
    fn channel_closed(&mut self) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    AwaitingServerReady {
        channel_id: u32,
    },
    Ready {
        channel_id: u32,
        version: u32,
    },
    /// The server announced version 0.
    Disabled,
}

#[derive(Debug, Clone)]
struct SharedPipe {
    name: PipeName,
    /// Whether the open pipe result is still outstanding.
    pending: bool,
}

/// Client processor for `Microsoft::Windows::RDS::NamedPipe`.
pub struct NamedPipeClient {
    handler: Box<dyn NamedPipeHandler>,
    state: State,
    pipes: BTreeMap<PipeId, SharedPipe>,
}

impl core::fmt::Debug for NamedPipeClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NamedPipeClient")
            .field("state", &self.state)
            .field("pipes", &self.pipes)
            .finish_non_exhaustive()
    }
}

impl NamedPipeClient {
    pub fn new(handler: Box<dyn NamedPipeHandler>) -> Self {
        Self {
            handler,
            state: State::Closed,
            pipes: BTreeMap::new(),
        }
    }

    /// Returns the protocol version negotiated with the server, once the channel is ready.
    pub fn negotiated_version(&self) -> Option<u32> {
        match self.state {
            State::Ready { version, .. } => Some(version),
            State::Closed | State::AwaitingServerReady { .. } | State::Disabled => None,
        }
    }

    /// Returns the identifier of a shared pipe by name.
    ///
    /// For a front end that drives the client itself and keeps pipes by name, for example to close the pipe whose
    /// local server went away; `ironrdp-client` keeps the identifiers [`share_pipe`](Self::share_pipe) returns
    /// instead.
    pub fn pipe_id(&self, name: &str) -> Option<PipeId> {
        self.pipes
            .iter()
            .find(|(_, pipe)| pipe.name.as_str() == name)
            .map(|(pipe_id, _)| *pipe_id)
    }

    /// Shares the local pipe `name` with the session and returns its identifier with the open pipe request.
    ///
    /// The identifier is the lowest one not in use.
    /// Windows App passes the process identifier its caller supplies as `target_process_id`.
    /// The server answers through [`NamedPipeHandler::open_pipe_result`]; Windows App gives up after 20 seconds.
    pub fn share_pipe(&mut self, name: PipeName, target_process_id: u32) -> PduResult<(PipeId, Vec<SvcMessage>)> {
        let channel_id = self.ready_channel_id("NamedPipeClient::share_pipe")?;

        if self.pipes.values().any(|pipe| pipe.name == name) {
            return Err(pdu_other_err!("NamedPipeClient::share_pipe", "pipe is already shared"));
        }
        // UNTESTED: running out of identifiers after 65535 shared pipes.
        let pipe_id = (0..u16::MAX)
            .map(PipeId)
            .find(|pipe_id| !self.pipes.contains_key(pipe_id))
            .ok_or_else(|| pdu_other_err!("NamedPipeClient::share_pipe", "out of pipe slots"))?;

        let messages = encode_dvc_messages(
            channel_id,
            vec![Box::new(NamedPipePdu::OpenPipe {
                pipe_id,
                target_process_id,
                pipe_name: name.clone(),
            })],
            ChannelFlags::empty(),
        )
        .map_err(|error| encode_err!(error))?;
        self.pipes.insert(pipe_id, SharedPipe { name, pending: true });

        Ok((pipe_id, messages))
    }

    /// Stops sharing a pipe, or reports that its local end broke, and returns the close pipe request.
    ///
    /// Like Windows App, the client forgets the pipe locally and sends the request even when the identifier is
    /// unknown; it returns no message while the channel is not ready.
    pub fn close_pipe(&mut self, pipe_id: PipeId) -> PduResult<Vec<SvcMessage>> {
        self.pipes.remove(&pipe_id);

        let State::Ready { channel_id, .. } = self.state else {
            return Ok(Vec::new());
        };

        encode_dvc_messages(
            channel_id,
            vec![Box::new(NamedPipePdu::ClosePipe { pipe_id })],
            ChannelFlags::empty(),
        )
        .map_err(|error| encode_err!(error))
    }

    /// Gives up on a pipe whose open pipe result has not arrived, as Windows App does after 20 seconds.
    ///
    /// Like Windows App, the client forgets the pipe without sending a close pipe request.
    /// Returns whether the pipe was still waiting for its open pipe result; a pipe the server already answered is
    /// left alone.
    pub fn abandon_pipe(&mut self, pipe_id: PipeId) -> bool {
        if !self.pipes.get(&pipe_id).is_some_and(|pipe| pipe.pending) {
            return false;
        }
        debug!(pipe_id = pipe_id.0, "Gave up waiting for an open pipe result");
        self.pipes.remove(&pipe_id);
        true
    }

    /// Encodes a message read from the local end of a shared pipe.
    pub fn send_message(&self, pipe_id: PipeId, data: Vec<u8>) -> PduResult<Vec<SvcMessage>> {
        let channel_id = self.ready_channel_id("NamedPipeClient::send_message")?;

        if !self.pipes.contains_key(&pipe_id) {
            return Err(pdu_other_err!("NamedPipeClient::send_message", "invalid pipe ID"));
        }
        if MAX_MESSAGE_SIZE < data.len() {
            return Err(pdu_other_err!("NamedPipeClient::send_message", "message too large"));
        }
        if data.is_empty() {
            return Err(pdu_other_err!("NamedPipeClient::send_message", "empty message"));
        }

        encode_dvc_messages(
            channel_id,
            vec![Box::new(NamedPipePdu::Message { pipe_id, data })],
            ChannelFlags::empty(),
        )
        .map_err(|error| encode_err!(error))
    }

    /// Encodes the initialize PDU that sets up cross-machine UI Automation.
    ///
    /// Windows App generates `machine_id` once per connection with `CoCreateGuid` and sends it in that GUID's
    /// in-memory byte order.
    ///
    /// For a front end that carries cross-machine UI Automation over the channel, as Windows App does;
    /// `ironrdp-client` does not, so it never sends this PDU.
    pub fn initialize_uia(&self, machine_id: [u8; 16]) -> PduResult<Vec<SvcMessage>> {
        let channel_id = self.ready_channel_id("NamedPipeClient::initialize_uia")?;

        encode_dvc_messages(
            channel_id,
            vec![Box::new(NamedPipePdu::Initialize {
                fixed: INITIALIZE_FIXED_FIELD,
                machine_id,
            })],
            ChannelFlags::empty(),
        )
        .map_err(|error| encode_err!(error))
    }

    fn ready_channel_id(&self, context: &'static str) -> PduResult<u32> {
        match self.state {
            State::Ready { channel_id, .. } => Ok(channel_id),
            State::Closed | State::AwaitingServerReady { .. } | State::Disabled => {
                Err(pdu_other_err!(context, "named pipe channel is not ready"))
            }
        }
    }

    fn handle_server_ready(&mut self, version: u32, server_flags: u32) -> Vec<DvcMessage> {
        if version == 0 {
            debug!("Server disabled named pipe redirection");
            self.state = State::Disabled;
            return Vec::new();
        }

        let State::AwaitingServerReady { channel_id } = self.state else {
            warn!(?self.state, "Ignoring a named pipe server ready PDU in an unexpected state");
            return Vec::new();
        };

        // Windows App answers with the lower of the two versions and with the intersection of the server flags and
        // its own, which are empty.
        let version = version.min(PROTOCOL_VERSION_1);
        let flags = 0;
        debug!(version, server_flags, "Named pipe channel ready");
        self.state = State::Ready { channel_id, version };
        self.handler.ready(version);

        vec![Box::new(NamedPipePdu::ClientReady { version, flags })]
    }

    fn handle_open_pipe_result(&mut self, pipe_id: PipeId, hresult: u32) {
        let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
            warn!(pipe_id = pipe_id.0, "Ignoring an open pipe result for an unknown pipe");
            return;
        };
        if !pipe.pending {
            warn!(pipe_id = pipe_id.0, "Ignoring a second open pipe result");
            return;
        }

        pipe.pending = false;
        if hresult & 0x8000_0000 != 0 {
            self.pipes.remove(&pipe_id);
        }
        debug!(pipe_id = pipe_id.0, hresult, "Server answered an open pipe request");
        self.handler.open_pipe_result(pipe_id, hresult);
    }
}

impl_as_any!(NamedPipeClient);

impl DvcProcessor for NamedPipeClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.state = State::AwaitingServerReady { channel_id };
        self.pipes.clear();
        debug!(channel_id, "Named pipe channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // Windows App requires the length field to match the received buffer exactly; the decoder checks the rest.
        if let Some(length) = declared_length(payload) {
            if usize::try_from(length).ok() != Some(payload.len()) {
                warn!(
                    length,
                    received = payload.len(),
                    "Ignoring a named pipe PDU whose length does not match"
                );
                return Ok(Vec::new());
            }
        }

        let pdu: NamedPipePdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed named pipe PDU");
                return Ok(Vec::new());
            }
        };

        if let NamedPipePdu::ServerReady { version, flags } = pdu {
            return Ok(self.handle_server_ready(version, flags));
        }

        if !matches!(self.state, State::Ready { .. }) {
            warn!(?self.state, "Ignoring a named pipe PDU received before the channel was ready");
            return Ok(Vec::new());
        }

        match pdu {
            NamedPipePdu::OpenPipeResult { pipe_id, hresult } => self.handle_open_pipe_result(pipe_id, hresult),
            NamedPipePdu::Connected { pipe_id } if self.pipes.contains_key(&pipe_id) => {
                debug!(pipe_id = pipe_id.0, "Session process connected to a shared pipe");
                self.handler.pipe_connected(pipe_id);
            }
            NamedPipePdu::Disconnected { pipe_id } if self.pipes.remove(&pipe_id).is_some() => {
                debug!(pipe_id = pipe_id.0, "Session end of a shared pipe disconnected");
                self.handler.pipe_disconnected(pipe_id);
            }
            NamedPipePdu::Message { pipe_id, data } if self.pipes.contains_key(&pipe_id) => {
                self.handler.message_received(pipe_id, &data);
            }
            NamedPipePdu::Connected { pipe_id }
            | NamedPipePdu::Disconnected { pipe_id }
            | NamedPipePdu::Message { pipe_id, .. } => {
                warn!(pipe_id = pipe_id.0, "Ignoring a named pipe PDU for an unknown pipe");
            }
            NamedPipePdu::ServerReady { .. }
            | NamedPipePdu::ClientReady { .. }
            | NamedPipePdu::Initialize { .. }
            | NamedPipePdu::OpenPipe { .. }
            | NamedPipePdu::ClosePipe { .. } => {
                warn!("Ignoring a client-originated named pipe PDU received from the server");
            }
        }

        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.state = State::Closed;
        self.pipes.clear();
        self.handler.channel_closed();
        debug!("Named pipe channel closed");
    }
}

impl DvcClientProcessor for NamedPipeClient {}
