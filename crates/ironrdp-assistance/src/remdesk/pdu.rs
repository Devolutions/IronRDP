//! Message codecs for the [MS-RA] session initialization channel.
//!
//! Every Remote Assistance packet starts with a `REMOTEDESKTOP_CHANNELBUFHEADER` followed by the null-terminated UTF-16 name of the
//! channel it is addressed to and `DataLen` bytes of data ([MS-RA] 2.2.1.1, 2.2.1.2).
//! Packets addressed to `RC_CTL` are control messages: their data starts with a 32-bit `msgType` ([MS-RA] 2.2.1.3).
//! The `remdesk` static channel also carries packets for the chat, share control and file transfer channels, which [`RemdeskPdu::Other`] keeps
//! undecoded.
//!
//! [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/

use alloc::string::{String, ToString as _};
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
    unsupported_value_err,
};
use ironrdp_svc::SvcEncode;

use super::CTL_CHANNEL_NAME;

const CHANNEL_BUF_HEADER_SIZE: usize = 4 /* ChannelNameLen */ + 4 /* DataLen */;
const MSG_TYPE_SIZE: usize = 4 /* msgType */;
const RESULT_SIZE: usize = 4 /* result */;
const VERSION_INFO_SIZE: usize = 4 /* versionMajor */ + 4 /* versionMinor */;
const NULL_TERMINATOR_SIZE: usize = 2;

/// Longest channel name a packet header can carry, terminator included ([MS-RA] 2.2.1.2).
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub const MAX_CHANNEL_NAME_LEN: usize = 64;

const REMOTE_CONTROL_DESKTOP: u32 = 1;
const RESULT: u32 = 2;
const AUTHENTICATE: u32 = 3;
const SERVER_ANNOUNCE: u32 = 4;
const DISCONNECT: u32 = 5;
const VERSION_INFO: u32 = 6;
const IS_CONNECTED: u32 = 7;
const VERIFY_PASSWORD: u32 = 8;
const EXPERT_ON_VISTA: u32 = 9;
const RANOVICE_NAME: u32 = 10;
const RAEXPERT_NAME: u32 = 11;
const TOKEN: u32 = 12;

/// Version of the session initialization sequence an expert and a novice run.
///
/// An expert holding a connection string 1 runs version 1 ([MS-RA] 3.3) and one holding a connection string 2 runs version 2 ([MS-RA] 3.5).
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RaProtocolVersion {
    /// The expert answers with `REMOTEDESKTOP_CTL_VERSIONINFO` and `REMOTEDESKTOP_CTL_AUTHENTICATE`, then asks for control with
    /// `REMOTEDESKTOP_CTL_REMOTE_CONTROL_DESKTOP`.
    V1,
    /// The expert answers with `REMOTEDESKTOP_EXPERT_ON_VISTA` and `REMOTEDESKTOP_CTL_VERIFY_PASSWORD`.
    V2,
}

/// Remote Assistance error code carried by a `REMOTEDESKTOP_CTL_RESULT` message, from [MS-RA] 2.2.6.
///
/// Values the specification does not list are kept as received.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RaErrorCode(pub u32);

