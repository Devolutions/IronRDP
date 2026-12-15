//! Named pipe redirection PDUs.
//!
//! No Microsoft Open Specification documents this channel.
//! The layouts follow the Windows App 2.0.1747.0 client, which reads every field little-endian after a common header;
//! [`PROTOCOL.md`] describes each layout and rule.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#named-pipe-redirection

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Size of the common header: a 16-bit type and a 32-bit length that counts the whole PDU (`PROTOCOL.md`, section
/// "Named pipe redirection", Header).
pub(crate) const HEADER_SIZE: usize = PDU_LENGTH_OFFSET + 4 /* pduLength */;

/// Offset of `pduLength`, after the 16-bit `pduType`.
const PDU_LENGTH_OFFSET: usize = 2 /* pduType */;

/// Returns the `pduLength` a PDU declares, or `None` for a buffer shorter than the header.
///
/// The decoder accepts a PDU followed by more data; Windows App also requires the length to match the received
/// buffer exactly, which the client checks with this.
pub(crate) fn declared_length(payload: &[u8]) -> Option<u32> {
    let field = payload.get(PDU_LENGTH_OFFSET..HEADER_SIZE)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

const PDU_TYPE_SERVER_READY: u16 = 0x0001;
const PDU_TYPE_CLIENT_READY: u16 = 0x0002;
const PDU_TYPE_INITIALIZE: u16 = 0x0003;
const PDU_TYPE_OPEN_PIPE: u16 = 0x0004;
const PDU_TYPE_OPEN_PIPE_RESULT: u16 = 0x0005;
const PDU_TYPE_CLOSE_PIPE: u16 = 0x0006;
const PDU_TYPE_CONNECTED: u16 = 0x0007;
const PDU_TYPE_DISCONNECTED: u16 = 0x0008;
const PDU_TYPE_MESSAGE: u16 = 0x0009;

const READY_BODY_SIZE: usize = 4 /* Version */ + 4 /* Flags */;
const INITIALIZE_BODY_SIZE: usize = 16 /* Fixed */ + 16 /* MachineId */;
const OPEN_PIPE_FIXED_SIZE: usize = 2 /* PipeId */ + 4 /* TargetProcessId */ + 2 /* PipeNameLength */;
const OPEN_PIPE_RESULT_BODY_SIZE: usize = 2 /* PipeId */ + 4 /* HResult */;
const PIPE_ID_SIZE: usize = 2 /* PipeId */;
const MESSAGE_FIXED_SIZE: usize = 2 /* PipeId */ + 2 /* MessageSize */;

/// Smallest `pduLength` Windows App accepts for a message PDU: the fixed fields and at least one data byte.
const MESSAGE_MIN_PDU_LENGTH: usize = HEADER_SIZE + MESSAGE_FIXED_SIZE + 1;

/// Largest message payload, bounded by the 16-bit size field.
pub const MAX_MESSAGE_SIZE: usize = 0xFFFF;

/// Largest pipe name, in UTF-16 code units without a terminator.
///
/// Windows App copies the name into a 257-unit buffer, so 256 units are left once it adds the terminator.
pub const MAX_PIPE_NAME_LENGTH: usize = 256;

/// Value Windows App always sends in the first 16 bytes of the initialize PDU.
///
/// Read as a GUID it is `{33AAE2EA-08B3-44F2-85E3-D8C470F50393}`; the client sends it unchanged and its meaning is not known.
pub const INITIALIZE_FIXED_FIELD: [u8; 16] = [
    0xEA, 0xE2, 0xAA, 0x33, 0xB3, 0x08, 0xF2, 0x44, 0x85, 0xE3, 0xD8, 0xC4, 0x70, 0xF5, 0x03, 0x93,
];

/// Protocol version the Windows App client implements.
pub const PROTOCOL_VERSION_1: u32 = 1;

/// Identifier the client assigns to a shared pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PipeId(pub u16);

/// Name of a pipe the client shares, without the `\\.\pipe\` prefix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PipeName(
    /// INVARIANT: contains no NUL character and encodes to at most `MAX_PIPE_NAME_LENGTH` UTF-16 code units.
    String,
);

impl PipeName {
    pub fn new(name: String) -> EncodeResult<Self> {
        if name.contains('\0') {
            return Err(invalid_field_err!("pipeName", "pipe name contains a NUL character"));
        }
        if name.encode_utf16().count() > MAX_PIPE_NAME_LENGTH {
            return Err(invalid_field_err!(
                "pipeName",
                "pipe name is longer than 256 UTF-16 code units"
            ));
        }

        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn utf16_len(&self) -> usize {
        self.0.encode_utf16().count()
    }
}

/// Named pipe redirection PDU.
///
/// Every PDU starts with a 16-bit type and a 32-bit length that counts the whole PDU, header included.
/// See [the named pipe section of `PROTOCOL.md`][pdus].
///
/// [pdus]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#named-pipe-redirection
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedPipePdu {
    /// Server to client: the server's protocol version and flags.
    ///
    /// Version 0 disables the channel.
    ServerReady { version: u32, flags: u32 },
    /// Client to server: the negotiated protocol version and flags, sent in answer to the server ready PDU.
    ClientReady { version: u32, flags: u32 },
    /// Client to server: sets up cross-machine UI Automation with a client machine identifier.
    Initialize { fixed: [u8; 16], machine_id: [u8; 16] },
    /// Client to server: shares a client pipe with the session.
    OpenPipe {
        pipe_id: PipeId,
        target_process_id: u32,
        pipe_name: PipeName,
    },
    /// Server to client: the HRESULT of an open pipe request.
    OpenPipeResult { pipe_id: PipeId, hresult: u32 },
    /// Client to server: the client stopped sharing a pipe or lost its local end.
    ClosePipe { pipe_id: PipeId },
    /// Server to client: a session process connected to a shared pipe.
    Connected { pipe_id: PipeId },
    /// Server to client: the session end of a shared pipe disconnected.
    Disconnected { pipe_id: PipeId },
    /// Either direction: one pipe message.
    Message { pipe_id: PipeId, data: Vec<u8> },
}

impl NamedPipePdu {
    const NAME: &'static str = "RDPNAMEDPIPE_PDU";

    fn pdu_type(&self) -> u16 {
        match self {
            Self::ServerReady { .. } => PDU_TYPE_SERVER_READY,
            Self::ClientReady { .. } => PDU_TYPE_CLIENT_READY,
            Self::Initialize { .. } => PDU_TYPE_INITIALIZE,
            Self::OpenPipe { .. } => PDU_TYPE_OPEN_PIPE,
            Self::OpenPipeResult { .. } => PDU_TYPE_OPEN_PIPE_RESULT,
            Self::ClosePipe { .. } => PDU_TYPE_CLOSE_PIPE,
            Self::Connected { .. } => PDU_TYPE_CONNECTED,
            Self::Disconnected { .. } => PDU_TYPE_DISCONNECTED,
            Self::Message { .. } => PDU_TYPE_MESSAGE,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::ServerReady { .. } | Self::ClientReady { .. } => READY_BODY_SIZE,
            Self::Initialize { .. } => INITIALIZE_BODY_SIZE,
            Self::OpenPipe { pipe_name, .. } => OPEN_PIPE_FIXED_SIZE + pipe_name.utf16_len() * 2,
            Self::OpenPipeResult { .. } => OPEN_PIPE_RESULT_BODY_SIZE,
            Self::ClosePipe { .. } | Self::Connected { .. } | Self::Disconnected { .. } => PIPE_ID_SIZE,
            Self::Message { data, .. } => MESSAGE_FIXED_SIZE + data.len(),
        }
    }
}

impl Encode for NamedPipePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.pdu_type());
        dst.write_u32(cast_length!("pduLength", self.size())?);
        match self {
            Self::ServerReady { version, flags } | Self::ClientReady { version, flags } => {
                dst.write_u32(*version);
                dst.write_u32(*flags);
            }
            Self::Initialize { fixed, machine_id } => {
                dst.write_slice(fixed);
                dst.write_slice(machine_id);
            }
            Self::OpenPipe {
                pipe_id,
                target_process_id,
                pipe_name,
            } => {
                dst.write_u16(pipe_id.0);
                dst.write_u32(*target_process_id);
                dst.write_u16(cast_length!("pipeNameLength", pipe_name.utf16_len())?);
                for unit in pipe_name.as_str().encode_utf16() {
                    dst.write_u16(unit);
                }
            }
            Self::OpenPipeResult { pipe_id, hresult } => {
                dst.write_u16(pipe_id.0);
                dst.write_u32(*hresult);
            }
            Self::ClosePipe { pipe_id } | Self::Connected { pipe_id } | Self::Disconnected { pipe_id } => {
                dst.write_u16(pipe_id.0);
            }
            Self::Message { pipe_id, data } => {
                // A message PDU is at least 11 bytes long, so it carries at least one byte.
                if data.is_empty() {
                    return Err(invalid_field_err!("messageSize", "named pipe message carries no data"));
                }
                dst.write_u16(pipe_id.0);
                dst.write_u16(cast_length!("messageSize", data.len())?);
                dst.write_slice(data);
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

impl<'de> Decode<'de> for NamedPipePdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like Windows App, the decoder checks each PDU type against a minimum length and ignores bytes past the
    /// fields it knows.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: HEADER_SIZE);
        let pdu_type = src.read_u16();
        let pdu_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        if !(HEADER_SIZE <= pdu_length && pdu_length - HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                "pduLength",
                "named pipe PDU length does not fit its payload",
                in: src
            ));
        }
        let mut body = ReadCursor::new(src.read_slice(pdu_length - HEADER_SIZE));

        let pdu = match pdu_type {
            PDU_TYPE_SERVER_READY | PDU_TYPE_CLIENT_READY => {
                ensure_size!(in: body, size: READY_BODY_SIZE);
                let version = body.read_u32();
                let flags = body.read_u32();
                if pdu_type == PDU_TYPE_SERVER_READY {
                    Self::ServerReady { version, flags }
                } else {
                    Self::ClientReady { version, flags }
                }
            }
            PDU_TYPE_INITIALIZE => {
                ensure_size!(in: body, size: INITIALIZE_BODY_SIZE);
                Self::Initialize {
                    fixed: body.read_array(),
                    machine_id: body.read_array(),
                }
            }
            PDU_TYPE_OPEN_PIPE => {
                ensure_size!(in: body, size: OPEN_PIPE_FIXED_SIZE);
                let pipe_id = PipeId(body.read_u16());
                let target_process_id = body.read_u32();
                let name_length = usize::from(body.read_u16());
                if name_length > MAX_PIPE_NAME_LENGTH {
                    return Err(invalid_field_err!(
                        "pipeNameLength",
                        "pipe name is longer than 256 UTF-16 code units",
                        in: body
                    ));
                }
                ensure_size!(in: body, size: name_length * 2);
                let units = body
                    .read_slice(name_length * 2)
                    .chunks_exact(2)
                    .map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
                let name = char::decode_utf16(units)
                    .collect::<Result<String, _>>()
                    .map_err(|_| invalid_field_err!("pipeName", "pipe name is not valid UTF-16", in: body))?;
                if name.contains('\0') {
                    return Err(invalid_field_err!("pipeName", "pipe name contains a NUL character", in: body));
                }
                // The NUL check and the length check above uphold the PipeName invariant.
                Self::OpenPipe {
                    pipe_id,
                    target_process_id,
                    pipe_name: PipeName(name),
                }
            }
            PDU_TYPE_OPEN_PIPE_RESULT => {
                ensure_size!(in: body, size: OPEN_PIPE_RESULT_BODY_SIZE);
                Self::OpenPipeResult {
                    pipe_id: PipeId(body.read_u16()),
                    hresult: body.read_u32(),
                }
            }
            PDU_TYPE_CLOSE_PIPE | PDU_TYPE_CONNECTED | PDU_TYPE_DISCONNECTED => {
                ensure_size!(in: body, size: PIPE_ID_SIZE);
                let pipe_id = PipeId(body.read_u16());
                match pdu_type {
                    PDU_TYPE_CLOSE_PIPE => Self::ClosePipe { pipe_id },
                    PDU_TYPE_CONNECTED => Self::Connected { pipe_id },
                    _ => Self::Disconnected { pipe_id },
                }
            }
            PDU_TYPE_MESSAGE => {
                if pdu_length < MESSAGE_MIN_PDU_LENGTH {
                    return Err(invalid_field_err!(
                        "pduLength",
                        "named pipe message PDU is shorter than 11 bytes",
                        in: src
                    ));
                }
                let pipe_id = PipeId(body.read_u16());
                let message_size = usize::from(body.read_u16());
                ensure_size!(in: body, size: message_size);
                Self::Message {
                    pipe_id,
                    data: body.read_slice(message_size).to_vec(),
                }
            }
            _ => {
                return Err(invalid_field_err!("pduType", "unknown named pipe PDU type", in: src));
            }
        };

        Ok(pdu)
    }
}

impl DvcEncode for NamedPipePdu {}
