//! Remote Assistance invitations (`.msrcincident` files) and the secrets derived from them, as described in [MS-RAI] 2.2 and 6.
//!
//! An invitation is an XML document whose `UPLOADINFO/UPLOADDATA` element carries the connection ticket and the PassStub.
//! A first-type invitation holds a connection string 1 in `RCTICKET`.
//! A second-type invitation also holds `LHTICKET`, a connection string 2 encrypted with the invitation password.
//! The expert proves it knows the password by sending the PassStub encrypted with it.
//!
//! The parser follows FreeRDP's `freerdp_assistance_parse_file_buffer` and accepts the same documents, including a bare connection string 2
//! (`<E>...</E>`) in place of a file.
//! It reads text only: loading the file is left to the caller.
//!
//! [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/

use alloc::borrow::ToOwned as _;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt;

use crate::crypto;

/// Protocol version that a connection string 1 must start with.
const CONNECTION_STRING1_VERSION: &str = "65538";
/// Protocol type that a connection string 1 must carry (RDP).
const CONNECTION_STRING1_PROTOCOL: &str = "1";
const PASS_STUB_LENGTH_SIZE: usize = 4;

/// Error from parsing an invitation or using its secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvitationError {
    /// The document is not well-formed enough to read.
    MalformedXml(&'static str),
    /// A required element is absent.
    MissingElement(&'static str),
    /// A required attribute is absent.
    MissingAttribute(&'static str),
    /// An attribute holds a value that cannot be used.
    InvalidAttribute(&'static str),
    /// The connection string 1 (`RCTICKET`) is malformed.
    InvalidConnectionString1(&'static str),
    /// The connection string 2 is malformed.
    InvalidConnectionString2(&'static str),
    /// The invitation is encrypted and no password was given.
    PasswordRequired,
    /// Hexadecimal data holds a non-hexadecimal digit or an odd number of digits.
    InvalidHex,
    /// Decryption failed, usually because the password is wrong.
    DecryptionFailed,
    /// The text is neither valid UTF-8 nor valid UTF-16.
    InvalidEncoding,
    /// An expert blob is malformed.
    InvalidExpertBlob(&'static str),
}

impl fmt::Display for InvitationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedXml(reason) => write!(f, "malformed invitation XML: {reason}"),
            Self::MissingElement(name) => write!(f, "missing invitation element {name}"),
            Self::MissingAttribute(name) => write!(f, "missing invitation attribute {name}"),
            Self::InvalidAttribute(name) => write!(f, "invalid invitation attribute {name}"),
            Self::InvalidConnectionString1(reason) => write!(f, "invalid connection string 1: {reason}"),
            Self::InvalidConnectionString2(reason) => write!(f, "invalid connection string 2: {reason}"),
            Self::PasswordRequired => write!(f, "the invitation requires a password"),
            Self::InvalidHex => write!(f, "invalid hexadecimal data"),
            Self::DecryptionFailed => write!(f, "decryption failed"),
            Self::InvalidEncoding => write!(f, "invalid text encoding"),
            Self::InvalidExpertBlob(reason) => write!(f, "invalid expert blob: {reason}"),
        }
    }
}

impl core::error::Error for InvitationError {}

/// Result type of this module.
pub type InvitationResult<T> = Result<T, InvitationError>;

/// Network address of the novice's machine, from a connection string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MachineAddress {
    /// Host name, IPv4 address or IPv6 address (possibly with a `%` zone index).
    pub host: String,
    pub port: u16,
}

/// WebSocket listener of the novice's machine, from a connection string 2.
///
/// The listener gives its full URI in `U` instead of a port in `P`, and still includes the server name `N`
/// ([MS-RAI] 2.2.2).
///
/// [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WebSocketListener {
    /// Server name (`N`), when the listener gives one.
    pub host: Option<String>,
    /// Full URI (`U`).
    pub uri: String,
}

/// Kind of document an [`Invitation`] was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InvitationKind {
    /// Invitation whose ticket is the connection string 1 in `RCTICKET`.
    Type1,
    /// Invitation whose `LHTICKET` holds an encrypted connection string 2.
    Type2,
    /// A bare connection string 2, as obtained from `IRASrv` ([MS-RAI] 3.4).
    ///
    /// [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
    ConnectionString2,
}