impl RaErrorCode {
    pub const NO_ERROR: Self = Self(0);
    pub const NO_INFO: Self = Self(1);
    pub const LOCAL_NOT_ERROR: Self = Self(3);
    pub const REMOTE_BY_USER: Self = Self(4);
    pub const BY_SERVER: Self = Self(5);
    pub const DNS_LOOKUP_FAILED: Self = Self(6);
    pub const OUT_OF_MEMORY: Self = Self(7);
    pub const CONNECTION_TIMED_OUT: Self = Self(8);
    pub const SOCKET_CONNECT_FAILED: Self = Self(9);
    pub const HOST_NOT_FOUND: Self = Self(11);
    pub const WINSOCK_SEND_FAILED: Self = Self(12);
    pub const INVALID_IP_ADDR: Self = Self(14);
    pub const SOCKET_RECV_FAILED: Self = Self(15);
    pub const INVALID_ENCRYPTION: Self = Self(18);
    pub const GET_HOST_BY_NAME_FAILED: Self = Self(20);
    pub const LICENSING_FAILED: Self = Self(21);
    pub const ENCRYPTION_ERROR: Self = Self(22);
    pub const DECRYPTION_ERROR: Self = Self(23);
    pub const INVALID_PARAMETER_STRING: Self = Self(24);
    pub const HELP_SESSION_NOT_FOUND: Self = Self(25);
    /// The connection string or password is wrong (version 1).
    pub const INVALID_PASSWORD: Self = Self(26);
    pub const HELP_SESSION_EXPIRED: Self = Self(27);
    pub const CANT_OPEN_RESOLVER: Self = Self(28);
    pub const UNKNOWN_SESSMGR_ERROR: Self = Self(29);
    pub const CANT_FORM_LINK_TO_USER_SESSION: Self = Self(30);
    pub const RC_PROTOCOL_ERROR: Self = Self(32);
    pub const RC_UNKNOWN_ERROR: Self = Self(33);
    pub const INTERNAL_ERROR: Self = Self(34);
    pub const HELPEE_RESPONSE_PENDING: Self = Self(35);
    pub const HELPEE_SAID_YES: Self = Self(36);
    pub const HELPEE_ALREADY_BEING_HELPED: Self = Self(37);
    pub const HELPEE_CONSIDERING_HELP: Self = Self(38);
    pub const HELPEE_NEVER_RESPONDED: Self = Self(40);
    /// The novice declined the request for control.
    pub const HELPEE_SAID_NO: Self = Self(41);
    pub const HELP_SESSION_ACCESS_DENIED: Self = Self(42);
    pub const USER_NOT_FOUND: Self = Self(43);
    pub const SESSMGR_ERROR_NOT_INIT: Self = Self(44);
    pub const SELF_HELP_NOT_SUPPORTED: Self = Self(45);
    /// The peer sent a version other than 1.2 (version 1).
    pub const INCOMPATIBLE_VERSION: Self = Self(47);
    pub const SESSION_NOT_CONNECTED: Self = Self(48);
    pub const SYSTEM_SHUTDOWN: Self = Self(50);
    pub const STOP_LISTEN_BY_USER: Self = Self(51);
    pub const WINSOCK_FAILED: Self = Self(52);
    pub const MISMATCH_PARMS: Self = Self(53);
    /// The connection string or password is wrong (version 2).
    pub const PASSWORDS_DONT_MATCH: Self = Self(61);
    pub const SHADOW_END_BASE: Self = Self(300);
    pub const SHADOW_END_CONFIG_CHANGE: Self = Self(301);
    pub const SHADOW_END_UNKNOWN: Self = Self(302);

    /// Whether the code reports success (`SAFERROR_NOERROR`).
    pub fn is_success(self) -> bool {
        self == Self::NO_ERROR
    }
}

/// Body of a `REMOTEDESKTOP_CTL_VERSIONINFO` message, from [MS-RA] 2.2.1.8.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VersionInfo {
    pub major: u32,
    pub minor: u32,
}

impl VersionInfo {
    /// The only version a version 1 peer accepts, and the one every peer sends: 1.2.
    pub const SUPPORTED: Self = Self { major: 1, minor: 2 };
}

