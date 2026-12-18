//! ShellExecute redirection channel.
//!
//! A session host asks the client to open a URI on the local device, for example a link clicked in a RemoteApp.
//! The client checks the URI against its allow-list, opens it with the local shell, and answers whether it accepted
//! the request.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#shellexecute-redirection

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, decode, ensure_size, impl_as_any,
    invalid_field_err,
};
use ironrdp_dvc::{DvcClientProcessor, DvcEncode, DvcMessage, DvcProcessor};
use ironrdp_pdu::PduResult;
use tracing::{debug, warn};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::ShellExecuteRedirection";

/// The only protocol version Windows App accepts and offers.
pub const PROTOCOL_VERSION_1: u32 = 0x0001_0000;

/// Largest URI, in bytes, a URI request can carry.
pub const MAX_URI_SIZE: usize = 0xFFFE;

// The sizes follow the header and PDU tables of `PROTOCOL.md`, section "ShellExecute redirection", with their field
// names.
const HEADER_SIZE: usize = 2 /* pduType */ + 2 /* written as 0 */ + 4 /* pduLength */;
const READY_SIZE: usize = 4 /* protocolVersion */ + 4 /* protocolFlags */;
const URI_REQUEST_FIXED_SIZE: usize = 4 /* requestId */ + 4 /* cbUri */;
const URI_RESPONSE_SIZE: usize = 4 /* requestId */ + 2 /* status */ + 2 /* reason */;

const PDU_TYPE_SERVER_READY: u16 = 0x0001;
const PDU_TYPE_CLIENT_READY: u16 = 0x0002;
const PDU_TYPE_URI_REQUEST: u16 = 0x0003;
const PDU_TYPE_URI_RESPONSE: u16 = 0x0004;

/// ShellExecute redirection PDU.
///
/// Every PDU starts with a 16-bit type, a 16-bit field Windows App writes as 0 and never reads, and a 32-bit length
/// that counts the whole PDU, header included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellExecutePdu {
    /// Server to client: the server's protocol version and flags.
    ///
    /// The meaning of `flags` was not determined; Windows App only logs it.
    ServerReady { version: u32, flags: u32 },
    /// Client to server: the client's protocol version and flags.
    ClientReady { version: u32, flags: u32 },
    /// Server to client: a URI to open on the client.
    UriRequest(UriRequest),
    /// Client to server: whether the client accepted a URI request.
    UriResponse(UriResponse),
}

/// A session host's request to open a URI on the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriRequest {
    /// Nonzero identifier the response echoes.
    pub request_id: u32,
    /// The URI, sent as UTF-16 without a terminating NUL.
    ///
    /// INVARIANT: not empty, contains no NUL, and encodes to at most [`MAX_URI_SIZE`] bytes of UTF-16.
    pub uri: String,
}

/// The client's answer to a [`UriRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UriResponse {
    /// The identifier of the request being answered.
    pub request_id: u32,
    /// [`Self::STATUS_ACCEPTED`] or [`Self::STATUS_REFUSED`].
    pub status: u16,
    /// Why a request was refused; 0 for an accepted request.
    pub reason: u16,
}

impl UriResponse {
    /// The client accepted the URI and is opening it.
    pub const STATUS_ACCEPTED: u16 = 0;
    /// The client refused the URI.
    pub const STATUS_REFUSED: u16 = 1;

    /// No specific reason: the request was accepted, or the client could not schedule the launch.
    pub const REASON_NONE: u16 = 0;
    /// The client's allow-list does not cover the URI, or the URI is too long to open.
    pub const REASON_NOT_ALLOWED: u16 = 2;
    /// The request was malformed or arrived before a supported server ready PDU.
    pub const REASON_INVALID_REQUEST: u16 = 3;
    /// Too many launches are outstanding on the client.
    pub const REASON_BUSY: u16 = 4;

    /// Creates the response to an accepted request.
    pub fn accepted(request_id: u32) -> Self {
        Self {
            request_id,
            status: Self::STATUS_ACCEPTED,
            reason: Self::REASON_NONE,
        }
    }

    /// Creates the response to a refused request.
    pub fn refused(request_id: u32, reason: u16) -> Self {
        Self {
            request_id,
            status: Self::STATUS_REFUSED,
            reason,
        }
    }
}

impl ShellExecutePdu {
    const NAME: &'static str = "SHELLEXECUTEREDIRECTION_PDU";

    /// Creates the client ready PDU Windows App sends.
    pub fn client_ready() -> Self {
        Self::ClientReady {
            version: PROTOCOL_VERSION_1,
            flags: 0,
        }
    }

    fn pdu_type(&self) -> u16 {
        match self {
            Self::ServerReady { .. } => PDU_TYPE_SERVER_READY,
            Self::ClientReady { .. } => PDU_TYPE_CLIENT_READY,
            Self::UriRequest(_) => PDU_TYPE_URI_REQUEST,
            Self::UriResponse(_) => PDU_TYPE_URI_RESPONSE,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::ServerReady { .. } | Self::ClientReady { .. } => READY_SIZE,
            Self::UriRequest(request) => URI_REQUEST_FIXED_SIZE + utf16_size(&request.uri),
            Self::UriResponse(_) => URI_RESPONSE_SIZE,
        }
    }
}