/// Parsed Remote Assistance invitation.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    pub kind: InvitationKind,
    /// `USERNAME`: the novice's user name.
    pub username: Option<String>,
    /// `RCTICKET`: the connection string 1.
    pub rc_ticket: Option<String>,
    /// `RCTICKETENCRYPTED`: whether the expert must prove knowledge of the password.
    pub rc_ticket_encrypted: bool,
    /// `LHTICKET`: the encrypted connection string 2, in hexadecimal.
    pub lh_ticket: Option<String>,
    /// `PassStub`: the secret the expert encrypts with the password.
    pub pass_stub: Option<String>,
    /// `DtStart`: creation time, in seconds since the Unix epoch.
    pub dt_start: Option<u32>,
    /// `DtLength`: validity period, in minutes.
    pub dt_length: Option<u32>,
    /// `L`: whether the novice asked for a low-speed connection.
    pub low_speed: bool,
    /// The decrypted `LHTICKET`, or the bare connection string 2.
    pub connection_string2: Option<String>,
    /// `RASessionID`: the help session identifier.
    pub ra_session_id: String,
    /// `RASpecificParams`: for a connection string 1, its protocol-specific parameters; for a connection string 2, the key hash (`KH`).
    pub ra_specific_params: Option<String>,
    /// The second key hash (`KH2`) of a connection string 2.
    pub ra_specific_params2: Option<String>,
    /// Addresses of the novice's machine, in the order listed.
    pub addresses: Vec<MachineAddress>,
    /// WebSocket listeners of a connection string 2, in the order listed.
    pub websocket_listeners: Vec<WebSocketListener>,
}

impl fmt::Debug for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The tickets, the PassStub and the session identifier are secrets, as for `RemdeskClientConfig`.
        f.debug_struct("Invitation")
            .field("kind", &self.kind)
            .field("username", &self.username)
            .field("rc_ticket_encrypted", &self.rc_ticket_encrypted)
            .field("dt_start", &self.dt_start)
            .field("dt_length", &self.dt_length)
            .field("low_speed", &self.low_speed)
            .field("ra_specific_params", &self.ra_specific_params)
            .field("ra_specific_params2", &self.ra_specific_params2)
            .field("addresses", &self.addresses)
            .field("websocket_listeners", &self.websocket_listeners)
            .finish_non_exhaustive()
    }
}

impl Invitation {
    /// Parses an invitation document.
    ///
    /// `password` decrypts the `LHTICKET` of a second-type invitation and is not needed otherwise.
    pub fn parse(document: &str, password: Option<&str>) -> InvitationResult<Self> {
        let document = document.trim_end_matches('\0');

        if let Some(upload_info) = find_element(document, "UPLOADINFO")? {
            return Self::parse_upload_info(&upload_info, password);
        }

        let e = find_element(document, "E")?.ok_or(InvitationError::MissingElement("UPLOADINFO"))?;
        let mut invitation = Self::empty(InvitationKind::ConnectionString2);
        invitation.set_connection_string2(e.raw.to_owned())?;
        Ok(invitation)
    }

    /// Parses `connection_string2` and fills in the fields it gives.
    fn set_connection_string2(&mut self, connection_string2: String) -> InvitationResult<()> {
        let parsed = ConnectionString2::parse(&connection_string2)?;
        self.connection_string2 = Some(connection_string2);
        self.ra_session_id = parsed.session_id;
        self.ra_specific_params = parsed.key_hash;
        self.ra_specific_params2 = parsed.key_hash2;
        self.addresses = parsed.addresses;
        self.websocket_listeners = parsed.websocket_listeners;
        Ok(())
    }

