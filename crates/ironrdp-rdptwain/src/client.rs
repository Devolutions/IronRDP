use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{ReadCursor, decode, encode_vec, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use crate::CHANNEL_NAME;
use crate::pdu::TwainChannelPdu;
use crate::twain::{FRAME_HEADER_SIZE, MAX_REQUEST_FRAME_SIZE, Operation, TwainRequest, TwainResponse};

/// Local TWAIN data source manager that runs the requests the server forwards.
///
/// The Windows client runs each request through `DSM_Entry` of the 32-bit `twain_32.dll`, in a helper process because
/// that DLL cannot load into a 64-bit process.
/// The implementation owns the scanner selection, the open data source, and any transfer file, as described in
/// [`PROTOCOL.md`].
///
/// [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdptwain/PROTOCOL.md#data-plane-frames
pub trait TwainHandler: Send {
    /// Runs one TWAIN request.
    ///
    /// Return the response to send it right away, or `None` to send nothing now.
    /// Requests such as `MSG_ENABLEDS` wait for the user, so an implementation that must not block the session loop
    /// returns `None` and later sends the response it builds with [`encode_response`].
    /// The server forwards one request at a time and waits for its response.
    fn handle_request(&mut self, channel_id: u32, request: TwainRequest) -> Option<TwainResponse>;
}

/// Encodes a response to a request of `channel_id` as channel messages, for a handler that answers later.
pub fn encode_response(channel_id: u32, response: &TwainResponse) -> PduResult<Vec<SvcMessage>> {
    let pdu = response_pdu(response).map_err(|error| encode_err!(error))?;
    encode_dvc_messages(channel_id, vec![Box::new(pdu)], ChannelFlags::empty()).map_err(|error| encode_err!(error))
}

fn response_pdu(response: &TwainResponse) -> ironrdp_core::EncodeResult<TwainChannelPdu> {
    Ok(TwainChannelPdu::TwainMessage(encode_vec(response)?))
}

/// Client processor for `Microsoft::Windows::RDS::TWAINRedirection`.
pub struct TwainClient {
    handler: Box<dyn TwainHandler>,
}

impl core::fmt::Debug for TwainClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TwainClient").finish_non_exhaustive()
    }
}

impl TwainClient {
    pub fn new(handler: Box<dyn TwainHandler>) -> Self {
        Self { handler }
    }

    /// Runs one request frame and returns the response frame to send, if any.
    fn handle_frame(&mut self, channel_id: u32, frame: &[u8]) -> Option<TwainResponse> {
        // Windows App checks the framing and the operation before it starts its proxy, and drops what fails.
        // UNTESTED: a frame longer than MAX_REQUEST_FRAME_SIZE is dropped; no test builds a 4 GiB payload.
        if !(FRAME_HEADER_SIZE <= frame.len() && frame.len() <= MAX_REQUEST_FRAME_SIZE) {
            warn!(len = frame.len(), "Ignoring a TWAIN request with an invalid size");
            return None;
        }
        let mut header = ReadCursor::new(frame);
        let code = header.read_u16();
        let msg = header.read_u16();
        let frame_length = header.read_u32();
        if usize::try_from(frame_length).ok() != Some(frame.len()) {
            warn!(
                frame_length,
                len = frame.len(),
                "Ignoring a TWAIN request whose length does not match"
            );
            return None;
        }
        let Some(operation) = Operation::from_request_code(code) else {
            warn!(code, "Ignoring an unknown TWAIN request operation");
            return None;
        };

        let request: TwainRequest = match decode(frame) {
            Ok(request) => request,
            Err(error) => {
                // The proxy answers a request it cannot deserialize with a failure, so the server does not wait forever.
                warn!(%error, ?operation, msg, "Failing a malformed TWAIN request");
                return Some(TwainResponse::failure(operation));
            }
        };

        debug!(?operation, msg, "TWAIN request");
        let response = self.handler.handle_request(channel_id, request)?;
        // UNTESTED: a handler response for another operation is replaced with a failure for the requested one.
        if response.operation() != operation {
            warn!(
                ?operation,
                response_operation = ?response.operation(),
                "Replacing a TWAIN response for another operation with a failure"
            );
            return Some(TwainResponse::failure(operation));
        }
        Some(response)
    }
}

impl_as_any!(TwainClient);

impl DvcProcessor for TwainClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "TWAIN redirection channel started");
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu: TwainChannelPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed TWAIN channel PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            TwainChannelPdu::ServerReady { version, flags } => {
                // Windows App answers with version 1 whatever the server announces.
                debug!(version, flags, "TWAIN redirection server ready");
                Ok(vec![Box::new(TwainChannelPdu::client_ready())])
            }
            TwainChannelPdu::TwainMessage(frame) => match self.handle_frame(channel_id, &frame) {
                Some(response) => {
                    let pdu = response_pdu(&response).map_err(|error| encode_err!(error))?;
                    Ok(vec![Box::new(pdu)])
                }
                None => Ok(Vec::new()),
            },
            // UNTESTED: a ClientReady PDU sent by the server is ignored without a reply.
            TwainChannelPdu::ClientReady { .. } => {
                warn!("Ignoring a client-originated TWAIN channel PDU received from the server");
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("TWAIN redirection channel closed");
    }
}

impl DvcClientProcessor for TwainClient {}