impl Encode for ShellExecutePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.pdu_type());
        dst.write_u16(0); // Reserved
        dst.write_u32(cast_length!("pduLength", self.size())?);
        match self {
            Self::ServerReady { version, flags } | Self::ClientReady { version, flags } => {
                dst.write_u32(*version);
                dst.write_u32(*flags);
            }
            Self::UriRequest(request) => {
                let uri_size = utf16_size(&request.uri);
                if MAX_URI_SIZE < uri_size {
                    return Err(invalid_field_err!("cbUri", "URI is too long"));
                }
                dst.write_u32(request.request_id);
                dst.write_u32(cast_length!("cbUri", uri_size)?);
                for unit in request.uri.encode_utf16() {
                    dst.write_u16(unit);
                }
            }
            Self::UriResponse(response) => {
                dst.write_u32(response.request_id);
                dst.write_u16(response.status);
                dst.write_u16(response.reason);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + self.body_size()
    }
}

impl<'de> Decode<'de> for ShellExecutePdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like Windows App, the decoder accepts ready PDUs longer than their fields, but requires a URI request's
    /// `pduLength` to match its URI exactly.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let (pdu_type, mut body) = decode_header(src)?;

        match pdu_type {
            PDU_TYPE_SERVER_READY | PDU_TYPE_CLIENT_READY => {
                ensure_size!(ctx: Self::NAME, in: body, size: READY_SIZE);
                let version = body.read_u32();
                let flags = body.read_u32();
                Ok(if pdu_type == PDU_TYPE_SERVER_READY {
                    Self::ServerReady { version, flags }
                } else {
                    Self::ClientReady { version, flags }
                })
            }
            PDU_TYPE_URI_REQUEST => decode_uri_request(&mut body).map(Self::UriRequest),
            PDU_TYPE_URI_RESPONSE => {
                ensure_size!(ctx: Self::NAME, in: body, size: URI_RESPONSE_SIZE);
                Ok(Self::UriResponse(UriResponse {
                    request_id: body.read_u32(),
                    status: body.read_u16(),
                    reason: body.read_u16(),
                }))
            }
            _ => Err(invalid_field_err!(
                Self::NAME,
                "pduType",
                "unknown ShellExecute redirection PDU type",
                in: src
            )),
        }
    }
}

impl DvcEncode for ShellExecutePdu {}

/// Decodes the header and returns the PDU type and a cursor over the rest of the PDU.
///
/// Consumes exactly `pduLength` bytes from `src`.
fn decode_header<'de>(src: &mut ReadCursor<'de>) -> DecodeResult<(u16, ReadCursor<'de>)> {
    ensure_size!(ctx: ShellExecutePdu::NAME, in: src, size: HEADER_SIZE);
    let pdu_type = src.read_u16();
    let _reserved = src.read_u16();
    let pdu_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
    let Some(body) = crate::rest_of(src, pdu_length, HEADER_SIZE) else {
        return Err(invalid_field_err!(
            ShellExecutePdu::NAME,
            "pduLength",
            "PDU length does not fit its payload",
            in: src
        ));
    };
    Ok((pdu_type, ReadCursor::new(body)))
}

/// Decodes a URI request body, rejecting what Windows App answers as malformed.
fn decode_uri_request(body: &mut ReadCursor<'_>) -> DecodeResult<UriRequest> {
    const CTX: &str = "SHELLEXECUTEREDIRECTION_URI_REQUEST";

    ensure_size!(ctx: CTX, in: body, size: URI_REQUEST_FIXED_SIZE);
    let request_id = body.read_u32();
    let uri_size = usize::try_from(body.read_u32()).unwrap_or(usize::MAX);
    if request_id == 0 {
        return Err(invalid_field_err!(CTX, "requestId", "request ID is zero", in: body));
    }
    if !(0 < uri_size && uri_size <= MAX_URI_SIZE && uri_size % 2 == 0) {
        return Err(invalid_field_err!(CTX, "cbUri", "invalid URI size", in: body));
    }
    if uri_size != body.len() {
        return Err(invalid_field_err!(
            CTX,
            "pduLength",
            "PDU length does not match the URI size",
            in: body
        ));
    }
    let units = body
        .read_slice(uri_size)
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
    let mut uri = String::with_capacity(uri_size / 2);
    for character in char::decode_utf16(units) {
        match character {
            Ok('\0') => return Err(invalid_field_err!(CTX, "uri", "URI contains a NUL character", in: body)),
            Ok(character) => uri.push(character),
            Err(_) => return Err(invalid_field_err!(CTX, "uri", "URI is not valid UTF-16", in: body)),
        }
    }
    Ok(UriRequest { request_id, uri })
}

/// Size of `value` in UTF-16, in bytes: two per code unit.
fn utf16_size(value: &str) -> usize {
    value.encode_utf16().count() * 2
}