    /// An invitation of `kind` whose other fields are empty, for the parsers to fill in.
    fn empty(kind: InvitationKind) -> Self {
        Self {
            kind,
            username: None,
            rc_ticket: None,
            rc_ticket_encrypted: false,
            lh_ticket: None,
            pass_stub: None,
            dt_start: None,
            dt_length: None,
            low_speed: false,
            connection_string2: None,
            ra_session_id: String::new(),
            ra_specific_params: None,
            ra_specific_params2: None,
            addresses: Vec::new(),
            websocket_listeners: Vec::new(),
        }
    }

    /// Parses an invitation file's bytes, which Windows writes as UTF-16LE with a byte order mark.
    ///
    /// UTF-8 (with or without a byte order mark) and UTF-16 without a byte order mark are accepted too.
    pub fn parse_bytes(document: &[u8], password: Option<&str>) -> InvitationResult<Self> {
        Self::parse(&decode_text(document)?, password)
    }

    fn parse_upload_info(upload_info: &Element<'_>, password: Option<&str>) -> InvitationResult<Self> {
        let info_attributes = parse_attributes(upload_info.attributes)?;
        match attribute(&info_attributes, "TYPE") {
            Some("Escalated") => {}
            Some(_) => return Err(InvitationError::InvalidAttribute("TYPE")),
            None => return Err(InvitationError::MissingAttribute("TYPE")),
        }

        let content = upload_info.content.unwrap_or_default();
        let upload_data = find_element(content, "UPLOADDATA")?.ok_or(InvitationError::MissingElement("UPLOADDATA"))?;
        let attributes = parse_attributes(upload_data.attributes)?;

        let owned = |name: &str| attribute(&attributes, name).map(str::to_owned);
        let flag = |name: &str| attribute(&attributes, name) == Some("1");
        let number = |name: &'static str| {
            attribute(&attributes, name)
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map_err(|_| InvitationError::InvalidAttribute(name))
                })
                .transpose()
        };

        let lh_ticket = owned("LHTICKET");
        let rc_ticket = owned("RCTICKET");

        let kind = if lh_ticket.is_some() {
            InvitationKind::Type2
        } else {
            InvitationKind::Type1
        };
        let mut invitation = Self {
            username: owned("USERNAME"),
            rc_ticket,
            rc_ticket_encrypted: flag("RCTICKETENCRYPTED"),
            lh_ticket,
            pass_stub: owned("PassStub"),
            dt_start: number("DtStart")?,
            dt_length: number("DtLength")?,
            low_speed: flag("L"),
            ..Self::empty(kind)
        };

        if let Some(lh_ticket) = &invitation.lh_ticket {
            let password = password.ok_or(InvitationError::PasswordRequired)?;
            let connection_string2 = decrypt_lh_ticket(password, &hex_decode(lh_ticket)?)?;
            invitation.set_connection_string2(connection_string2)?;
        } else {
            let rc_ticket = invitation
                .rc_ticket
                .as_deref()
                .ok_or(InvitationError::MissingAttribute("RCTICKET"))?;
            let parsed = ConnectionString1::parse(rc_ticket)?;
            invitation.ra_session_id = parsed.session_id;
            invitation.ra_specific_params = Some(parsed.specific_params);
            invitation.addresses = parsed.addresses;
        }

        Ok(invitation)
    }

    /// The connection string an expert presents to the novice: `RCTICKET` when present, the connection string 2 otherwise.
    ///
    /// This is the string FreeRDP uses as its Remote Assistance ticket.
    pub fn ra_connection_string(&self) -> Option<&str> {
        self.rc_ticket.as_deref().or(self.connection_string2.as_deref())
    }

    /// The protocol version an expert runs with this invitation ([MS-RA] 3.5.5).
    ///
    /// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
    pub fn protocol_version(&self) -> crate::remdesk::RaProtocolVersion {
        match self.kind {
            InvitationKind::Type1 => crate::remdesk::RaProtocolVersion::V1,
            InvitationKind::Type2 | InvitationKind::ConnectionString2 => crate::remdesk::RaProtocolVersion::V2,
        }
    }

    /// The PassStub encrypted with `password`, which proves to the novice that the expert knows the password.
    ///
    /// Returns `None` when the invitation has no PassStub.
    pub fn encrypted_pass_stub(&self, password: &str) -> Option<Vec<u8>> {
        self.pass_stub
            .as_deref()
            .map(|pass_stub| encrypt_pass_stub(password, pass_stub))
    }
}