/// Control message addressed to the `RC_CTL` channel, from [MS-RA] 2.2.1.
///
/// String fields are UTF-16 on the wire.
/// [MS-RA] types the bodies of `ExpertOnVista`, `NoviceName`, `ExpertName` and `Token` as `BSTR`, which [MS-DTYP] 2.2.5
/// prefixes with a 4-byte length.
/// FreeRDP's expert sends these bodies without that prefix and its novice ignores them, so they keep their bytes as received,
/// with no prefix added or removed.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
/// [MS-DTYP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-dtyp/
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlPdu {
    /// Expert to novice, version 1: asks to view the novice's desktop ([MS-RA] 2.2.1.9).
    ///
    /// Encoded with a null terminator.
    RemoteControlDesktop { ra_connection_string: String },
    /// Result of a request ([MS-RA] 2.2.1.10).
    Result(RaErrorCode),
    /// Expert to novice, version 1: authenticates with the connection string and the expert blob ([MS-RA] 2.2.1.4).
    ///
    /// Both strings are null-terminated on the wire.
    Authenticate {
        ra_connection_string: String,
        expert_blob: String,
    },
    /// Novice to expert: starts the session initialization sequence ([MS-RA] 2.2.1.7).
    ServerAnnounce,
    /// The sender disconnected ([MS-RA] 2.2.1.5).
    Disconnect,
    /// Remote Desktop Protocol version of the sender ([MS-RA] 2.2.1.8).
    VersionInfo(VersionInfo),
    /// Keep-alive, version 1 ([MS-RA] 2.2.1.6).
    IsConnected,
    /// Expert to novice, version 2: the expert blob ([MS-RA] 2.2.1.11).
    ///
    /// Encoded without a null terminator, as FreeRDP's expert sends it; a received terminator is dropped.
    VerifyPassword { expert_blob: String },
    /// Expert to novice, version 2: the PassStub encrypted with the invitation password ([MS-RA] 2.2.1.12).
    ExpertOnVista { encrypted_password: Vec<u8> },
    /// The novice's name, version 2 ([MS-RA] 2.2.1.13).
    NoviceName { name: Vec<u8> },
    /// The expert's name, version 2 ([MS-RA] 2.2.1.14).
    ExpertName { name: Vec<u8> },
    /// Authorization token, version 3 ([MS-RA] 2.2.1.15).
    Token { token: Vec<u8> },
}

impl CtlPdu {
    const NAME: &'static str = "REMOTEDESKTOP_CTL";

    fn msg_type(&self) -> u32 {
        match self {
            Self::RemoteControlDesktop { .. } => REMOTE_CONTROL_DESKTOP,
            Self::Result(_) => RESULT,
            Self::Authenticate { .. } => AUTHENTICATE,
            Self::ServerAnnounce => SERVER_ANNOUNCE,
            Self::Disconnect => DISCONNECT,
            Self::VersionInfo(_) => VERSION_INFO,
            Self::IsConnected => IS_CONNECTED,
            Self::VerifyPassword { .. } => VERIFY_PASSWORD,
            Self::ExpertOnVista { .. } => EXPERT_ON_VISTA,
            Self::NoviceName { .. } => RANOVICE_NAME,
            Self::ExpertName { .. } => RAEXPERT_NAME,
            Self::Token { .. } => TOKEN,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::RemoteControlDesktop { ra_connection_string } => terminated_utf16_size(ra_connection_string),
            Self::Result(_) => RESULT_SIZE,
            Self::Authenticate {
                ra_connection_string,
                expert_blob,
            } => terminated_utf16_size(ra_connection_string) + terminated_utf16_size(expert_blob),
            Self::ServerAnnounce | Self::Disconnect | Self::IsConnected => 0,
            Self::VersionInfo(_) => VERSION_INFO_SIZE,
            Self::VerifyPassword { expert_blob } => utf16_size(expert_blob),
            Self::ExpertOnVista {
                encrypted_password: bytes,
            }
            | Self::NoviceName { name: bytes }
            | Self::ExpertName { name: bytes }
            | Self::Token { token: bytes } => bytes.len(),
        }
    }

    fn encode_body(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        match self {
            Self::RemoteControlDesktop { ra_connection_string } => {
                write_terminated_utf16(dst, "raConnectionString", ra_connection_string)?;
            }
            Self::Result(result) => dst.write_u32(result.0),
            Self::Authenticate {
                ra_connection_string,
                expert_blob,
            } => {
                write_terminated_utf16(dst, "raConnectionString", ra_connection_string)?;
                write_terminated_utf16(dst, "expertBlob", expert_blob)?;
            }
            Self::ServerAnnounce | Self::Disconnect | Self::IsConnected => {}
            Self::VersionInfo(version) => {
                dst.write_u32(version.major);
                dst.write_u32(version.minor);
            }
            Self::VerifyPassword { expert_blob } => write_utf16(dst, "expertBlob", expert_blob)?,
            Self::ExpertOnVista {
                encrypted_password: bytes,
            }
            | Self::NoviceName { name: bytes }
            | Self::ExpertName { name: bytes }
            | Self::Token { token: bytes } => dst.write_slice(bytes),
        }
        Ok(())
    }