/// What the client does with a URI request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriDecision {
    /// The client opens the URI.
    ///
    /// Windows App answers before the shell runs, so a launch that fails afterwards is not reported to the server.
    Launch,
    /// The client's allow-list does not cover the URI, or the URI is too long to open.
    NotAllowed,
    /// Too many launches are outstanding on the client.
    Busy,
    /// The client could not schedule the launch.
    Failed,
}

impl UriDecision {
    fn response(self, request_id: u32) -> UriResponse {
        match self {
            Self::Launch => UriResponse::accepted(request_id),
            Self::NotAllowed => UriResponse::refused(request_id, UriResponse::REASON_NOT_ALLOWED),
            Self::Busy => UriResponse::refused(request_id, UriResponse::REASON_BUSY),
            Self::Failed => UriResponse::refused(request_id, UriResponse::REASON_NONE),
        }
    }
}

/// Host behavior for URI requests.
///
/// The processor calls it from the session loop, so it must return promptly and open the URI asynchronously.
pub trait ShellExecuteHandler: Send {
    /// The session host asks to open `uri` on the client.
    ///
    /// The handler enforces the client's allow-list: Windows App opens only URIs its allow-list covers, and treats
    /// an empty allow-list as the channel being off.
    /// Windows App opens an accepted URI with `ShellExecuteW` and the `open` verb, from the system directory.
    fn uri_requested(&mut self, request_id: u32, uri: &str) -> UriDecision;
}

/// Client processor for `Microsoft::Windows::RDS::ShellExecuteRedirection`.
pub struct ShellExecuteClient {
    handler: Box<dyn ShellExecuteHandler>,
    /// Whether a server ready PDU with a supported version arrived on the current channel.
    server_ready: bool,
}

impl core::fmt::Debug for ShellExecuteClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ShellExecuteClient")
            .field("server_ready", &self.server_ready)
            .finish_non_exhaustive()
    }
}

impl ShellExecuteClient {
    pub fn new(handler: Box<dyn ShellExecuteHandler>) -> Self {
        Self {
            handler,
            server_ready: false,
        }
    }

    fn handle_uri_request(&mut self, request: &UriRequest) -> UriResponse {
        if !self.server_ready {
            warn!(
                request_id = request.request_id,
                "Refusing a URI request that arrived before a supported server ready PDU"
            );
            return UriResponse::refused(request.request_id, UriResponse::REASON_INVALID_REQUEST);
        }
        let decision = self.handler.uri_requested(request.request_id, &request.uri);
        debug!(request_id = request.request_id, ?decision, "Answered URI request");
        decision.response(request.request_id)
    }
}

impl_as_any!(ShellExecuteClient);

impl DvcProcessor for ShellExecuteClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!(channel_id, "ShellExecute redirection channel started");
        self.server_ready = false;
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu_type = match decode_header(&mut ReadCursor::new(payload)) {
            Ok((pdu_type, _)) => pdu_type,
            Err(error) => {
                warn!(%error, "Dropping a ShellExecute redirection PDU with a malformed header");
                return Ok(Vec::new());
            }
        };

        let pdu: ShellExecutePdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) if pdu_type == PDU_TYPE_URI_REQUEST => {
                // Windows App answers a malformed request, echoing the request ID when the PDU is long enough to hold it.
                let request_id = payload
                    .get(HEADER_SIZE..HEADER_SIZE + 4)
                    .filter(|_| HEADER_SIZE + URI_REQUEST_FIXED_SIZE <= payload.len())
                    .map_or(0, |id| u32::from_le_bytes([id[0], id[1], id[2], id[3]]));
                warn!(%error, request_id, "Refusing a malformed URI request");
                let response = UriResponse::refused(request_id, UriResponse::REASON_INVALID_REQUEST);
                return Ok(vec![Box::new(ShellExecutePdu::UriResponse(response))]);
            }
            Err(error) => {
                warn!(%error, "Ignoring malformed ShellExecute redirection PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            ShellExecutePdu::ServerReady { version, flags } => {
                if version != PROTOCOL_VERSION_1 {
                    // Windows App neither answers nor accepts URI requests until a supported server ready arrives.
                    warn!(
                        version,
                        "Ignoring a server ready PDU with an unsupported protocol version"
                    );
                    return Ok(Vec::new());
                }
                debug!(version, flags, "ShellExecute redirection server ready");
                self.server_ready = true;
                Ok(vec![Box::new(ShellExecutePdu::client_ready())])
            }
            ShellExecutePdu::UriRequest(request) => {
                let response = self.handle_uri_request(&request);
                Ok(vec![Box::new(ShellExecutePdu::UriResponse(response))])
            }
            ShellExecutePdu::ClientReady { .. } | ShellExecutePdu::UriResponse(_) => {
                warn!("Ignoring a client-originated ShellExecute redirection PDU received from the server");
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        debug!("ShellExecute redirection channel closed");
        self.server_ready = false;
    }
}

impl DvcClientProcessor for ShellExecuteClient {}