/// Parsed connection string 1 ([MS-RAI] 2.2.1).
///
/// The format is `<ProtocolVersion>,<protocolType>,<machineAddressList>,<assistantAccountPwd>,<RASessionID>,<RASessionName>,<RASessionPwd>,<protocolSpecificParms>`.
///
/// [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionString1 {
    pub addresses: Vec<MachineAddress>,
    pub session_id: String,
    pub specific_params: String,
}

impl ConnectionString1 {
    /// Parses a connection string 1, accepting only the values FreeRDP accepts: version `65538`, protocol `1` and `*` in the unused fields.
    pub fn parse(value: &str) -> InvitationResult<Self> {
        let fields: Vec<&str> = value.split(',').collect();
        let [
            version,
            protocol,
            address_list,
            account_password,
            session_id,
            session_name,
            session_password,
            specific_params,
        ] = fields[..]
        else {
            return Err(InvitationError::InvalidConnectionString1("expected 8 fields"));
        };

        if version != CONNECTION_STRING1_VERSION {
            return Err(InvitationError::InvalidConnectionString1(
                "unsupported protocol version",
            ));
        }
        if protocol != CONNECTION_STRING1_PROTOCOL {
            return Err(InvitationError::InvalidConnectionString1("unsupported protocol type"));
        }
        if account_password != "*" || session_name != "*" || session_password != "*" {
            return Err(InvitationError::InvalidConnectionString1(
                "unexpected value in an unused field",
            ));
        }

        let addresses = address_list
            .split(';')
            .filter(|entry| !entry.is_empty())
            .map(parse_host_port)
            .collect::<InvitationResult<Vec<_>>>()?;

        Ok(Self {
            addresses,
            session_id: session_id.to_owned(),
            specific_params: specific_params.to_owned(),
        })
    }
}

/// Parsed connection string 2 ([MS-RAI] 2.2.2).
///
/// The string is an XML fragment: `<E><A KH=".." ID=".."/><C><T ID=".." SID=".."><L P=".." N=".."/>...</T></C></E>`.
///
/// [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionString2 {
    /// `ID` of the `A` node: the help session identifier.
    pub session_id: String,
    /// `KH` of the `A` node: the hash of the novice's server public key.
    pub key_hash: Option<String>,
    /// `KH2` of the `A` node: the second key hash, prefixed with its algorithm.
    pub key_hash2: Option<String>,
    /// Server name (`N`) and port (`P`) of every TCP listener (`L` node without `U`), in document order.
    pub addresses: Vec<MachineAddress>,
    /// Every WebSocket listener (`L` node with `U`), in document order.
    pub websocket_listeners: Vec<WebSocketListener>,
}