    /// Decodes the data of an `RC_CTL` packet: the message type and its body.
    ///
    /// Bytes past the fixed fields of a message are ignored.
    fn decode_data(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: MSG_TYPE_SIZE);
        let msg_type = src.read_u32();
        let pdu = match msg_type {
            REMOTE_CONTROL_DESKTOP => Self::RemoteControlDesktop {
                ra_connection_string: read_utf16_string(src, "raConnectionString")?,
            },
            RESULT => {
                ensure_size!(ctx: Self::NAME, in: src, size: RESULT_SIZE);
                Self::Result(RaErrorCode(src.read_u32()))
            }
            AUTHENTICATE => {
                let ra_connection_string = read_terminated_utf16_string(src, "raConnectionString")?;
                let expert_blob = read_utf16_string(src, "expertBlob")?;
                Self::Authenticate {
                    ra_connection_string,
                    expert_blob,
                }
            }
            SERVER_ANNOUNCE => Self::ServerAnnounce,
            DISCONNECT => Self::Disconnect,
            VERSION_INFO => {
                ensure_size!(ctx: Self::NAME, in: src, size: VERSION_INFO_SIZE);
                Self::VersionInfo(VersionInfo {
                    major: src.read_u32(),
                    minor: src.read_u32(),
                })
            }
            IS_CONNECTED => Self::IsConnected,
            VERIFY_PASSWORD => Self::VerifyPassword {
                expert_blob: read_utf16_string(src, "expertBlob")?,
            },
            EXPERT_ON_VISTA => Self::ExpertOnVista {
                encrypted_password: src.read_remaining().to_vec(),
            },
            RANOVICE_NAME => Self::NoviceName {
                name: src.read_remaining().to_vec(),
            },
            RAEXPERT_NAME => Self::ExpertName {
                name: src.read_remaining().to_vec(),
            },
            TOKEN => Self::Token {
                token: src.read_remaining().to_vec(),
            },
            _ => return Err(unsupported_value_err!(Self::NAME, "msgType", msg_type.to_string(), in: src)),
        };
        Ok(pdu)
    }
}

/// Packet addressed to a Remote Assistance channel other than `RC_CTL`, such as chat (`70`), share control (`71`) or a file transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherChannelPacket {
    /// Channel name, without its null terminator.
    pub channel_name: String,
    pub data: Vec<u8>,
}

/// Remote Assistance packet as carried by the `remdesk` static virtual channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemdeskPdu {
    /// Session initialization message addressed to `RC_CTL`.
    Ctl(CtlPdu),
    /// Packet addressed to another channel, kept undecoded.
    Other(OtherChannelPacket),
}

impl RemdeskPdu {
    const NAME: &'static str = "REMOTEDESKTOP_PACKET";

    fn channel_name(&self) -> &str {
        match self {
            Self::Ctl(_) => CTL_CHANNEL_NAME,
            Self::Other(packet) => &packet.channel_name,
        }
    }

    fn data_size(&self) -> usize {
        match self {
            Self::Ctl(ctl) => MSG_TYPE_SIZE + ctl.body_size(),
            Self::Other(packet) => packet.data.len(),
        }
    }
}

impl From<CtlPdu> for RemdeskPdu {
    fn from(ctl: CtlPdu) -> Self {
        Self::Ctl(ctl)
    }
}

impl Encode for RemdeskPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());

        let channel_name = self.channel_name();
        let channel_name_len = terminated_utf16_size(channel_name);
        if MAX_CHANNEL_NAME_LEN < channel_name_len {
            return Err(invalid_field_err!(
                Self::NAME,
                "ChannelName",
                "longer than 64 bytes",
                in: dst
            ));
        }

        dst.write_u32(cast_length!(Self::NAME, "ChannelNameLen", channel_name_len, in: dst)?);
        dst.write_u32(cast_length!(Self::NAME, "DataLen", self.data_size(), in: dst)?);
        write_terminated_utf16(dst, "ChannelName", channel_name)?;

        match self {
            Self::Ctl(ctl) => {
                dst.write_u32(ctl.msg_type());
                ctl.encode_body(dst)?;
            }
            Self::Other(packet) => dst.write_slice(&packet.data),
        }

        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        CHANNEL_BUF_HEADER_SIZE + terminated_utf16_size(self.channel_name()) + self.data_size()
    }
}