impl ConnectionString2 {
    pub fn parse(value: &str) -> InvitationResult<Self> {
        let e = find_element(value, "E")?.ok_or(InvitationError::MissingElement("E"))?;
        let e_content = e
            .content
            .ok_or(InvitationError::InvalidConnectionString2("empty E element"))?;

        let a = find_element(e_content, "A")?.ok_or(InvitationError::MissingElement("A"))?;
        let a_attributes = parse_attributes(a.attributes)?;
        let session_id = attribute(&a_attributes, "ID")
            .ok_or(InvitationError::MissingAttribute("ID"))?
            .to_owned();

        let mut addresses = Vec::new();
        let mut websocket_listeners = Vec::new();
        for c in elements(e_content, "C") {
            for t in elements(c?.content.unwrap_or_default(), "T") {
                let t = t?;
                let t_attributes = parse_attributes(t.attributes)?;
                for name in ["ID", "SID"] {
                    if let Some(value) = attribute(&t_attributes, name) {
                        value
                            .parse::<u32>()
                            .map_err(|_| InvitationError::InvalidConnectionString2("invalid transport identifier"))?;
                    }
                }
                for l in elements(t.content.unwrap_or_default(), "L") {
                    let l_attributes = parse_attributes(l?.attributes)?;
                    let non_empty = |name| attribute(&l_attributes, name).filter(|value| !value.is_empty());
                    // A WebSocket listener gives its full URI in `U` instead of a port in `P` ([MS-RAI] 2.2.2).
                    if let Some(uri) = non_empty("U") {
                        websocket_listeners.push(WebSocketListener {
                            host: non_empty("N").map(str::to_owned),
                            uri: uri.to_owned(),
                        });
                    } else if let Some(host) = non_empty("N") {
                        let port = match attribute(&l_attributes, "P") {
                            Some(port) => parse_port(port)?,
                            None => 0,
                        };
                        if port == 0 {
                            return Err(InvitationError::InvalidConnectionString2("missing port"));
                        }
                        addresses.push(MachineAddress {
                            host: host.to_owned(),
                            port,
                        });
                    }
                }
            }
        }

        Ok(Self {
            session_id,
            key_hash: attribute(&a_attributes, "KH").map(str::to_owned),
            key_hash2: attribute(&a_attributes, "KH2").map(str::to_owned),
            addresses,
            websocket_listeners,
        })
    }
}

/// Encrypts `pass_stub` with `password` as the expert must ([MS-RAI] 6, FreeRDP's `freerdp_assistance_encrypt_pass_stub`).
///
/// The result is RC4, keyed with `MD5(UTF-16LE(password))`, over the 32-bit little-endian byte length of `UTF-16LE(pass_stub)` followed by
/// `UTF-16LE(pass_stub)`.
pub fn encrypt_pass_stub(password: &str, pass_stub: &str) -> Vec<u8> {
    let pass_stub = crypto::utf16le_bytes(pass_stub);
    // A PassStub is 14 characters; one whose UTF-16 form exceeds 4 GiB cannot occur, and its length saturates rather than wraps.
    let length = u32::try_from(pass_stub.len()).unwrap_or(u32::MAX);

    let mut plaintext = Vec::with_capacity(PASS_STUB_LENGTH_SIZE + pass_stub.len());
    plaintext.extend_from_slice(&length.to_le_bytes());
    plaintext.extend_from_slice(&pass_stub);

    crypto::rc4(&crypto::md5(&crypto::utf16le_bytes(password)), &plaintext)
}

/// Decrypts an encrypted PassStub, as a novice does to check an expert's `REMOTEDESKTOP_EXPERT_ON_VISTA` or `PASS` property.
///
/// Fails with [`InvitationError::DecryptionFailed`] when the embedded length does not match, which a wrong password causes.
pub fn decrypt_pass_stub(password: &str, encrypted: &[u8]) -> InvitationResult<String> {
    let plaintext = crypto::rc4(&crypto::md5(&crypto::utf16le_bytes(password)), encrypted);
    let (length, pass_stub) = plaintext
        .split_first_chunk::<PASS_STUB_LENGTH_SIZE>()
        .ok_or(InvitationError::DecryptionFailed)?;
    let length = usize::try_from(u32::from_le_bytes(*length)).map_err(|_| InvitationError::DecryptionFailed)?;
    if length != pass_stub.len() || !length.is_multiple_of(2) {
        return Err(InvitationError::DecryptionFailed);
    }
    decode_utf16le(pass_stub).ok_or(InvitationError::DecryptionFailed)
}

/// Whether `encrypted` is `pass_stub` encrypted with `password`.
pub fn verify_encrypted_pass_stub(password: &str, pass_stub: &str, encrypted: &[u8]) -> bool {
    decrypt_pass_stub(password, encrypted).is_ok_and(|decrypted| decrypted == pass_stub)
}

/// Decrypts an `LHTICKET` into its connection string 2 ([MS-RAI] 6, FreeRDP's `freerdp_assistance_decrypt2`).
///
/// The ticket is AES-128-CBC with a zero IV and PKCS#7 padding, keyed by `CryptDeriveKey` over `SHA1(UTF-16LE(password))`; the plaintext is
/// UTF-16LE.
pub fn decrypt_lh_ticket(password: &str, encrypted: &[u8]) -> InvitationResult<String> {
    let plaintext = crypto::aes_decrypt_with_password(password, encrypted).ok_or(InvitationError::DecryptionFailed)?;
    let text = decode_utf16le(&plaintext).ok_or(InvitationError::DecryptionFailed)?;
    Ok(text.trim_end_matches('\0').to_owned())
}

/// Builds an expert blob ([MS-RA] 2.2.1.4): `NAME` and `PASS` properties, each prefixed with its length and a semicolon.
///
/// `pass` is usually [`hex_encode`] of the encrypted PassStub.
/// Lengths count UTF-16 code units, which equal FreeRDP's byte counts for ASCII values.
///
/// [MS-RA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-ra/
pub fn build_expert_blob(name: &str, pass: &str) -> String {
    let mut blob = String::new();
    for (property, value) in [("NAME", name), ("PASS", pass)] {
        let length = property.len() + 1 /* = */ + value.encode_utf16().count();
        blob.push_str(&length.to_string());
        blob.push(';');
        blob.push_str(property);
        blob.push('=');
        blob.push_str(value);
    }
    blob
}

/// Properties of an expert blob.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpertBlob {
    /// `NAME`: the expert's display name.
    pub name: Option<String>,
    /// `PASS`: the encrypted PassStub, in hexadecimal.
    pub pass: Option<String>,
}

impl ExpertBlob {
    /// Parses an expert blob, ignoring properties other than `NAME` and `PASS`.
    pub fn parse(blob: &str) -> InvitationResult<Self> {
        let units: Vec<u16> = blob.encode_utf16().collect();
        let mut rest = units.as_slice();
        let mut parsed = Self::default();

        while !rest.is_empty() {
            let separator = rest
                .iter()
                .position(|&unit| unit == u16::from(b';'))
                .ok_or(InvitationError::InvalidExpertBlob("missing length separator"))?;
            let (length, after) = rest.split_at(separator);
            let length: usize = String::from_utf16(length)
                .ok()
                .and_then(|length| length.parse().ok())
                .ok_or(InvitationError::InvalidExpertBlob("invalid property length"))?;
            let after = after.get(1..).unwrap_or_default();
            let pair = after
                .get(..length)
                .ok_or(InvitationError::InvalidExpertBlob("property longer than the blob"))?;
            rest = after.get(length..).unwrap_or_default();

            let pair =
                String::from_utf16(pair).map_err(|_| InvitationError::InvalidExpertBlob("invalid UTF-16 property"))?;
            let (property, value) = pair
                .split_once('=')
                .ok_or(InvitationError::InvalidExpertBlob("property without a value"))?;
            match property {
                "NAME" => parsed.name = Some(value.to_owned()),
                "PASS" => parsed.pass = Some(value.to_owned()),
                _ => {}
            }
        }

        Ok(parsed)
    }
}