impl<'de> Decode<'de> for RemdeskPdu {
    /// Decodes one packet; bytes past `DataLen` are ignored.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: CHANNEL_BUF_HEADER_SIZE);
        let channel_name_len: usize = cast_length!(Self::NAME, "ChannelNameLen", src.read_u32(), in: src)?;
        let data_len: usize = cast_length!(Self::NAME, "DataLen", src.read_u32(), in: src)?;

        if MAX_CHANNEL_NAME_LEN < channel_name_len {
            return Err(invalid_field_err!(
                Self::NAME,
                "ChannelNameLen",
                "longer than 64 bytes",
                in: src
            ));
        }
        if !channel_name_len.is_multiple_of(2) {
            return Err(invalid_field_err!(Self::NAME, "ChannelNameLen", "odd UTF-16 length", in: src));
        }

        ensure_size!(ctx: Self::NAME, in: src, size: channel_name_len);
        let channel_name = read_utf16_string(&mut ReadCursor::new(src.read_slice(channel_name_len)), "ChannelName")?;

        ensure_size!(ctx: Self::NAME, in: src, size: data_len);
        let data = src.read_slice(data_len);

        if channel_name == CTL_CHANNEL_NAME {
            Ok(Self::Ctl(CtlPdu::decode_data(&mut ReadCursor::new(data))?))
        } else {
            Ok(Self::Other(OtherChannelPacket {
                channel_name,
                data: data.to_vec(),
            }))
        }
    }
}

impl SvcEncode for RemdeskPdu {}

fn utf16_size(value: &str) -> usize {
    value.encode_utf16().count() * 2
}

fn terminated_utf16_size(value: &str) -> usize {
    utf16_size(value) + NULL_TERMINATOR_SIZE
}

/// Writes `value` without a terminator.
///
/// A null character would end the string early for the receiver, so a string holding one is refused.
fn write_utf16(dst: &mut WriteCursor<'_>, field: &'static str, value: &str) -> EncodeResult<()> {
    if value.contains('\0') {
        return Err(invalid_field_err!(RemdeskPdu::NAME, field, "null character in a string", in: dst));
    }
    for unit in value.encode_utf16() {
        dst.write_u16(unit);
    }
    Ok(())
}

/// Writes `value` and a null terminator.
fn write_terminated_utf16(dst: &mut WriteCursor<'_>, field: &'static str, value: &str) -> EncodeResult<()> {
    write_utf16(dst, field, value)?;
    dst.write_u16(0);
    Ok(())
}

/// Reads UTF-16 code units up to and including a null terminator.
///
/// Returns the string and whether a terminator ended it; without one the string runs to the end of `src`.
fn read_utf16_units(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<(String, bool)> {
    let mut units = Vec::new();
    let mut terminated = false;
    while 2 <= src.len() {
        let unit = src.read_u16();
        if unit == 0 {
            terminated = true;
            break;
        }
        units.push(unit);
    }
    if !terminated && !src.is_empty() {
        return Err(invalid_field_err!(CtlPdu::NAME, field, "odd UTF-16 length", in: src));
    }
    let value =
        String::from_utf16(&units).map_err(|_| invalid_field_err!(CtlPdu::NAME, field, "invalid UTF-16", in: src))?;
    Ok((value, terminated))
}

/// Reads a string ended by a null terminator or by the end of `src`.
fn read_utf16_string(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<String> {
    read_utf16_units(src, field).map(|(value, _)| value)
}

/// Reads a string that must be ended by a null terminator.
fn read_terminated_utf16_string(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<String> {
    let (value, terminated) = read_utf16_units(src, field)?;
    if !terminated {
        return Err(invalid_field_err!(CtlPdu::NAME, field, "missing null terminator", in: src));
    }
    Ok(value)
}