/// Encodes bytes as uppercase hexadecimal, as Windows and FreeRDP write the `PASS` property and `LHTICKET`.
pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0F)]));
    }
    hex
}

/// Decodes hexadecimal of either case.
pub fn hex_decode(hex: &str) -> InvitationResult<Vec<u8>> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(InvitationError::InvalidHex);
    }
    return bytes
        .chunks_exact(2)
        .map(|pair| Ok((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect();

    fn digit(byte: u8) -> InvitationResult<u8> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err(InvitationError::InvalidHex),
        }
    }
}

fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| unit([pair[0], pair[1]])).collect();
    String::from_utf16(&units).ok()
}

fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    decode_utf16(bytes, u16::from_le_bytes)
}

fn decode_text(bytes: &[u8]) -> InvitationResult<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16le(rest).ok_or(InvitationError::InvalidEncoding);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, u16::from_be_bytes).ok_or(InvitationError::InvalidEncoding);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    // An XML document starts with an ASCII character, so a zero second byte means UTF-16LE.
    if matches!(bytes, [first, 0, ..] if *first != 0) {
        return decode_utf16le(bytes).ok_or(InvitationError::InvalidEncoding);
    }
    core::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| InvitationError::InvalidEncoding)
}

fn parse_port(value: &str) -> InvitationResult<u16> {
    match value.parse::<u16>() {
        Ok(port) if port != 0 => Ok(port),
        _ => Err(InvitationError::InvalidAttribute("port")),
    }
}

fn parse_host_port(entry: &str) -> InvitationResult<MachineAddress> {
    let (host, port) = entry
        .rsplit_once(':')
        .ok_or(InvitationError::InvalidConnectionString1("address without a port"))?;
    let port = parse_port(port).map_err(|_| InvitationError::InvalidConnectionString1("invalid port"))?;
    Ok(MachineAddress {
        host: host.to_owned(),
        port,
    })
}

/// XML element located by [`find_element`].
struct Element<'a> {
    /// The whole element, from `<` to the end of its closing tag.
    raw: &'a str,
    /// Text between the element name and the end of the start tag.
    attributes: &'a str,
    /// Text between the start and end tags, or `None` for an empty-element tag.
    content: Option<&'a str>,
    /// Offset in the searched text just past the element.
    end: usize,
}

/// Finds the first element named `name` in `input`.
///
/// This is not a general XML parser: it reads the subset invitations use, where an element never contains another element of the same name.
fn find_element<'a>(input: &'a str, name: &str) -> InvitationResult<Option<Element<'a>>> {
    let bytes = input.as_bytes();
    let mut search_from = 0;

    let start = loop {
        let Some(offset) = input.get(search_from..).and_then(|rest| rest.find('<')) else {
            return Ok(None);
        };
        let start = search_from + offset;
        let name_end = start + 1 + name.len();
        let delimited = matches!(bytes.get(name_end), Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'));
        if delimited && input.get(start + 1..name_end) == Some(name) {
            break start;
        }
        search_from = start + 1;
    };
    let name_end = start + 1 + name.len();

    // The start tag ends at the first `>` outside a quoted attribute value.
    let mut quote = None;
    let mut tag_end = None;
    for (offset, &byte) in bytes.iter().enumerate().skip(name_end) {
        match (quote, byte) {
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(open), _) if open == byte => quote = None,
            (None, b'>') => {
                tag_end = Some(offset);
                break;
            }
            _ => {}
        }
    }
    let tag_end = tag_end.ok_or(InvitationError::MalformedXml("unterminated start tag"))?;

    let malformed = || InvitationError::MalformedXml("element boundary inside a character");
    if name_end < tag_end && bytes.get(tag_end - 1) == Some(&b'/') {
        let end = tag_end + 1;
        return Ok(Some(Element {
            raw: input.get(start..end).ok_or_else(malformed)?,
            attributes: input.get(name_end..tag_end - 1).ok_or_else(malformed)?,
            content: None,
            end,
        }));
    }

    let content_start = tag_end + 1;
    let closing = ["</", name, ">"].concat();
    let content_end = input
        .get(content_start..)
        .and_then(|rest| rest.find(&closing))
        .map(|offset| content_start + offset)
        .ok_or(InvitationError::MalformedXml("missing end tag"))?;
    let end = content_end + closing.len();

    Ok(Some(Element {
        raw: input.get(start..end).ok_or_else(malformed)?,
        attributes: input.get(name_end..tag_end).ok_or_else(malformed)?,
        content: Some(input.get(content_start..content_end).ok_or_else(malformed)?),
        end,
    }))
}

/// Iterates over the sibling elements named `name` in `input`.
fn elements<'a>(input: &'a str, name: &'a str) -> impl Iterator<Item = InvitationResult<Element<'a>>> + 'a {
    let mut rest = Some(input);
    core::iter::from_fn(move || {
        let current = rest.take()?;
        match find_element(current, name) {
            Ok(Some(element)) => {
                rest = current.get(element.end..);
                Some(Ok(element))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    })
}

/// Parses `name="value"` pairs, with either quote character and optional whitespace between pairs.
///
/// Character references in values are resolved.
/// The first occurrence of a repeated name wins when looked up with [`attribute`].
fn parse_attributes(input: &str) -> InvitationResult<Vec<(&str, String)>> {
    let mut attributes = Vec::new();
    let mut rest = input.trim_start();

    while !rest.is_empty() {
        let name_end = rest
            .find(|c: char| c == '=' || c.is_ascii_whitespace())
            .ok_or(InvitationError::MalformedXml("attribute without a value"))?;
        let (name, after_name) = rest.split_at(name_end);
        if name.is_empty() {
            return Err(InvitationError::MalformedXml("attribute without a name"));
        }
        let after_equals = after_name
            .trim_start()
            .strip_prefix('=')
            .ok_or(InvitationError::MalformedXml("attribute without a value"))?
            .trim_start();
        let mut chars = after_equals.chars();
        let quote = chars
            .next()
            .filter(|&c| c == '"' || c == '\'')
            .ok_or(InvitationError::MalformedXml("unquoted attribute value"))?;
        let value_and_rest = chars.as_str();
        let value_end = value_and_rest
            .find(quote)
            .ok_or(InvitationError::MalformedXml("unterminated attribute value"))?;
        let (value, after_value) = value_and_rest.split_at(value_end);
        attributes.push((name, unescape(value)));
        rest = after_value.get(1..).unwrap_or_default().trim_start();
    }

    Ok(attributes)
}

fn attribute<'a>(attributes: &'a [(&str, String)], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, value)| value.as_str())
}

/// Resolves the predefined XML entities and numeric character references; an unknown reference is kept as written.
fn unescape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(ampersand) = rest.find('&') {
        let (before, reference) = rest.split_at(ampersand);
        output.push_str(before);
        // The reference ends at the first `;` before the next `&`, which keeps the scan linear.
        let resolved = reference
            .get(1..)
            .and_then(|after| after.find(['&', ';']))
            .map(|end| end + 1)
            .filter(|&end| reference.as_bytes().get(end) == Some(&b';'))
            .and_then(|semicolon| {
                let entity = reference.get(1..semicolon)?;
                let c = match entity {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    _ => {
                        let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                            u32::from_str_radix(hex, 16).ok()?
                        } else {
                            entity.strip_prefix('#')?.parse().ok()?
                        };
                        char::from_u32(code)?
                    }
                };
                Some((c, semicolon + 1))
            });
        match resolved {
            Some((c, consumed)) => {
                output.push(c);
                rest = reference.get(consumed..).unwrap_or_default();
            }
            None => {
                output.push('&');
                rest = reference.get(1..).unwrap_or_default();
            }
        }
    }
    output.push_str(rest);
    output
}
