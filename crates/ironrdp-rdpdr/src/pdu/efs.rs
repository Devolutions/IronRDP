//! PDUs for [\[MS-RDPEFS\]: Remote Desktop Protocol: File System Virtual Channel Extension]
//!
//! [\[MS-RDPEFS\]: Remote Desktop Protocol: File System Virtual Channel Extension]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5

use core::fmt;
use core::fmt::{Debug, Display};

use bitflags::bitflags;
use ironrdp_core::{
    DecodeError, DecodeResult, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_fixed_part_size, ensure_size,
    invalid_field_err, invalid_field_err_with_source, unsupported_value_err,
};
use ironrdp_pdu::utils::{CharacterSet, decode_string, encoded_str_len, from_utf16_bytes, write_string_to_cursor};
use ironrdp_pdu::{PduError, read_padding, write_padding};
use ironrdp_str::unframed::UnframedString;
use tracing::error;

use super::epc::PrinterAnnounce;
use super::esc::rpce;
use super::{PacketId, SharedHeader};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum VersionAndIdPduKind {
    /// [2.2.2.2] Server Announce Request (DR_CORE_SERVER_ANNOUNCE_REQ)
    ///
    /// [2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/046047aa-62d8-49f9-bf16-7fe41880aaf4
    ServerAnnounceRequest,
    /// [2.2.2.3] Client Announce Reply (DR_CORE_CLIENT_ANNOUNCE_RSP)
    ///
    /// [2.2.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/d6fe6d1b-c145-4a6f-99aa-4fe3cdcea398
    ClientAnnounceReply,
    /// [2.2.2.6] Server Client ID Confirm (DR_CORE_SERVER_CLIENTID_CONFIRM)
    ///
    /// [2.2.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/bbbb9666-6994-4cf6-8e65-0d46eb319c6e
    ServerClientIdConfirm,
}

impl VersionAndIdPduKind {
    fn name(&self) -> &'static str {
        match self {
            VersionAndIdPduKind::ServerAnnounceRequest => "DR_CORE_SERVER_ANNOUNCE_REQ",
            VersionAndIdPduKind::ClientAnnounceReply => "DR_CORE_CLIENT_ANNOUNCE_RSP",
            VersionAndIdPduKind::ServerClientIdConfirm => "DR_CORE_SERVER_CLIENTID_CONFIRM",
        }
    }
}

/// VersionAndIdPDU is a fixed size structure representing multiple PDUs.
///
/// The kind field is used to determine the actual PDU type, see [`VersionAndIdPduKind`].
#[derive(Debug, PartialEq, Clone)]
pub struct VersionAndIdPdu {
    /// This field MUST be set to 0x0001 ([`VERSION_MAJOR`]).
    pub version_major: u16,
    pub version_minor: u16,
    pub client_id: u32,
    pub kind: VersionAndIdPduKind,
}

impl VersionAndIdPdu {
    const FIXED_PART_SIZE: usize = (size_of::<u16>() * 2) + size_of::<u32>();

    pub fn new_client_announce_reply(req: VersionAndIdPdu) -> DecodeResult<Self> {
        let legacy_client_id = req.client_id;
        Self::new_client_announce_reply_with_legacy_client_id(req, legacy_client_id)
    }

    /// Creates a client announce reply with an ID for pre-version-12 servers.
    ///
    /// MS-RDPEFS requires the client to generate a new, unique client ID when
    /// the server announces a minor version before 12.
    pub fn new_client_announce_reply_with_legacy_client_id(
        req: VersionAndIdPdu,
        legacy_client_id: u32,
    ) -> DecodeResult<Self> {
        if req.kind != VersionAndIdPduKind::ServerAnnounceRequest {
            return Err(invalid_field_err!(
                "VersionAndIdPdu::new_client_announce_reply_with_legacy_client_id",
                "VersionAndIdPduKind",
                "invalid value"
            ));
        }

        Ok(Self {
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR_13,
            client_id: if req.version_minor < VERSION_MINOR_12 {
                legacy_client_id
            } else {
                req.client_id
            },
            kind: VersionAndIdPduKind::ClientAnnounceReply,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: self.name(), in: dst, size: Self::FIXED_PART_SIZE);
        dst.write_u16(self.version_major);
        dst.write_u16(self.version_minor);
        dst.write_u32(self.client_id);
        Ok(())
    }

    pub fn decode(header: SharedHeader, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let kind = match header.packet_id {
            PacketId::CoreServerAnnounce => VersionAndIdPduKind::ServerAnnounceRequest,
            PacketId::CoreClientidConfirm => VersionAndIdPduKind::ServerClientIdConfirm,
            _ => {
                return Err(invalid_field_err!( "VersionAndIdPdu::decode",
                    "PacketId",
                    "invalid value", in: src));
            }
        };

        Self::decode_with_kind(kind, src)
    }

    /// Decodes a `PacketId::CoreClientidConfirm` body received by a server, where it carries
    /// a Client Announce Reply rather than the Server Client ID Confirm [`decode`] assumes.
    ///
    /// Per MS-RDPEFS 2.2.1.1, PAKID_CORE_CLIENTID_CONFIRM (0x4343) is the shared PacketId for
    /// both the Client Announce Reply (2.2.2.3, client-to-server) and the Server Client ID
    /// Confirm (2.2.2.6, server-to-client): the wire alone cannot disambiguate which one a
    /// given caller is decoding, only the caller knows which side of the connection it is on.
    /// [`decode`] serves the client, which never decodes its own reply, so it always tags this
    /// PacketId [`VersionAndIdPduKind::ServerClientIdConfirm`]. A server decoding the client's
    /// reply must call this instead to get the correct [`VersionAndIdPduKind::ClientAnnounceReply`]
    /// tag; the fixed-part layout is identical either way.
    ///
    /// [`decode`]: Self::decode
    pub fn decode_client_announce_reply(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Self::decode_with_kind(VersionAndIdPduKind::ClientAnnounceReply, src)
    }

    fn decode_with_kind(kind: VersionAndIdPduKind, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: kind.name(), in: src, size: Self::FIXED_PART_SIZE);
        let version_major = src.read_u16();
        let version_minor = src.read_u16();
        let client_id = src.read_u32();

        Ok(Self {
            version_major,
            version_minor,
            client_id,
            kind,
        })
    }

    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// [2.2.2.4] Client Name Request (DR_CORE_CLIENT_NAME_REQ)
///
/// [2.2.2.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/902497f1-3b1c-4aee-95f8-1668f9b7b7d2
#[derive(Debug, PartialEq, Clone)]
pub enum ClientNameRequest {
    Ascii(String),
    Unicode(String),
}

impl ClientNameRequest {
    const NAME: &'static str = "DR_CORE_CLIENT_NAME_REQ";
    const FIXED_PART_SIZE: usize = size_of::<u32>() * 3; // unicode_flag + CodePage + ComputerNameLen

    pub fn new(computer_name: String, kind: ClientNameRequestUnicodeFlag) -> Self {
        match kind {
            ClientNameRequestUnicodeFlag::Ascii => ClientNameRequest::Ascii(computer_name),
            ClientNameRequestUnicodeFlag::Unicode => ClientNameRequest::Unicode(computer_name),
        }
    }

    fn unicode_flag(&self) -> ClientNameRequestUnicodeFlag {
        match self {
            ClientNameRequest::Ascii(_) => ClientNameRequestUnicodeFlag::Ascii,
            ClientNameRequest::Unicode(_) => ClientNameRequestUnicodeFlag::Unicode,
        }
    }

    fn computer_name(&self) -> &str {
        match self {
            ClientNameRequest::Ascii(name) => name,
            ClientNameRequest::Unicode(name) => name,
        }
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());

        let encoded_computer_name_length = cast_length!(
            "encoded computer name length",
            encoded_str_len(self.computer_name(), self.unicode_flag().into(), true), in: dst)?;

        dst.write_u32(self.unicode_flag().into());
        dst.write_u32(0); // // CodePage (4 bytes): it MUST be set to 0
        dst.write_u32(encoded_computer_name_length);
        write_string_to_cursor(dst, self.computer_name(), self.unicode_flag().into(), true)
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let unicode_flag = ClientNameRequestUnicodeFlag::try_from(src.read_u32())?;
        let _code_page = src.read_u32(); // CodePage: MUST be set to 0, ignored on decode
        let computer_name_len = cast_length!(Self::NAME, "ComputerNameLen", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: computer_name_len);
        let computer_name = decode_string(src.read_slice(computer_name_len), unicode_flag.into(), true)?;

        Ok(Self::new(computer_name, unicode_flag))
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + encoded_str_len(self.computer_name(), self.unicode_flag().into(), true)
    }
}

#[repr(u32)]
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum ClientNameRequestUnicodeFlag {
    Ascii = 0x0,
    Unicode = 0x1,
}

impl TryFrom<u32> for ClientNameRequestUnicodeFlag {
    type Error = DecodeError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0x0 => Ok(ClientNameRequestUnicodeFlag::Ascii),
            0x1 => Ok(ClientNameRequestUnicodeFlag::Unicode),
            _ => Err(invalid_field_err!(
                "try_from",
                "ClientNameRequestUnicodeFlag",
                "invalid value"
            )),
        }
    }
}

impl From<ClientNameRequestUnicodeFlag> for CharacterSet {
    fn from(val: ClientNameRequestUnicodeFlag) -> Self {
        match val {
            ClientNameRequestUnicodeFlag::Ascii => CharacterSet::Ansi,
            ClientNameRequestUnicodeFlag::Unicode => CharacterSet::Unicode,
        }
    }
}

impl From<ClientNameRequestUnicodeFlag> for u32 {
    #[expect(
        clippy::as_conversions,
        reason = "guarantees discriminant layout, and as is the only way to cast enum -> primitive"
    )]
    fn from(val: ClientNameRequestUnicodeFlag) -> Self {
        val as u32
    }
}

/// [2.2.2.7] Server Core Capability Request (DR_CORE_CAPABILITY_REQ)
/// and [2.2.2.8] Client Core Capability Response (DR_CORE_CAPABILITY_RSP)
///
/// [2.2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/702789c3-b924-4bc2-9280-3221bc7d6797
/// [2.2.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/f513bf87-cca0-488a-ac5c-18cf18f4a7e1
#[derive(Debug, PartialEq, Clone)]
pub struct CoreCapability {
    pub capabilities: Vec<CapabilityMessage>,
    pub kind: CoreCapabilityKind,
}

impl CoreCapability {
    const FIXED_PART_SIZE: usize = size_of::<u16>() * 2;

    /// Creates a new [`DR_CORE_CAPABILITY_RSP`] with the given `capabilities`.
    ///
    /// [`DR_CORE_CAPABILITY_RSP`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/f513bf87-cca0-488a-ac5c-18cf18f4a7e1
    pub fn new_response(capabilities: Vec<CapabilityMessage>) -> Self {
        Self {
            capabilities,
            kind: CoreCapabilityKind::ClientCoreCapabilityResponse,
        }
    }

    /// Returns whether this capability set advertises printer redirection.
    pub fn supports_printer(&self) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability.header.cap_type == CapabilityType::Printer)
    }

    /// Whether the capability set includes [`PORT_CAPS_SET`] (MS-RDPEFS 2.2.2.7.3).
    ///
    /// [`PORT_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
    pub fn supports_port(&self) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability.header.cap_type == CapabilityType::Port)
    }

    /// Returns whether the general capability set supports [3.3.5.1.5] Sending a Server User Logged On Message.
    ///
    /// [3.3.5.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2ecd5c18-8c8c-4f5d-97ef-794ce19e91ba
    pub fn supports_user_logged_on(&self) -> bool {
        self.capabilities.iter().any(|capability| {
            matches!(&capability.capability_data, CapabilityData::General(general)
                if general.extended_pdu.contains(ExtendedPdu::RDPDR_USER_LOGGEDON_PDU))
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: self.name(), in: dst, size: self.size());
        dst.write_u16(cast_length!(
            "CoreCapability",
            "numCapabilities",
            self.capabilities.len(), in: dst)?);
        write_padding!(dst, 2); // 2-bytes padding
        for cap in self.capabilities.iter() {
            cap.encode(dst)?;
        }
        Ok(())
    }

    pub fn decode(header: SharedHeader, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let kind = match header.packet_id {
            PacketId::CoreServerCapability => CoreCapabilityKind::ServerCoreCapabilityRequest,
            PacketId::CoreClientCapability => CoreCapabilityKind::ClientCoreCapabilityResponse,
            _ => {
                return Err(invalid_field_err!( "CoreCapability::decode",
                    "PacketId",
                    "invalid value", in: src));
            }
        };

        ensure_size!(ctx: kind.name(), in: src, size: Self::FIXED_PART_SIZE);

        let num_capabilities = src.read_u16();
        read_padding!(src, 2); // 2-bytes padding
        let mut capabilities = Vec::new();
        for _ in 0..num_capabilities {
            capabilities.push(CapabilityMessage::decode(src)?);
        }

        Ok(Self { capabilities, kind })
    }

    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.capabilities.iter().map(|c| c.size()).sum::<usize>()
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum CoreCapabilityKind {
    /// [2.2.2.7] Server Core Capability Request (DR_CORE_CAPABILITY_REQ)
    ///
    /// [2.2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/702789c3-b924-4bc2-9280-3221bc7d6797
    ServerCoreCapabilityRequest,
    /// [2.2.2.8] Client Core Capability Response (DR_CORE_CAPABILITY_RSP)
    ///
    /// [2.2.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/f513bf87-cca0-488a-ac5c-18cf18f4a7e1
    ClientCoreCapabilityResponse,
}

impl CoreCapabilityKind {
    fn name(&self) -> &'static str {
        match self {
            CoreCapabilityKind::ServerCoreCapabilityRequest => "DR_CORE_CAPABILITY_REQ",
            CoreCapabilityKind::ClientCoreCapabilityResponse => "DR_CORE_CAPABILITY_RSP",
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct Capabilities(Vec<CapabilityMessage>);

impl Capabilities {
    pub fn new() -> Self {
        let mut this = Self(Vec::new());
        this.add_general(0);
        this
    }

    pub fn clone_inner(&self) -> Vec<CapabilityMessage> {
        self.0.clone()
    }

    pub fn clone_supported_by(&self, server_capability: &CoreCapability) -> Vec<CapabilityMessage> {
        let mut capabilities = self
            .0
            .iter()
            .copied()
            .filter(|capability| {
                capability.header.cap_type == CapabilityType::General
                    || server_capability
                        .capabilities
                        .iter()
                        .any(|server_capability| server_capability.header.cap_type == capability.header.cap_type)
            })
            .collect::<Vec<_>>();

        let special_type_device_cap = capabilities
            .iter()
            .filter(|capability| capability.header.cap_type == CapabilityType::Smartcard)
            .fold(0u32, |count, _| count.saturating_add(1));

        for capability in capabilities.iter_mut() {
            if let CapabilityData::General(general_capability) = &mut capability.capability_data {
                general_capability.special_type_device_cap = special_type_device_cap;
                break;
            }
        }

        capabilities
    }

    pub fn add_smartcard(&mut self) {
        self.push(CapabilityMessage::new_smartcard());
        self.increment_special_devices();
    }

    pub fn add_drive(&mut self) {
        self.push(CapabilityMessage::new_drive());
    }

    pub fn add_drive_security(&mut self) {
        for capability in self.0.iter_mut() {
            if let CapabilityData::General(general) = &mut capability.capability_data {
                general.io_code_1.insert(IoCode1::RDPDR_IRP_MJ_QUERY_SECURITY);
                general.io_code_1.insert(IoCode1::RDPDR_IRP_MJ_SET_SECURITY);
                break;
            }
        }
    }

    /// Adds the printer capability set unless it is already present.
    pub fn add_printer(&mut self) {
        if !self
            .0
            .iter()
            .any(|capability| capability.header.cap_type == CapabilityType::Printer)
        {
            self.push(CapabilityMessage::new_printer());
        }
    }

    /// Adds the serial and parallel port capability once.
    ///
    /// Unlike [`Self::add_smartcard`], this leaves SpecialTypeDeviceCap unchanged although
    /// serial ports are announced before logon. MS-RDPEFS 2.2.2.7.1 names serial ports as
    /// special devices, but mstsc does not count them there either, and Windows servers accept
    /// pre-logon serial announces regardless.
    pub fn add_port(&mut self) {
        if !self
            .0
            .iter()
            .any(|capability| capability.header.cap_type == CapabilityType::Port)
        {
            self.push(CapabilityMessage::new_port());
        }
    }

    fn add_general(&mut self, special_type_device_cap: u32) {
        self.push(CapabilityMessage::new_general(special_type_device_cap));
    }

    fn push(&mut self, capability: CapabilityMessage) {
        self.0.push(capability);
    }

    fn increment_special_devices(&mut self) {
        let capabilities = &mut self.0;
        for capability in capabilities.iter_mut() {
            match &mut capability.capability_data {
                CapabilityData::General(general_capability) => {
                    general_capability.special_type_device_cap += 1;
                    break;
                }
                _ => continue,
            }
        }
    }
}

impl Default for Capabilities {
    fn default() -> Self {
        Self::new()
    }
}

/// [2.2.1.2.1] Capability Message (CAPABILITY_SET)
///
/// [2.2.1.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/f1b9dd1d-2c37-4aac-9836-4b0df02369ba
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct CapabilityMessage {
    header: CapabilityHeader,
    capability_data: CapabilityData,
}

impl CapabilityMessage {
    /// Creates a new [`GENERAL_CAPS_SET`].
    ///
    /// `special_type_device_cap`: A 32-bit unsigned integer that
    /// specifies the number of special devices to be redirected
    /// before the user is logged on. Special devices are those
    /// that are safe and/or required to be redirected before a
    /// user logs on (such as smart cards and serial ports).
    ///
    /// [`GENERAL_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/06c7cb30-303d-4fa2-b396-806df8ac1501
    pub fn new_general(special_type_device_cap: u32) -> Self {
        Self {
            header: CapabilityHeader::new_general(),
            capability_data: CapabilityData::General(GeneralCapabilitySet {
                version: GENERAL_CAPABILITY_VERSION_02,
                os_type: 0,
                os_version: 0,
                protocol_major_version: 1,
                protocol_minor_version: VERSION_MINOR_13,
                io_code_1: IoCode1::REQUIRED,
                io_code_2: 0,
                extended_pdu: ExtendedPdu::RDPDR_DEVICE_REMOVE_PDUS
                    | ExtendedPdu::RDPDR_CLIENT_DISPLAY_NAME_PDU
                    | ExtendedPdu::RDPDR_USER_LOGGEDON_PDU,
                extra_flags_1: ExtraFlags1::empty(),
                extra_flags_2: 0,
                special_type_device_cap,
            }),
        }
    }

    /// Creates a new [`SMARTCARD_CAPS_SET`].
    ///
    /// [`SMARTCARD_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/e02de60a-4d32-4dc7-ab17-9d591129eb93
    pub fn new_smartcard() -> Self {
        Self {
            header: CapabilityHeader::new_smartcard(),
            capability_data: CapabilityData::Smartcard,
        }
    }

    /// Creates a new [`DRIVE_CAPS_SET`].
    ///
    /// [`DRIVE_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/4f018cd2-60ba-4c7b-adcf-55bd05cea6f8
    pub fn new_drive() -> Self {
        Self {
            header: CapabilityHeader::new_drive(),
            capability_data: CapabilityData::Drive,
        }
    }

    /// Creates a new [`PRINTER_CAPS_SET`].
    ///
    /// [`PRINTER_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/28d2d0f8-f7c8-4c8a-94c2-cdf04ff60b7a
    pub fn new_printer() -> Self {
        Self {
            header: CapabilityHeader::new_printer(),
            capability_data: CapabilityData::Printer,
        }
    }

    /// Creates a new [`PORT_CAPS_SET`] (MS-RDPEFS 2.2.2.7.3).
    ///
    /// [`PORT_CAPS_SET`]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
    pub fn new_port() -> Self {
        Self {
            header: CapabilityHeader::new_port(),
            capability_data: CapabilityData::Port,
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst)?;
        self.capability_data.encode(dst)
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let header = CapabilityHeader::decode(src)?;
        let expected_length = CapabilityHeader::SIZE + header.data_size()?;
        if usize::from(header.length) != expected_length {
            return Err(invalid_field_err!(
                "CapabilityMessage::decode",
                "CapabilityLength",
                "does not match the capability type and version"
            ));
        }
        let capability_data = CapabilityData::decode(src, &header)?;

        Ok(Self {
            header,
            capability_data,
        })
    }

    fn size(&self) -> usize {
        CapabilityHeader::SIZE + self.capability_data.size()
    }
}

/// [2.2.1.2] Capability Header (CAPABILITY_HEADER)
///
/// [2.2.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/b3c3304a-2e1b-4667-97e9-3bce49544907
#[derive(Debug, PartialEq, Clone, Copy)]
struct CapabilityHeader {
    cap_type: CapabilityType,
    length: u16,
    version: u32,
}

impl CapabilityHeader {
    const SIZE: usize = size_of::<u16>() * 2 + size_of::<u32>();

    fn new_general() -> Self {
        Self {
            cap_type: CapabilityType::General,
            length: u16::try_from(Self::SIZE + GeneralCapabilitySet::SIZE).expect("value fits into u16"),
            version: GENERAL_CAPABILITY_VERSION_02,
        }
    }

    fn new_smartcard() -> Self {
        Self {
            cap_type: CapabilityType::Smartcard,
            length: u16::try_from(Self::SIZE).expect("value fits into u16"),
            version: SMARTCARD_CAPABILITY_VERSION_01,
        }
    }

    fn new_drive() -> Self {
        Self {
            cap_type: CapabilityType::Drive,
            length: u16::try_from(Self::SIZE).expect("value fits into u16"),
            version: DRIVE_CAPABILITY_VERSION_02,
        }
    }

    fn new_printer() -> Self {
        Self {
            cap_type: CapabilityType::Printer,
            length: u16::try_from(Self::SIZE).expect("value fits into u16"),
            version: PRINTER_CAPABILITY_VERSION_01,
        }
    }

    fn new_port() -> Self {
        Self {
            cap_type: CapabilityType::Port,
            length: u16::try_from(Self::SIZE).expect("value fits into u16"),
            version: PORT_CAPABILITY_VERSION_01,
        }
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::SIZE);
        let cap_type: CapabilityType = src.read_u16().try_into()?;
        let length = src.read_u16();
        let version = src.read_u32();

        Ok(Self {
            cap_type,
            length,
            version,
        })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::SIZE);
        dst.write_u16(self.cap_type.into());
        dst.write_u16(self.length);
        dst.write_u32(self.version);
        Ok(())
    }

    fn data_size(&self) -> DecodeResult<usize> {
        match self.cap_type {
            CapabilityType::General => GeneralCapabilitySet::size_for_version(self.version),
            CapabilityType::Printer | CapabilityType::Port | CapabilityType::Drive | CapabilityType::Smartcard => Ok(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Copy)]
#[repr(u16)]
enum CapabilityType {
    /// CAP_GENERAL_TYPE
    General = 0x0001,
    /// CAP_PRINTER_TYPE
    Printer = 0x0002,
    /// CAP_PORT_TYPE
    Port = 0x0003,
    /// CAP_DRIVE_TYPE
    Drive = 0x0004,
    /// CAP_SMARTCARD_TYPE
    Smartcard = 0x0005,
}

impl From<CapabilityType> for u16 {
    #[expect(
        clippy::as_conversions,
        reason = "guarantees discriminant layout, and as is the only way to cast enum -> primitive"
    )]
    fn from(cap_type: CapabilityType) -> Self {
        cap_type as u16
    }
}

/// GENERAL_CAPABILITY_VERSION_01
pub const GENERAL_CAPABILITY_VERSION_01: u32 = 0x0000_0001;
/// GENERAL_CAPABILITY_VERSION_02
pub const GENERAL_CAPABILITY_VERSION_02: u32 = 0x0000_0002;
/// SMARTCARD_CAPABILITY_VERSION_01
pub const SMARTCARD_CAPABILITY_VERSION_01: u32 = 0x0000_0001;
/// DRIVE_CAPABILITY_VERSION_02
pub const DRIVE_CAPABILITY_VERSION_02: u32 = 0x0000_0002;
/// PRINTER_CAPABILITY_VERSION_01
///
/// Windows hosts accept v1 and v2 here; v1 is the lowest-common-denominator
/// and has no additional body, which is the usual choice for virtual printers.
pub const PRINTER_CAPABILITY_VERSION_01: u32 = 0x0000_0001;
/// PORT_CAPABILITY_VERSION_01
///
/// The port capability set has no body beyond its header.
pub const PORT_CAPABILITY_VERSION_01: u32 = 0x0000_0001;

/// [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE flag: ASCII encoding for the DriverName.
///
/// [MS-RDPEPC 2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/993fd26f-b31b-4524-90ec-3efb59445f2a
pub const RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII: u32 = 0x0000_0001;
/// [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE flag: this printer is the default.
pub const RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER: u32 = 0x0000_0002;
/// [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE flag: the printer is a network printer.
pub const RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER: u32 = 0x0000_0004;
/// [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE flag: the printer is a Terminal Services printer.
pub const RDPDR_PRINTER_ANNOUNCE_FLAG_TSPRINTER: u32 = 0x0000_0008;
/// [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE flag: the server should expect XPS output.
pub const RDPDR_PRINTER_ANNOUNCE_FLAG_XPSFORMAT: u32 = 0x0000_0010;

/// Highest `PRN<n>` port number that fits the 7-character preferred DOS name.
const MAX_PRINTER_PORT_NUMBER: u32 = 9999;

/// Default server-side printer driver announced for PostScript virtual printers.
///
/// `MS Publisher Imagesetter` matches FreeRDP's default CUPS printer driver
/// for PostScript redirection. If a target host does not have this driver
/// installed, callers can use the explicit-driver helpers to advertise a
/// different server-side driver.
pub const DEFAULT_PRINTER_DRIVER_NAME: &str = "MS Publisher Imagesetter";
/// Server-side PDF printer driver used by the macOS 14+ printer default.
///
/// The target Windows host still needs this driver installed.
pub const MICROSOFT_PRINT_TO_PDF_DRIVER_NAME: &str = "Microsoft Print to PDF";

impl TryFrom<u16> for CapabilityType {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0001 => Ok(CapabilityType::General),
            0x0002 => Ok(CapabilityType::Printer),
            0x0003 => Ok(CapabilityType::Port),
            0x0004 => Ok(CapabilityType::Drive),
            0x0005 => Ok(CapabilityType::Smartcard),
            _ => Err(invalid_field_err!("try_from", "CapabilityType", "invalid value")),
        }
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum CapabilityData {
    General(GeneralCapabilitySet),
    Printer,
    Port,
    Drive,
    Smartcard,
}

impl CapabilityData {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        match self {
            CapabilityData::General(general) => general.encode(dst),
            _ => Ok(()),
        }
    }

    fn decode(src: &mut ReadCursor<'_>, header: &CapabilityHeader) -> DecodeResult<Self> {
        match header.cap_type {
            CapabilityType::General => Ok(CapabilityData::General(GeneralCapabilitySet::decode(
                src,
                header.version,
            )?)),
            CapabilityType::Printer => Ok(CapabilityData::Printer),
            CapabilityType::Port => Ok(CapabilityData::Port),
            CapabilityType::Drive => Ok(CapabilityData::Drive),
            CapabilityType::Smartcard => Ok(CapabilityData::Smartcard),
        }
    }

    fn size(&self) -> usize {
        match self {
            CapabilityData::General(general) => general.size(),
            CapabilityData::Printer => 0,
            CapabilityData::Port => 0,
            CapabilityData::Drive => 0,
            CapabilityData::Smartcard => 0,
        }
    }
}

/// [2.2.2.7.1] General Capability Set (GENERAL_CAPS_SET)
///
/// [2.2.2.7.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/06c7cb30-303d-4fa2-b396-806df8ac1501
#[derive(Debug, PartialEq, Clone, Copy)]
struct GeneralCapabilitySet {
    version: u32,
    /// MUST be ignored.
    os_type: u32,
    /// SHOULD be ignored.
    os_version: u32,
    /// MUST be set to 1.
    protocol_major_version: u16,
    /// MUST be set to one of the values described by the VersionMinor field
    /// of the [Server Client ID Confirm (section 2.2.2.6)] packet.
    ///
    /// [Server Client ID Confirm (section 2.2.2.6)]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/bbbb9666-6994-4cf6-8e65-0d46eb319c6e
    protocol_minor_version: u16,
    /// See [`IoCode1`].
    io_code_1: IoCode1,
    /// MUST be set to 0.
    io_code_2: u32,
    /// See [`ExtendedPdu`].
    extended_pdu: ExtendedPdu,
    /// See [`ExtraFlags1`].
    extra_flags_1: ExtraFlags1,
    /// MUST be set to 0.
    extra_flags_2: u32,
    /// A 32-bit unsigned integer that specifies the number
    /// of special devices to be redirected before the user
    /// is logged on. Special devices are those that are safe
    /// and/or required to be redirected before a user logs
    /// on (such as smart cards and serial ports).
    special_type_device_cap: u32,
}

impl GeneralCapabilitySet {
    #[expect(clippy::manual_bits)]
    const SIZE: usize = size_of::<u32>() * 8 + size_of::<u16>() * 2;
    const VERSION_01_SIZE: usize = Self::SIZE - size_of::<u32>();

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.os_type);
        dst.write_u32(self.os_version);
        dst.write_u16(self.protocol_major_version);
        dst.write_u16(self.protocol_minor_version);
        dst.write_u32(self.io_code_1.bits());
        dst.write_u32(self.io_code_2);
        dst.write_u32(self.extended_pdu.bits());
        dst.write_u32(self.extra_flags_1.bits());
        dst.write_u32(self.extra_flags_2);
        if self.version == GENERAL_CAPABILITY_VERSION_02 {
            dst.write_u32(self.special_type_device_cap);
        }
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>, version: u32) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::size_for_version(version)?);
        let os_type = src.read_u32();
        let os_version = src.read_u32();
        let protocol_major_version = src.read_u16();
        let protocol_minor_version = src.read_u16();
        let io_code_1 = IoCode1::from_bits_retain(src.read_u32());
        let io_code_2 = src.read_u32();
        let extended_pdu = ExtendedPdu::from_bits_retain(src.read_u32());
        let extra_flags_1 = ExtraFlags1::from_bits_retain(src.read_u32());
        let extra_flags_2 = src.read_u32();
        let special_type_device_cap = if version == GENERAL_CAPABILITY_VERSION_02 {
            src.read_u32()
        } else {
            0
        };

        Ok(Self {
            version,
            os_type,
            os_version,
            protocol_major_version,
            protocol_minor_version,
            io_code_1,
            io_code_2,
            extended_pdu,
            extra_flags_1,
            extra_flags_2,
            special_type_device_cap,
        })
    }

    fn size(&self) -> usize {
        if self.version == GENERAL_CAPABILITY_VERSION_01 {
            Self::VERSION_01_SIZE
        } else {
            Self::SIZE
        }
    }

    fn size_for_version(version: u32) -> DecodeResult<usize> {
        match version {
            GENERAL_CAPABILITY_VERSION_01 => Ok(Self::VERSION_01_SIZE),
            GENERAL_CAPABILITY_VERSION_02 => Ok(Self::SIZE),
            _ => Err(invalid_field_err!(
                "GeneralCapabilitySet::decode",
                "Version",
                "invalid value"
            )),
        }
    }
}

bitflags! {
    /// A 32-bit unsigned integer that identifies a bitmask of the supported I/O requests for the given device.
    /// If the bit is set, the I/O request is allowed. The requests are identified by the MajorFunction field
    /// in the Device I/O Request (section 2.2.1.4) header. This field MUST be set to a valid combination of
    /// the following values.
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct IoCode1: u32 {
        /// Unused, always set.
        const RDPDR_IRP_MJ_CREATE = 0x0000_0001;
        /// Unused, always set.
        const RDPDR_IRP_MJ_CLEANUP = 0x0000_0002;
        /// Unused, always set.
        const RDPDR_IRP_MJ_CLOSE = 0x0000_0004;
        /// Unused, always set.
        const RDPDR_IRP_MJ_READ = 0x0000_0008;
        /// Unused, always set.
        const RDPDR_IRP_MJ_WRITE = 0x0000_0010;
        /// Unused, always set.
        const RDPDR_IRP_MJ_FLUSH_BUFFERS = 0x0000_0020;
        /// Unused, always set.
        const RDPDR_IRP_MJ_SHUTDOWN = 0x0000_0040;
        /// Unused, always set.
        const RDPDR_IRP_MJ_DEVICE_CONTROL = 0x0000_0080;
        /// Unused, always set.
        const RDPDR_IRP_MJ_QUERY_VOLUME_INFORMATION = 0x0000_0100;
        /// Unused, always set.
        const RDPDR_IRP_MJ_SET_VOLUME_INFORMATION = 0x0000_0200;
        /// Unused, always set.
        const RDPDR_IRP_MJ_QUERY_INFORMATION = 0x0000_0400;
        /// Unused, always set.
        const RDPDR_IRP_MJ_SET_INFORMATION = 0x0000_0800;
        /// Unused, always set.
        const RDPDR_IRP_MJ_DIRECTORY_CONTROL = 0x0000_1000;
        /// Unused, always set.
        const RDPDR_IRP_MJ_LOCK_CONTROL = 0x0000_2000;
        /// Enable Query Security requests (IRP_MJ_QUERY_SECURITY).
        const RDPDR_IRP_MJ_QUERY_SECURITY = 0x0000_4000;
        /// Enable Set Security requests (IRP_MJ_SET_SECURITY).
        const RDPDR_IRP_MJ_SET_SECURITY = 0x0000_8000;

        /// Combination of all the required bits.
        const REQUIRED = Self::RDPDR_IRP_MJ_CREATE.bits()
            | Self::RDPDR_IRP_MJ_CLEANUP.bits()
            | Self::RDPDR_IRP_MJ_CLOSE.bits()
            | Self::RDPDR_IRP_MJ_READ.bits()
            | Self::RDPDR_IRP_MJ_WRITE.bits()
            | Self::RDPDR_IRP_MJ_FLUSH_BUFFERS.bits()
            | Self::RDPDR_IRP_MJ_SHUTDOWN.bits()
            | Self::RDPDR_IRP_MJ_DEVICE_CONTROL.bits()
            | Self::RDPDR_IRP_MJ_QUERY_VOLUME_INFORMATION.bits()
            | Self::RDPDR_IRP_MJ_SET_VOLUME_INFORMATION.bits()
            | Self::RDPDR_IRP_MJ_QUERY_INFORMATION.bits()
            | Self::RDPDR_IRP_MJ_SET_INFORMATION.bits()
            | Self::RDPDR_IRP_MJ_DIRECTORY_CONTROL.bits()
            | Self::RDPDR_IRP_MJ_LOCK_CONTROL.bits();


        const _ = !0;
    }
}

bitflags! {
    /// A 32-bit unsigned integer that specifies extended PDU flags.
    /// This field MUST be set as a bitmask of the following values.
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct ExtendedPdu: u32 {
        /// Allow the client to send Client Drive Device List Remove packets.
        const RDPDR_DEVICE_REMOVE_PDUS = 0x0000_0001;
        /// Unused, always set.
        const RDPDR_CLIENT_DISPLAY_NAME_PDU = 0x0000_0002;
        /// Allow the server to send a Server User Logged On packet.
        const RDPDR_USER_LOGGEDON_PDU = 0x0000_0004;

        const _ = !0;
    }
}

bitflags! {
    /// A 32-bit unsigned integer that specifies extended flags.
    /// The extraFlags1 field MUST be set as a bitmask of the following value.
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct ExtraFlags1: u32 {
        /// Optionally present only in the Client Core Capability Response.
        /// Allows the server to send multiple simultaneous read or write requests
        /// on the same file from a redirected file system.
        const ENABLE_ASYNCIO = 0x0000_0001;

        const _ = !0;
    }
}

/// From VersionMinor in [Server Client ID Confirm (section 2.2.2.6)], [2.2.2.3 Client Announce Reply (DR_CORE_CLIENT_ANNOUNCE_RSP)]
///
/// VERSION_MINOR_13 enables the all-ones write-offset append sentinel defined
/// in MS-RDPEFS section 2.2.1.4.4.
///
/// [Server Client ID Confirm (section 2.2.2.6)]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/bbbb9666-6994-4cf6-8e65-0d46eb319c6e
/// [2.2.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/d6fe6d1b-c145-4a6f-99aa-4fe3cdcea398
pub const VERSION_MINOR_RDP51: u16 = 0x0005;
pub const VERSION_MINOR_12: u16 = 0x000C;
pub const VERSION_MINOR_13: u16 = 0x000D;
pub const VERSION_MAJOR: u16 = 0x0001;

/// [2.2.2.9] Client Device List Announce Request (DR_CORE_DEVICELIST_ANNOUNCE_REQ)
/// and [2.2.3.1] Client Device List Announce (DR_DEVICELIST_ANNOUNCE)
///
/// [2.2.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/10ef9ada-cba2-4384-ab60-7b6290ed4a9a
/// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/d8b2bc1c-0207-4c15-abe3-62eaa2afcaf1
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDeviceListAnnounce {
    pub device_list: Vec<DeviceAnnounceHeader>,
}

impl ClientDeviceListAnnounce {
    const FIXED_PART_SIZE: usize = size_of::<u32>(); // DeviceCount

    /// Library users should not typically call this directly, use [`Rdpdr::add_drive`] instead.
    pub(crate) fn new_drive(device_id: u32, name: String) -> Self {
        Self {
            device_list: vec![DeviceAnnounceHeader::new_drive(device_id, name)],
        }
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(cast_length!(
            "ClientDeviceListAnnounce",
            "DeviceCount",
            self.device_list.len(), in: dst)?);

        for dev in self.device_list.iter() {
            dev.encode(dst)?;
        }

        Ok(())
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DR_CORE_DEVICELIST_ANNOUNCE_REQ", in: src, size: Self::FIXED_PART_SIZE);
        let device_count = src.read_u32();
        // No capacity pre-allocation from device_count: it is remote-controlled and each
        // DeviceAnnounceHeader::decode below already bounds-checks against the bytes actually
        // present, so a too-large count fails on the first short read rather than allocating
        // ahead of any validated data.
        let mut device_list = Vec::new();
        for _ in 0..device_count {
            device_list.push(DeviceAnnounceHeader::decode(src)?);
        }

        Ok(Self { device_list })
    }

    pub fn name(&self) -> &'static str {
        "DR_CORE_DEVICELIST_ANNOUNCE_REQ"
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.device_list.iter().map(|d| d.size()).sum::<usize>()
    }
}

/// [2.2.3.2] Client Device List Remove (DR_DEVICELIST_REMOVE)
///
/// [2.2.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/13bd4c0a-e674-47a5-b317-50a835defb55
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDeviceListRemove {
    pub device_list: Vec<u32>,
}

impl ClientDeviceListRemove {
    const FIXED_PART_SIZE: usize = size_of::<u32>(); // DeviceCount

    pub(crate) fn remove_device(device_id: u32) -> Self {
        Self {
            device_list: vec![device_id],
        }
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(cast_length!(
            "ClientDeviceListRemove",
            "DeviceCount",
            self.device_list.len(), in: dst)?);

        for dev in self.device_list.iter() {
            dst.write_u32(*dev)
        }

        Ok(())
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DR_DEVICELIST_REMOVE", in: src, size: Self::FIXED_PART_SIZE);
        let device_count = src.read_u32();
        // No capacity pre-allocation from device_count: it is remote-controlled. Each element
        // is a plain u32, so the ensure_size! below (checked once per element rather than
        // pre-multiplied, avoiding its own overflow on a hostile count) bounds every read.
        let mut device_list = Vec::new();
        for _ in 0..device_count {
            ensure_size!(ctx: "DR_DEVICELIST_REMOVE", in: src, size: size_of::<u32>());
            device_list.push(src.read_u32());
        }

        Ok(Self { device_list })
    }

    pub fn name(&self) -> &'static str {
        "DR_DEVICELIST_REMOVE"
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.device_list.len() * size_of::<u32>()
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct Devices(Vec<DeviceAnnounceHeader>);

impl Devices {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn add_smartcard(&mut self, device_id: u32) {
        self.push(DeviceAnnounceHeader::new_smartcard(device_id));
    }

    /// Announces a file system device the server shares under `name`, as `\\tsclient\<name>` on Windows.
    ///
    /// The name goes as 8-bit characters, null-terminated, as [`DeviceAnnounceHeader::device_data`] describes.
    pub fn add_drive(&mut self, device_id: u32, name: String) {
        self.push(DeviceAnnounceHeader::new_drive(device_id, name));
    }

    /// Announce a virtual printer device to the server.
    ///
    /// Uses sensible defaults for web-client / virtual-printer scenarios:
    /// flagged as the session's default printer, empty PnP name (so the
    /// server resolves the driver from `DriverName`), and
    /// [`DEFAULT_PRINTER_DRIVER_NAME`] as the PostScript driver.
    /// See [`DeviceAnnounceHeader::new_printer`] for the rationale.
    /// Callers needing a different driver should use
    /// [`DeviceAnnounceHeader::new_printer_with_driver`].
    ///
    /// Returns `false`, without adding the printer, when no `PRN<n>` port name is left; see
    /// [`Self::add_printer_announce`].
    pub fn add_printer(&mut self, device_id: u32, print_name: String) -> bool {
        self.add_printer_with_driver(device_id, print_name, DEFAULT_PRINTER_DRIVER_NAME.to_owned())
    }

    /// Announce a virtual printer device with an explicit server-side driver.
    ///
    /// Returns `false`, without adding the printer, when no `PRN<n>` port name is left.
    pub fn add_printer_with_driver(&mut self, device_id: u32, print_name: String, driver_name: String) -> bool {
        self.add_printer_with_driver_and_network(device_id, print_name, driver_name, true)
    }

    /// Announce a printer with an explicit driver and network-queue classification.
    ///
    /// Returns `false`, without adding the printer, when no `PRN<n>` port name is left.
    pub fn add_printer_with_driver_and_network(
        &mut self,
        device_id: u32,
        print_name: String,
        driver_name: String,
        network: bool,
    ) -> bool {
        let flags = RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER
            | if network {
                RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER
            } else {
                0
            };
        self.add_printer_announce(device_id, flags, &driver_name, &print_name, &[])
    }

    /// Announce a printer with explicit flags and cached configuration.
    ///
    /// The printer gets the lowest `PRN<n>` port number not used by another configured printer.
    /// Returns `false`, without adding the printer, when `PRN1` to `PRN9999` are all taken.
    #[must_use]
    pub fn add_printer_announce(
        &mut self,
        device_id: u32,
        flags: u32,
        driver_name: &str,
        print_name: &str,
        cached_config_data: &[u8],
    ) -> bool {
        let Some(port_number) = self.next_printer_port_number() else {
            return false;
        };
        self.push(DeviceAnnounceHeader::new_printer_announce(
            device_id,
            port_number,
            flags,
            driver_name,
            print_name,
            cached_config_data,
        ));
        true
    }

    /// Replaces the announce of an already configured device, keeping its position.
    ///
    /// Returns `false` when no device uses the same device ID.
    pub fn replace_device(&mut self, device: DeviceAnnounceHeader) -> bool {
        match self
            .0
            .iter_mut()
            .find(|existing| existing.device_id == device.device_id)
        {
            Some(existing) => {
                *existing = device;
                true
            }
            None => false,
        }
    }

    /// Returns the announce of a configured device.
    pub fn device(&self, device_id: u32) -> Option<&DeviceAnnounceHeader> {
        self.0.iter().find(|device| device.device_id == device_id)
    }

    fn next_printer_port_number(&self) -> Option<u32> {
        // One pass over the devices; index 0 stands for the unused `PRN0`.
        let mut used = vec![false; usize::try_from(MAX_PRINTER_PORT_NUMBER).ok()? + 1];
        for port_number in self.0.iter().filter_map(DeviceAnnounceHeader::printer_port_number) {
            if let Some(slot) = usize::try_from(port_number).ok().and_then(|index| used.get_mut(index)) {
                *slot = true;
            }
        }
        used.iter()
            .skip(1)
            .position(|used| !used)
            .and_then(|index| u32::try_from(index + 1).ok())
    }

    /// Announces a serial or parallel port under its client-side DOS name, such as `COM1` or `LPT1`.
    ///
    /// `device_type` MUST be [`DeviceType::Serial`] or [`DeviceType::Parallel`].
    pub fn add_port(&mut self, device_id: u32, device_type: DeviceType, dos_name: String) {
        debug_assert!(matches!(device_type, DeviceType::Serial | DeviceType::Parallel));
        self.push(DeviceAnnounceHeader::new_port(device_id, device_type, dos_name));
    }

    pub fn remove_device(&mut self, device_id: u32) -> Option<u32> {
        self.remove(device_id)
    }

    /// Returns the [`DeviceType`] for the given device ID.
    pub fn for_device_type(&self, device_id: u32) -> DecodeResult<DeviceType> {
        if let Some(device_type) = self.0.iter().find(|d| d.device_id == device_id).map(|d| d.device_type) {
            Ok(device_type)
        } else {
            Err(invalid_field_err!(
                "Devices::for_device_type",
                "device_id",
                "no device with that ID"
            ))
        }
    }

    fn push(&mut self, device: DeviceAnnounceHeader) {
        self.0.push(device);
    }

    fn remove(&mut self, device: u32) -> Option<u32> {
        Some(
            self.0
                .remove(
                    self.0
                        .iter()
                        .position(|d: &DeviceAnnounceHeader| d.device_id == device)?,
                )
                .device_id,
        )
    }

    pub fn clone_inner(&self) -> Vec<DeviceAnnounceHeader> {
        self.0.clone()
    }
}

impl Default for Devices {
    fn default() -> Self {
        Self::new()
    }
}

/// [2.2.1.3] Device Announce Header (DEVICE_ANNOUNCE)
///
/// [2.2.1.3]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/32e34332-774b-4ead-8c9d-5d64720d6bf9
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceAnnounceHeader {
    device_type: DeviceType,
    device_id: u32,
    preferred_dos_name: PreferredDosName,
    device_data: Vec<u8>,
}

impl DeviceAnnounceHeader {
    const FIXED_PART_SIZE: usize = size_of::<u32>() * 3 + 8; // DeviceType, DeviceId, DeviceDataLength, PreferredDosName

    pub fn new_smartcard(device_id: u32) -> Self {
        Self {
            device_type: DeviceType::Smartcard,
            device_id,
            // This name is a constant defined by the spec.
            preferred_dos_name: PreferredDosName("SCARD".to_owned()),
            device_data: Vec::new(),
        }
    }

    /// Returns the name a drive announce carries in DeviceData for a drive named `name`.
    ///
    /// [MS-RDPEFS] 2.2.1.3, "Device Announce Header (DEVICE_ANNOUNCE)", lists `<`, `>`, `"`, `/`, `\`
    /// and `|` as invalid in PreferredDosName, and a colon anywhere but at the end.
    /// It sets no such rule for DeviceData, but Windows refuses a drive whose DeviceData name holds one of them.
    /// Like FreeRDP, this function replaces each of them with `_`, and NUL too, since it would end the name early.
    /// Every other character is kept.
    /// The announce writes the result as its UTF-8 bytes followed by a NUL terminator.
    ///
    /// INVARIANT: the result holds none of `<`, `>`, `"`, `/`, `\`, `|` and NUL,
    /// and a colon only as its last character.
    ///
    /// [MS-RDPEFS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/32e34332-774b-4ead-8c9d-5d64720d6bf9
    pub fn announced_drive_name(name: &str) -> String {
        name.char_indices()
            .map(|(i, c)| match c {
                '<' | '>' | '"' | '/' | '\\' | '|' | '\0' => '_',
                // `i` is a byte offset and a colon is one byte,
                // so the colon ends `name` exactly when `i + 1` is its length.
                ':' if i + 1 != name.len() => '_',
                _ => c,
            })
            .collect()
    }

    fn new_drive(device_id: u32, name: String) -> Self {
        // MS-RDPEFS 2.2.3.1 asks for the name in DeviceData as a Unicode string with DRIVE_CAPABILITY_VERSION_02,
        // which this client advertises, but Windows 11 and Windows Server 2022 and 2025 read the field as 8-bit
        // characters: a UTF-16 name shows as its first letter. FreeRDP's client writes the name as 8-bit characters too:
        // the bytes of its UTF-8 name, which Windows Server 2025 shows with the characters outside ASCII intact.
        let mut device_data = Self::announced_drive_name(&name).into_bytes();
        device_data.push(0 /* NUL terminator */);

        Self {
            device_type: DeviceType::Filesystem,
            device_id,
            // PreferredDosName remains mandatory even though the server ignores it when DeviceDataLength is nonzero.
            preferred_dos_name: PreferredDosName::for_drive(&name),
            device_data,
        }
    }

    /// Construct a printer announce with sensible defaults; see
    /// [`Devices::add_printer`] for the policy. Callers with custom
    /// driver requirements should use
    /// [`Self::new_printer_with_driver`].
    pub fn new_printer(device_id: u32, print_name: String) -> Self {
        // `MS Publisher Imagesetter` matches FreeRDP's default CUPS
        // PostScript printer driver, so the announce resolves without
        // needing `UseUniversalPrinterDriverFirst` or the XPS Services
        // feature on hosts where that driver is installed.
        //
        // Trade-off: the server's spooler emits PostScript (not XPS) for
        // jobs on this queue, so consumers of
        // [`RdpdrBackend::handle_printer_io_request`] need a PostScript-to-PDF
        // pipeline (e.g. Ghostscript). Print bytes are passed through
        // verbatim; IronRDP itself is format-agnostic.
        Self::new_printer_with_driver(device_id, print_name, DEFAULT_PRINTER_DRIVER_NAME.to_owned())
    }

    /// Construct a printer announce with an explicit driver name.
    ///
    /// `driver_name` is used by the server to locate a print-driver
    /// package. [`DEFAULT_PRINTER_DRIVER_NAME`] is the default used by
    /// [`Self::new_printer`]. Other commonly-shipping drivers:
    /// `"Microsoft XPS Document Writer"` (XPS; may need
    /// `UseUniversalPrinterDriverFirst` to fall back to Easy Print when
    /// the v3 variant isn't installed), `"Microsoft Print to PDF"`
    /// (Windows 10+), and `"Generic / Text Only"` (all versions).
    ///
    /// Do not pass `"Remote Desktop Easy Print"`; it's a server-side-only
    /// substitute driver and some Windows builds silently drop announces
    /// that name it directly.
    ///
    /// # Panics
    ///
    /// Panics if the encoded UTF-16LE of any name field exceeds
    /// `u32::MAX` bytes. Real printer names are well under 200 bytes,
    /// so this is unreachable in practice.
    pub fn new_printer_with_driver(device_id: u32, print_name: String, driver_name: String) -> Self {
        Self::new_printer_with_driver_and_network(device_id, print_name, driver_name, true)
    }

    /// Construct a printer announce with an explicit driver and network-queue classification.
    ///
    /// # Panics
    ///
    /// Panics if either UTF-16 name exceeds `u32::MAX` encoded bytes.
    pub fn new_printer_with_driver_and_network(
        device_id: u32,
        print_name: String,
        driver_name: String,
        network: bool,
    ) -> Self {
        // [MS-RDPEPC 2.2.2.1] Flags. Mark the single configured queue as the
        // session default and preserve its network classification. We intentionally leave the others off:
        //  - XPSFORMAT (0x10): advertises *client* XPS-consumption support;
        //    our driver is PostScript so this is irrelevant and could nudge
        //    mixed-driver hosts toward the XPS path.
        //  - TSPRINTER (0x08): "printer is from a previous terminal server
        //    session" (i.e. nested-hop re-redirection). We're a first-hop
        //    client, so setting it would be a lie.
        let flags: u32 = RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER
            | if network {
                RDPDR_PRINTER_ANNOUNCE_FLAG_NETWORKPRINTER
            } else {
                0
            };

        Self::new_printer_announce(device_id, 1, flags, &driver_name, &print_name, &[])
    }

    /// Construct a printer announce with explicit flags, port number, and cached configuration.
    ///
    /// `port_number` selects the `PRN<n>` preferred DOS name; [MS-RDPEPC 2.2.2.1] requires `PRN`
    /// followed by digits, so each announced printer needs its own number. `flags` is the
    /// `RDPDR_PRINTER_ANNOUNCE_FLAG_*` combination, and `cached_config_data` is the opaque
    /// `CachedPrinterConfigData` the server previously sent for this printer.
    ///
    /// `DriverName` is always encoded as Unicode, so [`RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII`] is
    /// cleared from `flags`.
    ///
    /// # Panics
    ///
    /// Panics if `port_number` is 0 or above 9999, or if a name or the cached data exceeds
    /// `u32::MAX` encoded bytes.
    pub fn new_printer_announce(
        device_id: u32,
        port_number: u32,
        flags: u32,
        driver_name: &str,
        print_name: &str,
        cached_config_data: &[u8],
    ) -> Self {
        // [MS-RDPEPC 2.2.2.1] RDPDR_PRINTER_ANNOUNCE device_data layout:
        //   Flags            u32 LE
        //   CodePage         u32 LE   (reserved; MUST be ignored)
        //   PnPNameLen       u32 LE   (bytes, includes trailing UTF-16 NUL)
        //   DriverNameLen    u32 LE   (bytes, includes trailing UTF-16 NUL)
        //   PrintNameLen     u32 LE   (bytes, includes trailing UTF-16 NUL)
        //   CachedFieldsLen  u32 LE
        //   PnPName          UTF-16LE, NUL-terminated
        //   DriverName       UTF-16LE, NUL-terminated
        //   PrintName        UTF-16LE, NUL-terminated
        //   CachedFields     opaque bytes
        //
        // FreeRDP leaves PnPName empty and lets the server resolve the queue from
        // DriverName + PrintName. Matching that behavior avoids exercising server-side
        // PnP-name edge cases.
        assert!(
            (1..=MAX_PRINTER_PORT_NUMBER).contains(&port_number),
            "printer port number must fit the PRN<n> DOS name"
        );

        let flags = flags & !RDPDR_PRINTER_ANNOUNCE_FLAG_ASCII;
        let driver_name_bytes = utf16le_with_nul(driver_name);
        let print_name_bytes = utf16le_with_nul(print_name);
        let code_page: u32 = 0;
        let pnp_name_len: u32 = 0;

        let mut device_data = Vec::with_capacity(
            4 /* Flags */
                + 4 /* CodePage */
                + 4 /* PnPNameLen */
                + 4 /* DriverNameLen */
                + 4 /* PrintNameLen */
                + 4 /* CachedFieldsLen */
                + driver_name_bytes.len()
                + print_name_bytes.len()
                + cached_config_data.len(),
        );
        device_data.extend_from_slice(&flags.to_le_bytes());
        device_data.extend_from_slice(&code_page.to_le_bytes());
        device_data.extend_from_slice(&pnp_name_len.to_le_bytes());
        device_data.extend_from_slice(
            &u32::try_from(driver_name_bytes.len())
                .expect("DriverName length fits in u32")
                .to_le_bytes(),
        );
        device_data.extend_from_slice(
            &u32::try_from(print_name_bytes.len())
                .expect("PrintName length fits in u32")
                .to_le_bytes(),
        );
        device_data.extend_from_slice(
            &u32::try_from(cached_config_data.len())
                .expect("CachedFields length fits in u32")
                .to_le_bytes(),
        );
        device_data.extend_from_slice(&driver_name_bytes);
        device_data.extend_from_slice(&print_name_bytes);
        device_data.extend_from_slice(cached_config_data);

        Self {
            device_type: DeviceType::Print,
            device_id,
            // Per spec: when DeviceDataLength is non-zero PreferredDosName
            // is ignored, but it still needs a value that wouldn't trip
            // the character validator (forbidden: < > " / \ |; colon only
            // at end). [MS-RDPEPC 2.2.2.1] requires "PRN" followed by digits.
            preferred_dos_name: PreferredDosName(format!("PRN{port_number}")),
            device_data,
        }
    }

    /// Construct a port announce as described by [MS-RDPESP 2.2.2.1].
    ///
    /// `dos_name` is the client-side port name, such as `COM1` or `LPT1`. Ports carry no
    /// device data, so the name is only sent in the 7-character PreferredDosName field and
    /// longer names are truncated.
    ///
    /// [MS-RDPESP 2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpesp/
    fn new_port(device_id: u32, device_type: DeviceType, dos_name: String) -> Self {
        Self {
            device_type,
            device_id,
            preferred_dos_name: PreferredDosName(dos_name),
            device_data: Vec::new(),
        }
    }

    /// Returns the `PRN<n>` port number of a printer announce.
    pub(crate) fn printer_port_number(&self) -> Option<u32> {
        if self.device_type != DeviceType::Print {
            return None;
        }
        self.preferred_dos_name.0.strip_prefix("PRN")?.parse().ok()
    }

    /// Returns the announced device type.
    pub fn device_type(&self) -> DeviceType {
        self.device_type
    }

    pub fn device_id(&self) -> u32 {
        self.device_id
    }

    /// The device's preferred DOS name, with the ASCII null padding trimmed off.
    pub fn preferred_dos_name(&self) -> &str {
        &self.preferred_dos_name.0
    }

    /// Decodes the printer-specific announce data of a [`DeviceType::Print`] device.
    ///
    /// Returns `None` for any other device type, whose announce data this crate does not decode.
    pub fn printer_announce(&self) -> Option<DecodeResult<PrinterAnnounce>> {
        (self.device_type == DeviceType::Print).then(|| PrinterAnnounce::decode_device_data(&self.device_data))
    }

    /// Device-type-specific announce data, as the client sent it.
    ///
    /// For [`DeviceType::Print`], [`Self::printer_announce`] decodes it.
    /// For [`DeviceType::Filesystem`], the full drive name, null-terminated, as 8-bit characters.
    /// [2.2.3.1] Client Device List Announce (DR_DEVICELIST_ANNOUNCE) asks for a null-terminated Unicode string, but
    /// Windows reads the field as 8-bit characters, so a UTF-16 name shows as its first letter.
    /// Characters outside ASCII go as their UTF-8 bytes; a NUL, and the characters a device name may not contain,
    /// become `_`.
    ///
    /// [2.2.3.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/d8b2bc1c-0207-4c15-abe3-62eaa2afcaf1
    pub fn device_data(&self) -> &[u8] {
        &self.device_data
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(self.device_type.into());
        dst.write_u32(self.device_id);
        self.preferred_dos_name.encode(dst)?;
        dst.write_u32(cast_length!(
            "DeviceAnnounceHeader",
            "DeviceDataLength",
            self.device_data.len(), in: dst)?);
        dst.write_slice(&self.device_data);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DeviceAnnounceHeader", in: src, size: Self::FIXED_PART_SIZE);
        let device_type = DeviceType::try_from(src.read_u32())?;
        let device_id = src.read_u32();
        let preferred_dos_name = PreferredDosName::decode(src)?;
        let device_data_len = cast_length!("DeviceAnnounceHeader", "DeviceDataLength", src.read_u32())?;
        ensure_size!(ctx: "DeviceAnnounceHeader", in: src, size: device_data_len);
        let device_data = src.read_slice(device_data_len).to_vec();

        Ok(Self {
            device_type,
            device_id,
            preferred_dos_name,
            device_data,
        })
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.device_data.len()
    }
}

fn utf16le_with_nul(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((s.len() + 1) * 2 /* 2 bytes per UTF-16 unit */);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&[0, 0] /* UTF-16 NUL terminator */);
    out
}

/// From ["PreferredDosName"](https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/32e34332-774b-4ead-8c9d-5d64720d6bf9):
///
/// PreferredDosName (8 bytes): A string of ASCII characters (with a maximum length of eight characters) that represents the name of the device as it appears on the client. This field MUST be null-terminated, so the maximum device name is 7 characters long. The following characters are considered invalid for the PreferredDosName field:
///
/// <, >, ", /, \, |
///
/// If any of these characters are present, the DR_CORE_DEVICE_ANNOUNC_RSP packet for this device (section 2.2.2.1) will be sent with STATUS_ACCESS_DENIED set in the ResultCode field.
///
/// If DeviceType is set to RDPDR_DTYP_SMARTCARD, the PreferredDosName MUST be set to "SCARD".
///
/// Note A column character, ":", is valid only when present at the end of the PreferredDosName field, otherwise it is also considered invalid.
#[derive(Debug, PartialEq, Clone)]
struct PreferredDosName(String);

impl PreferredDosName {
    fn for_drive(name: &str) -> Self {
        let mut preferred = String::with_capacity(7);
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '-' | '.') {
                preferred.push(ch);
            } else if ch == ':' && preferred.len() < 7 {
                preferred.push(ch);
                break;
            } else {
                break;
            }

            if preferred.len() == 7 {
                break;
            }
        }

        if preferred.is_empty() {
            preferred.push_str("DRIVE");
        }

        Self(preferred)
    }

    const SIZE: usize = 8;

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        write_string_to_cursor(dst, &self.format(), CharacterSet::Ansi, false)
    }

    /// Decodes the fixed 8-byte ASCII field, trimming the null padding.
    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "PreferredDosName", in: src, size: Self::SIZE);
        let raw = decode_string(src.read_slice(Self::SIZE), CharacterSet::Ansi, false)?;
        let trimmed = raw.trim_end_matches('\u{0}').to_owned();

        Ok(Self(trimmed))
    }

    /// Returns the underlying String with a maximum length of 7 characters plus a null terminator.
    fn format(&self) -> String {
        let mut name: &str = &self.0;
        if name.len() > 7 {
            name = name
                .get(..7)
                .expect("index is guaranteed to be on a UTF-8 boundary for a string of ASCII characters");
        }
        format!("{name:\x00<8}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u32)]
pub enum DeviceType {
    /// RDPDR_DTYP_SERIAL
    Serial = 0x0000_0001,
    /// RDPDR_DTYP_PARALLEL
    Parallel = 0x0000_0002,
    /// RDPDR_DTYP_PRINT
    Print = 0x0000_0004,
    /// RDPDR_DTYP_FILESYSTEM
    Filesystem = 0x0000_0008,
    /// RDPDR_DTYP_SMARTCARD
    Smartcard = 0x0000_0020,
}

impl From<DeviceType> for u32 {
    #[expect(
        clippy::as_conversions,
        reason = "guarantees discriminant layout, and as is the only way to cast enum -> primitive"
    )]
    fn from(device_type: DeviceType) -> Self {
        device_type as u32
    }
}

impl TryFrom<u32> for DeviceType {
    type Error = DecodeError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0x0000_0001 => Ok(DeviceType::Serial),
            0x0000_0002 => Ok(DeviceType::Parallel),
            0x0000_0004 => Ok(DeviceType::Print),
            0x0000_0008 => Ok(DeviceType::Filesystem),
            0x0000_0020 => Ok(DeviceType::Smartcard),
            _ => Err(invalid_field_err!("try_from", "DeviceType", "invalid value")),
        }
    }
}

/// [2.2.2.1] Server Device Announce Response (DR_CORE_DEVICE_ANNOUNCE_RSP)
///
/// [2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/a4c0b619-6e87-4721-bdc4-5d2db7f485f3
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDeviceAnnounceResponse {
    pub device_id: u32,
    pub result_code: NtStatus,
}

impl ServerDeviceAnnounceResponse {
    const NAME: &'static str = "DR_CORE_DEVICE_ANNOUNCE_RSP";
    const FIXED_PART_SIZE: usize = size_of::<u32>() * 2; // DeviceId, ResultCode

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.device_id);
        dst.write_u32(self.result_code.into());
        Ok(())
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let device_id = src.read_u32();
        let result_code = NtStatus::from(src.read_u32());

        Ok(Self { device_id, result_code })
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// [2.3.1] NTSTATUS Values
///
/// Windows defines an absolutely massive list of potential NTSTATUS values.
/// This enum includes some basic ones for communicating with the RDP server.
///
/// [2.3.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-erref/596a1078-e883-4972-9bbc-49e60bebca55
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NtStatus(u32);

impl NtStatus {
    /// STATUS_SUCCESS
    pub const SUCCESS: Self = Self(0x0000_0000);
    /// STATUS_UNSUCCESSFUL
    pub const UNSUCCESSFUL: Self = Self(0xC000_0001);
    /// STATUS_NOT_IMPLEMENTED
    pub const NOT_IMPLEMENTED: Self = Self(0xC000_0002);
    /// STATUS_INVALID_DEVICE_REQUEST
    pub const INVALID_DEVICE_REQUEST: Self = Self(0xC000_0010);
    /// STATUS_NO_MORE_FILES
    pub const NO_MORE_FILES: Self = Self(0x8000_0006);
    /// STATUS_OBJECT_NAME_COLLISION
    pub const OBJECT_NAME_COLLISION: Self = Self(0xC000_0035);
    /// STATUS_ACCESS_DENIED
    pub const ACCESS_DENIED: Self = Self(0xC000_0022);
    /// STATUS_BUFFER_TOO_SMALL
    pub const BUFFER_TOO_SMALL: Self = Self(0xC000_0023);
    /// STATUS_BUFFER_OVERFLOW
    pub const BUFFER_OVERFLOW: Self = Self(0x8000_0005);
    /// STATUS_PRIVILEGE_NOT_HELD
    pub const PRIVILEGE_NOT_HELD: Self = Self(0xC000_0061);
    /// STATUS_NOT_A_DIRECTORY
    pub const NOT_A_DIRECTORY: Self = Self(0xC000_0103);
    /// STATUS_NO_SUCH_FILE
    pub const NO_SUCH_FILE: Self = Self(0xC000_000F);
    /// STATUS_NOT_SUPPORTED
    pub const NOT_SUPPORTED: Self = Self(0xC000_00BB);
    /// STATUS_DIRECTORY_NOT_EMPTY
    pub const DIRECTORY_NOT_EMPTY: Self = Self(0xC000_0101);
    /// STATUS_INVALID_HANDLE
    pub const INVALID_HANDLE: Self = Self(0xC000_0008);
    /// STATUS_INVALID_PARAMETER
    pub const INVALID_PARAMETER: Self = Self(0xC000_000D);
    /// STATUS_END_OF_FILE
    pub const END_OF_FILE: Self = Self(0xC000_0011);
    /// STATUS_OBJECT_NAME_INVALID
    pub const OBJECT_NAME_INVALID: Self = Self(0xC000_0033);
    /// STATUS_OBJECT_PATH_NOT_FOUND
    pub const OBJECT_PATH_NOT_FOUND: Self = Self(0xC000_003A);
    /// STATUS_SHARING_VIOLATION
    pub const SHARING_VIOLATION: Self = Self(0xC000_0043);
    /// STATUS_LOCK_NOT_GRANTED
    pub const LOCK_NOT_GRANTED: Self = Self(0xC000_0055);
    /// STATUS_DISK_FULL
    pub const DISK_FULL: Self = Self(0xC000_007F);
    /// STATUS_FILE_IS_A_DIRECTORY
    pub const FILE_IS_A_DIRECTORY: Self = Self(0xC000_00BA);
    /// STATUS_CANCELLED
    pub const CANCELLED: Self = Self(0xC000_0120);
    /// STATUS_DELETE_PENDING
    pub const DELETE_PENDING: Self = Self(0xC000_0056);
    /// STATUS_MEDIA_WRITE_PROTECTED
    pub const MEDIA_WRITE_PROTECTED: Self = Self(0xC000_00A2);
    /// STATUS_INSUFFICIENT_RESOURCES
    pub const INSUFFICIENT_RESOURCES: Self = Self(0xC000_009A);
}

impl Debug for NtStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            NtStatus::SUCCESS => write!(f, "STATUS_SUCCESS"),
            NtStatus::UNSUCCESSFUL => write!(f, "STATUS_UNSUCCESSFUL"),
            NtStatus::NOT_IMPLEMENTED => write!(f, "STATUS_NOT_IMPLEMENTED"),
            NtStatus::INVALID_DEVICE_REQUEST => write!(f, "STATUS_INVALID_DEVICE_REQUEST"),
            NtStatus::NO_MORE_FILES => write!(f, "STATUS_NO_MORE_FILES"),
            NtStatus::OBJECT_NAME_COLLISION => write!(f, "STATUS_OBJECT_NAME_COLLISION"),
            NtStatus::ACCESS_DENIED => write!(f, "STATUS_ACCESS_DENIED"),
            NtStatus::BUFFER_TOO_SMALL => write!(f, "STATUS_BUFFER_TOO_SMALL"),
            NtStatus::BUFFER_OVERFLOW => write!(f, "STATUS_BUFFER_OVERFLOW"),
            NtStatus::PRIVILEGE_NOT_HELD => write!(f, "STATUS_PRIVILEGE_NOT_HELD"),
            NtStatus::NOT_A_DIRECTORY => write!(f, "STATUS_NOT_A_DIRECTORY"),
            NtStatus::NO_SUCH_FILE => write!(f, "STATUS_NO_SUCH_FILE"),
            NtStatus::NOT_SUPPORTED => write!(f, "STATUS_NOT_SUPPORTED"),
            NtStatus::DIRECTORY_NOT_EMPTY => write!(f, "STATUS_DIRECTORY_NOT_EMPTY"),
            NtStatus::INVALID_HANDLE => write!(f, "STATUS_INVALID_HANDLE"),
            NtStatus::INVALID_PARAMETER => write!(f, "STATUS_INVALID_PARAMETER"),
            NtStatus::END_OF_FILE => write!(f, "STATUS_END_OF_FILE"),
            NtStatus::OBJECT_NAME_INVALID => write!(f, "STATUS_OBJECT_NAME_INVALID"),
            NtStatus::OBJECT_PATH_NOT_FOUND => write!(f, "STATUS_OBJECT_PATH_NOT_FOUND"),
            NtStatus::SHARING_VIOLATION => write!(f, "STATUS_SHARING_VIOLATION"),
            NtStatus::LOCK_NOT_GRANTED => write!(f, "STATUS_LOCK_NOT_GRANTED"),
            NtStatus::DISK_FULL => write!(f, "STATUS_DISK_FULL"),
            NtStatus::FILE_IS_A_DIRECTORY => write!(f, "STATUS_FILE_IS_A_DIRECTORY"),
            NtStatus::CANCELLED => write!(f, "STATUS_CANCELLED"),
            NtStatus::DELETE_PENDING => write!(f, "STATUS_DELETE_PENDING"),
            NtStatus::MEDIA_WRITE_PROTECTED => write!(f, "STATUS_MEDIA_WRITE_PROTECTED"),
            NtStatus::INSUFFICIENT_RESOURCES => write!(f, "STATUS_INSUFFICIENT_RESOURCES"),
            _ => write!(f, "NtStatus({:#010X})", self.0),
        }
    }
}

impl From<u32> for NtStatus {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<NtStatus> for u32 {
    fn from(status: NtStatus) -> Self {
        status.0
    }
}

/// [2.2.1.4] Device I/O Request (DR_DEVICE_IOREQUEST)
///
/// [2.2.1.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/a087ffa8-d0d5-4874-ac7b-0494f63e2d5d
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceIoRequest {
    pub device_id: u32,
    pub file_id: u32,
    pub completion_id: u32,
    pub major_function: MajorFunction,
    pub minor_function: MinorFunction,
}

impl DeviceIoRequest {
    const NAME: &'static str = "DR_DEVICE_IOREQUEST";
    const FIXED_PART_SIZE: usize = size_of::<u32>() * 5; // DeviceId, FileId, CompletionId, MajorFunction, MinorFunction

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.device_id);
        dst.write_u32(self.file_id);
        dst.write_u32(self.completion_id);
        dst.write_u32(self.major_function.into());
        dst.write_u32(self.minor_function.into());
        Ok(())
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Self::decode_or_unknown(src)?.map_err(|_| invalid_field_err!("try_from", "MajorFunction", "unsupported value"))
    }

    /// Decodes a header like [`Self::decode`], but returns a well-formed header whose MajorFunction
    /// this crate does not know as an [`UnknownMajorFunctionRequest`] instead of an error, so that
    /// it can be completed with a failure status.
    pub(crate) fn decode_or_unknown(
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Result<Self, UnknownMajorFunctionRequest>> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let device_id = src.read_u32();
        let file_id = src.read_u32();
        let completion_id = src.read_u32();
        let major_function = src.read_u32();
        let minor_function = MinorFunction::from(src.read_u32());

        let Ok(major_function) = MajorFunction::try_from(major_function) else {
            return Ok(Err(UnknownMajorFunctionRequest {
                device_id,
                completion_id,
                major_function,
            }));
        };

        Ok(Ok(Self {
            device_id,
            file_id,
            completion_id,
            major_function,
            minor_function,
        }))
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// A [`DeviceIoRequest`] header whose MajorFunction is not a [`MajorFunction`] this crate knows.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct UnknownMajorFunctionRequest {
    pub(crate) device_id: u32,
    pub(crate) completion_id: u32,
    pub(crate) major_function: u32,
}

/// See [`DeviceIoRequest`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u32)]
pub enum MajorFunction {
    /// IRP_MJ_CREATE
    Create = 0x0000_0000,
    /// IRP_MJ_CLOSE
    Close = 0x0000_0002,
    /// IRP_MJ_READ
    Read = 0x0000_0003,
    /// IRP_MJ_WRITE
    Write = 0x0000_0004,
    /// IRP_MJ_FLUSH_BUFFERS
    FlushBuffers = 0x0000_0009,
    /// IRP_MJ_DEVICE_CONTROL
    DeviceControl = 0x0000_000e,
    /// IRP_MJ_QUERY_VOLUME_INFORMATION
    QueryVolumeInformation = 0x0000_000a,
    /// IRP_MJ_SET_VOLUME_INFORMATION
    SetVolumeInformation = 0x0000_000b,
    /// IRP_MJ_QUERY_INFORMATION
    QueryInformation = 0x0000_0005,
    /// IRP_MJ_SET_INFORMATION
    SetInformation = 0x0000_0006,
    /// IRP_MJ_DIRECTORY_CONTROL
    DirectoryControl = 0x0000_000c,
    /// IRP_MJ_LOCK_CONTROL
    LockControl = 0x0000_0011,
    /// IRP_MJ_QUERY_SECURITY
    QuerySecurity = 0x0000_0014,
    /// IRP_MJ_SET_SECURITY
    SetSecurity = 0x0000_0015,
}

impl TryFrom<u32> for MajorFunction {
    type Error = DecodeError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0x0000_0000 => Ok(MajorFunction::Create),
            0x0000_0002 => Ok(MajorFunction::Close),
            0x0000_0003 => Ok(MajorFunction::Read),
            0x0000_0004 => Ok(MajorFunction::Write),
            0x0000_0009 => Ok(MajorFunction::FlushBuffers),
            0x0000_000e => Ok(MajorFunction::DeviceControl),
            0x0000_000a => Ok(MajorFunction::QueryVolumeInformation),
            0x0000_000b => Ok(MajorFunction::SetVolumeInformation),
            0x0000_0005 => Ok(MajorFunction::QueryInformation),
            0x0000_0006 => Ok(MajorFunction::SetInformation),
            0x0000_000c => Ok(MajorFunction::DirectoryControl),
            0x0000_0011 => Ok(MajorFunction::LockControl),
            0x0000_0014 => Ok(MajorFunction::QuerySecurity),
            0x0000_0015 => Ok(MajorFunction::SetSecurity),
            _ => Err(invalid_field_err!("try_from", "MajorFunction", "unsupported value")),
        }
    }
}

impl From<MajorFunction> for u32 {
    #[expect(
        clippy::as_conversions,
        reason = "guarantees discriminant layout, and as is the only way to cast enum -> primitive"
    )]
    fn from(major_function: MajorFunction) -> Self {
        major_function as u32
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
/// A 32-bit unsigned integer. This field is valid only when the MajorFunction field is
/// set to IRP_MJ_DIRECTORY_CONTROL. If the MajorFunction field is set to another value,
/// the MinorFunction field value SHOULD be 0x00000000; otherwise, the MinorFunction
/// field MUST have one of the following values:
///
/// 1. [`MinorFunction::IRP_MN_QUERY_DIRECTORY`]
/// 2. [`MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY`]
pub struct MinorFunction(u32);

impl MinorFunction {
    pub const IRP_MN_QUERY_DIRECTORY: Self = Self(0x00000001);
    pub const IRP_MN_NOTIFY_CHANGE_DIRECTORY: Self = Self(0x00000002);
}

impl Debug for MinorFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            MinorFunction::IRP_MN_QUERY_DIRECTORY => write!(f, "IRP_MN_QUERY_DIRECTORY"),
            MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY => write!(f, "IRP_MN_NOTIFY_CHANGE_DIRECTORY"),
            _ => write!(f, "MinorFunction({:#010X})", self.0),
        }
    }
}

impl From<u32> for MinorFunction {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<MinorFunction> for u32 {
    fn from(minor_function: MinorFunction) -> Self {
        minor_function.0
    }
}

/// [2.2.1.4.5] Device Control Request (DR_CONTROL_REQ)
///
/// [2.2.1.4.5]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/30662c80-ec6e-4ed1-9004-2e6e367bb59f
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceControlRequest<T: IoCtlCode> {
    pub header: DeviceIoRequest,
    pub output_buffer_length: u32,
    pub input_buffer_length: u32,
    pub io_control_code: T,
}

/// A decoded device-control request together with its opaque input payload.
///
/// This preserves the established [`DeviceControlRequest`] public struct shape
/// for downstream source compatibility while letting consumers that need
/// control data retain the exact bytes declared on the wire.
#[derive(Debug, PartialEq, Clone)]
pub struct DecodedDeviceControlRequest<T: IoCtlCode> {
    pub request: DeviceControlRequest<T>,
    pub input_buffer: Vec<u8>,
}

impl<T: IoCtlCode> DeviceControlRequest<T>
where
    T::Error: ironrdp_error::Source,
{
    const HEADERLESS_SIZE: usize = 4 // OutputBufferLength
        + 4 // InputBufferLength
        + 4 // IoControlCode
        + 20; // Additional 20 bytes for padding

    pub fn decode(header: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DeviceControlRequest", in: src, size: Self::HEADERLESS_SIZE);
        let output_buffer_length = src.read_u32();
        let input_buffer_length = src.read_u32();
        let io_control_code = T::try_from(src.read_u32()).map_err(|e| {
            error!("Failed to parse IoCtlCode");
            invalid_field_err_with_source(
                "DeviceControlRequest",
                "IoCtlCode",
                "invalid IoCtlCode",
                Some(src.pos()),
                e,
            )
        })?;

        // Padding (20 bytes): An array of 20 bytes. Reserved. This field can be set to any value and MUST be ignored.
        read_padding!(src, 20);

        Ok(Self {
            header,
            output_buffer_length,
            input_buffer_length,
            io_control_code,
        })
    }

    /// Decodes a request and returns its exact opaque input buffer.
    pub fn decode_with_input_buffer(
        header: DeviceIoRequest,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<DecodedDeviceControlRequest<T>> {
        let request = Self::decode(header, src)?;
        let input_buffer_size: usize = cast_length!(
            "DeviceControlRequest",
            "input_buffer_length",
            request.input_buffer_length
        )?;
        ensure_size!(ctx: "DeviceControlRequest", in: src, size: input_buffer_size);
        let input_buffer = src.read_slice(input_buffer_size).to_vec();

        Ok(DecodedDeviceControlRequest { request, input_buffer })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "DeviceControlRequest", in: dst, size: self.size());
        self.header.encode(dst)?;
        dst.write_u32(self.output_buffer_length);
        dst.write_u32(self.input_buffer_length);
        dst.write_u32(self.io_control_code.into());
        write_padding!(dst, 20); // Padding
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.header.size() + Self::HEADERLESS_SIZE
    }
}

/// A 32-bit unsigned integer. This field is specific to the redirected device.
pub trait IoCtlCode: TryFrom<u32> + Into<u32> + Copy {}

/// An IoCtlCode that can be used when the IoCtlCode is not known
/// or not important.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct AnyIoCtlCode(pub u32);

impl TryFrom<u32> for AnyIoCtlCode {
    type Error = PduError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Ok(Self(value))
    }
}

impl From<AnyIoCtlCode> for u32 {
    fn from(value: AnyIoCtlCode) -> Self {
        value.0
    }
}

impl IoCtlCode for AnyIoCtlCode {}

/// [2.2.1.5.5] Device Control Response (DR_CONTROL_RSP)
///
/// [2.2.1.5.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/a00fbce4-95bb-4e15-8182-be2b5ef9076a
#[derive(Debug)]
pub struct DeviceControlResponse {
    pub device_io_reply: DeviceIoResponse,
    /// A value of `None` represents an empty buffer,
    /// such as can be seen in FreeRDP [here].
    ///
    /// [here]: https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L677-L684
    pub output_buffer: Option<Box<dyn rpce::Encode>>,
}

impl DeviceControlResponse {
    const NAME: &'static str = "DR_CONTROL_RSP";

    /// A value of `None` for `output_buffer` represents an empty buffer,
    /// such as can be seen in FreeRDP [here].
    ///
    /// [here]: https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L677-L684
    pub fn new<T: IoCtlCode>(
        req: DeviceControlRequest<T>,
        io_status: NtStatus,
        output_buffer: Option<Box<dyn rpce::Encode>>,
    ) -> Self {
        Self {
            device_io_reply: DeviceIoResponse {
                device_id: req.header.device_id,
                completion_id: req.header.completion_id,
                io_status,
            },
            output_buffer,
        }
    }

    /// Completes a device-control request with output bytes produced outside this crate,
    /// such as the buffer a local driver returned. An empty buffer encodes as no output.
    pub fn with_raw_output(device_io_request: DeviceIoRequest, io_status: NtStatus, output: Vec<u8>) -> Self {
        let output_buffer: Option<Box<dyn rpce::Encode>> = if output.is_empty() {
            None
        } else {
            Some(Box::new(RawOutputBuffer(output)))
        };

        Self {
            device_io_reply: DeviceIoResponse::new(device_io_request, io_status),
            output_buffer,
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        if let Some(output_buffer) = &self.output_buffer {
            dst.write_u32(cast_length!(
                "DeviceControlResponse",
                "OutputBufferLength",
                output_buffer.size(), in: dst)?);
            output_buffer.encode(dst)?;
        } else {
            dst.write_u32(0); // OutputBufferLength
        }

        Ok(())
    }

    /// Decodes the response body. The output buffer's real structure is IOCTL-specific NDR
    /// content (per MS-RDPEFS 2.2.1.5.5) that only the caller who issued the original
    /// `DeviceControlRequest` can interpret, so it is decoded as raw bytes rather than into a
    /// typed [`rpce::Encode`] the way [`Self::new`]'s caller supplies on the encode side.
    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let output_buffer_length = cast_length!(Self::NAME, "OutputBufferLength", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: output_buffer_length);
        let output_buffer = if output_buffer_length == 0 {
            None
        } else {
            let raw: Box<dyn rpce::Encode> = Box::new(RawOutputBuffer(src.read_slice(output_buffer_length).to_vec()));
            Some(raw)
        };

        Ok(Self {
            device_io_reply,
            output_buffer,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
            + 4 // OutputBufferLength
            + if let Some(output_buffer) = &self.output_buffer {
                output_buffer.size() // OutputBuffer
            } else {
                0 // OutputBuffer
            }
    }
}

/// A [`DeviceControlResponse::output_buffer`] decoded as opaque bytes rather than a typed
/// IOCTL-specific structure. See [`DeviceControlResponse::decode`].
#[derive(Debug)]
struct RawOutputBuffer(Vec<u8>);

impl ironrdp_core::Encode for RawOutputBuffer {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RawOutputBuffer"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl rpce::Encode for RawOutputBuffer {}

/// [2.2.1.5] Device I/O Response (DR_DEVICE_IOCOMPLETION)
///
/// [2.2.1.5]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/1c412a84-0776-4984-b35c-3f0445fcae65
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceIoResponse {
    pub device_id: u32,
    pub completion_id: u32,
    pub io_status: NtStatus,
}

impl DeviceIoResponse {
    const FIXED_PART_SIZE: usize = size_of::<u32>() * 3; // DeviceId, CompletionId, IoStatus

    pub fn new(device_io_request: DeviceIoRequest, io_status: NtStatus) -> Self {
        Self {
            device_id: device_io_request.device_id,
            completion_id: device_io_request.completion_id,
            io_status,
        }
    }

    pub fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DeviceIoResponse", in: src, size: Self::FIXED_PART_SIZE);
        let device_id = src.read_u32();
        let completion_id = src.read_u32();
        let io_status = NtStatus::from(src.read_u32());

        Ok(Self {
            device_id,
            completion_id,
            io_status,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.device_id);
        dst.write_u32(self.completion_id);
        dst.write_u32(self.io_status.into());
        Ok(())
    }

    pub fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// Outcome of decoding a drive request whose information class field may name a class outside
/// the values that request "MUST contain".
enum ClassDecode<T> {
    Supported(T),
    /// The class is not supported. The rest of the request, including its declared buffer, has
    /// been consumed.
    Unsupported {
        device_io_request: DeviceIoRequest,
        /// The request's buffer length field (Length or PathLength).
        length: u32,
    },
}

impl<T> ClassDecode<T> {
    /// Rejects an unsupported class as an invalid `field`, as the public decoders do.
    fn supported_or_invalid(self, context: &'static str, field: &'static str) -> DecodeResult<T> {
        match self {
            Self::Supported(req) => Ok(req),
            Self::Unsupported { .. } => Err(invalid_field_err!(context, field, "received invalid level")),
        }
    }
}

/// A well-formed drive request asking for an operation or an information class this crate does
/// not implement.
pub(crate) enum UnsupportedDriveIoRequest {
    /// IRP_MJ_SET_VOLUME_INFORMATION, which this crate never performs.
    SetVolumeInformation {
        device_io_request: DeviceIoRequest,
        /// The request's Length field, which the response MUST echo.
        length: u32,
    },
    SetInformation {
        device_io_request: DeviceIoRequest,
        /// The request's Length field, which the response MUST echo.
        length: u32,
    },
    QueryVolumeInformation(DeviceIoRequest),
    QueryDirectory(DeviceIoRequest),
    /// IRP_MJ_DIRECTORY_CONTROL with a MinorFunction MS-RDPEFS does not describe.
    DirectoryControl(DeviceIoRequest),
}

/// [2.2.3.3] Server Drive I/O Request (DR_DRIVE_CORE_DEVICE_IOREQUEST)
///
/// [2.2.3.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/89bb51af-c54d-40fb-81c1-d1bb353c4536
#[derive(Debug, PartialEq, Clone)]
pub enum ServerDriveIoRequest {
    ServerCreateDriveRequest(DeviceCreateRequest),
    ServerDriveQueryInformationRequest(ServerDriveQueryInformationRequest),
    DeviceCloseRequest(DeviceCloseRequest),
    ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest),
    ServerDriveNotifyChangeDirectoryRequest(ServerDriveNotifyChangeDirectoryRequest),
    ServerDriveQueryVolumeInformationRequest(ServerDriveQueryVolumeInformationRequest),
    DeviceControlRequest(DeviceControlRequest<AnyIoCtlCode>),
    DeviceReadRequest(DeviceReadRequest),
    DeviceWriteRequest(DeviceWriteRequest),
    DeviceFlushBuffersRequest(DeviceFlushBuffersRequest),
    ServerDriveSetInformationRequest(ServerDriveSetInformationRequest),
    ServerDriveLockControlRequest(ServerDriveLockControlRequest),
    ServerDriveQuerySecurityRequest(ServerDriveQuerySecurityRequest),
    ServerDriveSetSecurityRequest(ServerDriveSetSecurityRequest),
}

impl ServerDriveIoRequest {
    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        match Self::decode_or_unsupported(dev_io_req, src)? {
            Ok(req) => Ok(req),
            Err(UnsupportedDriveIoRequest::SetVolumeInformation { .. }) => Err(unsupported_value_err!(
                "ServerDriveIoRequest::decode",
                "MajorFunction",
                "unsupported value".to_owned()
            )),
            // If MajorFunction is set to IRP_MJ_DIRECTORY_CONTROL and MinorFunction is set to any other value, we've encountered a server bug.
            Err(UnsupportedDriveIoRequest::DirectoryControl(_)) => Err(invalid_field_err!(
                "ServerDriveIoRequest::decode",
                "MinorFunction",
                "invalid value"
            )),
            Err(
                UnsupportedDriveIoRequest::SetInformation { .. }
                | UnsupportedDriveIoRequest::QueryVolumeInformation(_)
                | UnsupportedDriveIoRequest::QueryDirectory(_),
            ) => Err(invalid_field_err!(
                "ServerDriveIoRequest::decode",
                "FsInformationClass",
                "received invalid level"
            )),
        }
    }

    /// Decodes a request like [`Self::decode`], but returns well-formed requests this crate does
    /// not implement as [`UnsupportedDriveIoRequest`] instead of an error, so that they can be
    /// completed with a failure status.
    pub(crate) fn decode_or_unsupported(
        dev_io_req: DeviceIoRequest,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Result<Self, UnsupportedDriveIoRequest>> {
        let req = match dev_io_req.major_function {
            MajorFunction::Create => DeviceCreateRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::Close => DeviceCloseRequest::decode(dev_io_req).into(),
            MajorFunction::Read => DeviceReadRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::Write => DeviceWriteRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::FlushBuffers => DeviceFlushBuffersRequest::decode(dev_io_req).into(),
            MajorFunction::DeviceControl => DeviceControlRequest::<AnyIoCtlCode>::decode(dev_io_req, src)?.into(),
            MajorFunction::QueryVolumeInformation => {
                match ServerDriveQueryVolumeInformationRequest::decode_class(dev_io_req, src)? {
                    ClassDecode::Supported(req) => req.into(),
                    ClassDecode::Unsupported { device_io_request, .. } => {
                        return Ok(Err(UnsupportedDriveIoRequest::QueryVolumeInformation(
                            device_io_request,
                        )));
                    }
                }
            }
            MajorFunction::QueryInformation => ServerDriveQueryInformationRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::SetInformation => match ServerDriveSetInformationRequest::decode_class(dev_io_req, src)? {
                ClassDecode::Supported(req) => req.into(),
                ClassDecode::Unsupported {
                    device_io_request,
                    length,
                } => {
                    return Ok(Err(UnsupportedDriveIoRequest::SetInformation {
                        device_io_request,
                        length,
                    }));
                }
            },
            MajorFunction::DirectoryControl => match dev_io_req.minor_function {
                MinorFunction::IRP_MN_QUERY_DIRECTORY => {
                    match ServerDriveQueryDirectoryRequest::decode_class(dev_io_req, src)? {
                        ClassDecode::Supported(req) => req.into(),
                        ClassDecode::Unsupported { device_io_request, .. } => {
                            return Ok(Err(UnsupportedDriveIoRequest::QueryDirectory(device_io_request)));
                        }
                    }
                }
                MinorFunction::IRP_MN_NOTIFY_CHANGE_DIRECTORY => {
                    ServerDriveNotifyChangeDirectoryRequest::decode(dev_io_req, src)?.into()
                }
                _ => {
                    // The protocol defines no body for other minor functions, so everything after the
                    // header is ignored. This also discards trailing data the processor would otherwise
                    // reject: with no declared length there is nothing to tell a body from trailing data.
                    src.advance(src.len());
                    return Ok(Err(UnsupportedDriveIoRequest::DirectoryControl(dev_io_req)));
                }
            },
            MajorFunction::LockControl => ServerDriveLockControlRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::QuerySecurity => ServerDriveQuerySecurityRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::SetSecurity => ServerDriveSetSecurityRequest::decode(dev_io_req, src)?.into(),
            MajorFunction::SetVolumeInformation => {
                // Never performed, so the request body only needs to be well-framed.
                let (_, length, _) = ServerDriveSetVolumeInformationRequest::decode_frame(src)?;
                return Ok(Err(UnsupportedDriveIoRequest::SetVolumeInformation {
                    device_io_request: dev_io_req,
                    length,
                }));
            }
        };

        Ok(Ok(req))
    }
}

impl From<DeviceCreateRequest> for ServerDriveIoRequest {
    fn from(req: DeviceCreateRequest) -> Self {
        Self::ServerCreateDriveRequest(req)
    }
}

impl From<ServerDriveQueryInformationRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveQueryInformationRequest) -> Self {
        Self::ServerDriveQueryInformationRequest(req)
    }
}

impl From<DeviceCloseRequest> for ServerDriveIoRequest {
    fn from(req: DeviceCloseRequest) -> Self {
        Self::DeviceCloseRequest(req)
    }
}

impl From<ServerDriveQueryDirectoryRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveQueryDirectoryRequest) -> Self {
        Self::ServerDriveQueryDirectoryRequest(req)
    }
}

impl From<ServerDriveNotifyChangeDirectoryRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveNotifyChangeDirectoryRequest) -> Self {
        Self::ServerDriveNotifyChangeDirectoryRequest(req)
    }
}

impl From<ServerDriveQueryVolumeInformationRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveQueryVolumeInformationRequest) -> Self {
        Self::ServerDriveQueryVolumeInformationRequest(req)
    }
}

impl From<DeviceControlRequest<AnyIoCtlCode>> for ServerDriveIoRequest {
    fn from(req: DeviceControlRequest<AnyIoCtlCode>) -> Self {
        Self::DeviceControlRequest(req)
    }
}

impl From<DeviceReadRequest> for ServerDriveIoRequest {
    fn from(req: DeviceReadRequest) -> Self {
        Self::DeviceReadRequest(req)
    }
}

impl From<DeviceWriteRequest> for ServerDriveIoRequest {
    fn from(req: DeviceWriteRequest) -> Self {
        Self::DeviceWriteRequest(req)
    }
}

impl From<DeviceFlushBuffersRequest> for ServerDriveIoRequest {
    fn from(req: DeviceFlushBuffersRequest) -> Self {
        Self::DeviceFlushBuffersRequest(req)
    }
}

impl From<ServerDriveSetInformationRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveSetInformationRequest) -> Self {
        Self::ServerDriveSetInformationRequest(req)
    }
}

impl From<ServerDriveLockControlRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveLockControlRequest) -> Self {
        Self::ServerDriveLockControlRequest(req)
    }
}

impl From<ServerDriveQuerySecurityRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveQuerySecurityRequest) -> Self {
        Self::ServerDriveQuerySecurityRequest(req)
    }
}

impl From<ServerDriveSetSecurityRequest> for ServerDriveIoRequest {
    fn from(req: ServerDriveSetSecurityRequest) -> Self {
        Self::ServerDriveSetSecurityRequest(req)
    }
}

/// Printer-targeted IRP (subset of [MS-RDPEFS] 2.2.1.4 that virtual printers care about).
///
/// A printer device sees open/write/close on the print-job path: the server
/// opens a file handle against the virtual device (Create), streams print-job
/// bytes into it (Write, possibly many times), and then closes the handle when
/// the job is finished (Close). Device-control requests are handled directly by
/// the RDPDR SVC processor before a backend is called.
#[derive(Debug, PartialEq, Clone)]
pub enum PrinterIoRequest {
    /// Server opened the virtual printer; answer with a [`DeviceCreateResponse`]
    /// that stamps a backend-assigned `file_id` and `FILE_OPENED`.
    Create(DeviceCreateRequest),
    /// Server pushed print-job bytes into the opened handle; answer with a
    /// [`DeviceWriteResponse`] echoing the request length.
    Write(DeviceWriteRequest),
    /// Server finalized the print job; answer with a [`DeviceCloseResponse`]
    /// and finalize whatever document buffer the backend accumulated.
    Close(DeviceCloseRequest),
}

impl PrinterIoRequest {
    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        match dev_io_req.major_function {
            MajorFunction::Create => Ok(Self::Create(DeviceCreateRequest::decode(dev_io_req, src)?)),
            MajorFunction::Write => Ok(Self::Write(DeviceWriteRequest::decode(dev_io_req, src)?)),
            MajorFunction::Close => Ok(Self::Close(DeviceCloseRequest::decode(dev_io_req))),
            _ => Err(invalid_field_err!( "PrinterIoRequest::decode",
                "MajorFunction",
                "unsupported value", in: src)),
        }
    }

    pub fn into_device_io_request(self) -> DeviceIoRequest {
        match self {
            Self::Create(req) => req.device_io_request,
            Self::Write(req) => req.device_io_request,
            Self::Close(req) => req.device_io_request,
        }
    }
}

/// [2.2.3.3.1] Server Create Drive Request (DR_DRIVE_CREATE_REQ)
/// and [2.2.1.4.1] Device Create Request (DR_CREATE_REQ)
///
/// [2.2.3.3.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/95b16fd0-d530-407c-a310-adedc85e9897
/// [2.2.1.4.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/5f71f6d2-d9ff-40c2-bdb5-a739447d3c3e
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceCreateRequest {
    /// The MajorFunction field in this header MUST be set to IRP_MJ_CREATE.
    pub device_io_request: DeviceIoRequest,
    pub desired_access: DesiredAccess,
    pub allocation_size: u64,
    pub file_attributes: FileAttributes,
    pub shared_access: SharedAccess,
    pub create_disposition: CreateDisposition,
    pub create_options: CreateOptions,
    pub path: String,
}

impl DeviceCreateRequest {
    const FIXED_PART_SIZE: usize = 4  // DesiredAccess
                                 + 8  // AllocationSize
                                 + 4  // FileAttributes
                                 + 4  // SharedAccess
                                 + 4  // CreateDisposition
                                 + 4  // CreateOptions
                                 + 4; // PathLength

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "DeviceCreateRequest", in: src, size: Self::FIXED_PART_SIZE);
        let desired_access = DesiredAccess::from_bits_retain(src.read_u32());
        let allocation_size = src.read_u64();
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        let shared_access = SharedAccess::from_bits_retain(src.read_u32());
        let create_disposition = CreateDisposition::from(src.read_u32());
        let create_options = CreateOptions::from_bits_retain(src.read_u32());
        let path_length: usize = cast_length!("DeviceCreateRequest", "path_length", src.read_u32(), in: src)?;

        ensure_size!(ctx: "DeviceCreateRequest", in: src, size: path_length);
        let path = from_utf16_bytes(src.read_slice(path_length))
            .trim_end_matches('\0')
            .into();

        Ok(Self {
            device_io_request: dev_io_req,
            desired_access,
            allocation_size,
            file_attributes,
            shared_access,
            create_disposition,
            create_options,
            path,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "DeviceCreateRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.desired_access.bits());
        dst.write_u64(self.allocation_size);
        dst.write_u32(self.file_attributes.bits());
        dst.write_u32(self.shared_access.bits());
        dst.write_u32(self.create_disposition.into());
        dst.write_u32(self.create_options.bits());
        // Round-trips through decode's from_utf16_bytes(..).trim_end_matches('\0'), so the
        // written PathLength must include the null terminator decode expects to trim.
        dst.write_u32(cast_length!(
            "DeviceCreateRequest",
            "path_length",
            encoded_str_len(&self.path, CharacterSet::Unicode, true)
        )?);
        write_string_to_cursor(dst, &self.path, CharacterSet::Unicode, true)
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE + encoded_str_len(&self.path, CharacterSet::Unicode, true)
    }
}

/// Server Create Request (`DR_PRN_CREATE_REQ`, [2.2.2.7]).
///
/// A [`DeviceCreateRequest`] cannot carry this request: its encoding always ends the path with a NUL terminator, which
/// makes PathLength 2 for an empty path, while a printer create has no path and MUST write PathLength 0.
/// The other fields are unused and ignored by the client (MS-RDPEPC 2.2.2.7); they take the values of the Windows
/// request in the specification's example (MS-RDPEPC 4.1.7).
///
/// [2.2.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/7f28e93f-3f56-49b4-a00e-6f02bf6ac569
#[derive(Debug, PartialEq, Clone)]
pub(crate) struct PrinterCreateRequest {
    /// The MajorFunction field in this header MUST be set to IRP_MJ_CREATE.
    pub(crate) device_io_request: DeviceIoRequest,
}

impl PrinterCreateRequest {
    const FIXED_PART_SIZE: usize = 4  // DesiredAccess
                                 + 8  // AllocationSize
                                 + 4  // FileAttributes
                                 + 4  // SharedAccess
                                 + 4  // Disposition
                                 + 4  // CreateOptions
                                 + 4; // PathLength

    pub(crate) fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "PrinterCreateRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(0x0012_019F); // DesiredAccess
        dst.write_u64(0); // AllocationSize
        dst.write_u32(0); // FileAttributes
        dst.write_u32(SharedAccess::FILE_SHARE_READ.bits() | SharedAccess::FILE_SHARE_WRITE.bits()); // SharedAccess
        dst.write_u32(CreateDisposition::FILE_OPEN.into()); // Disposition
        dst.write_u32(CreateOptions::FILE_NON_DIRECTORY_FILE.bits()); // CreateOptions
        dst.write_u32(0); // PathLength
        Ok(())
    }

    pub(crate) fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

bitflags! {
    /// DesiredAccess can be interpreted as either
    /// [2.2.13.1.1] File_Pipe_Printer_Access_Mask \[MS-SMB2\] or [2.2.13.1.2] Directory_Access_Mask \[MS-SMB2\]
    ///
    /// This implements the combination of the two. For flags where the names and/or functions are distinct between the two,
    /// the names are appended with an "_OR_", and the File_Pipe_Printer_Access_Mask functionality is described on the top line comment,
    /// and the Directory_Access_Mask functionality is described on the bottom (2nd) line comment.
    ///
    /// [2.2.13.1.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/77b36d0f-6016-458a-a7a0-0f4a72ae1534
    /// [2.2.13.1.2]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/0a5934b1-80f1-4da0-b1bf-5e021c309b71
    #[derive(Debug, PartialEq, Clone)]
    pub struct DesiredAccess: u32 {
        /// This value indicates the right to read data from the file or named pipe.
        ///
        /// This value indicates the right to enumerate the contents of the directory.
        const FILE_READ_DATA_OR_FILE_LIST_DIRECTORY = 0x00000001;
        /// This value indicates the right to write data into the file or named pipe beyond the end of the file.
        ///
        /// This value indicates the right to create a file under the directory.
        const FILE_WRITE_DATA_OR_FILE_ADD_FILE = 0x00000002;
        /// This value indicates the right to append data into the file or named pipe.
        ///
        /// This value indicates the right to add a sub-directory under the directory.
        const FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY = 0x00000004;
        /// This value indicates the right to read the extended attributes of the file or named pipe.
        const FILE_READ_EA = 0x00000008;
        /// This value indicates the right to write or change the extended attributes to the file or named pipe.
        const FILE_WRITE_EA = 0x00000010;
        /// This value indicates the right to traverse this directory if the server enforces traversal checking.
        const FILE_TRAVERSE = 0x00000020;
        /// This value indicates the right to delete entries within a directory.
        const FILE_DELETE_CHILD = 0x00000040;
        /// This value indicates the right to execute the file/directory.
        const FILE_EXECUTE = 0x00000020;
        /// This value indicates the right to read the attributes of the file/directory.
        const FILE_READ_ATTRIBUTES = 0x00000080;
        /// This value indicates the right to change the attributes of the file/directory.
        const FILE_WRITE_ATTRIBUTES = 0x00000100;
        /// This value indicates the right to delete the file/directory.
        const DELETE = 0x00010000;
        /// This value indicates the right to read the security descriptor for the file/directory or named pipe.
        const READ_CONTROL = 0x00020000;
        /// This value indicates the right to change the discretionary access control list (DACL) in the security descriptor for the file/directory or named pipe. For the DACL data pub structure, see ACL in [MS-DTYP].
        const WRITE_DAC = 0x00040000;
        /// This value indicates the right to change the owner in the security descriptor for the file/directory or named pipe.
        const WRITE_OWNER = 0x00080000;
        /// SMB2 clients set this flag to any value. SMB2 servers SHOULD ignore this flag.
        const SYNCHRONIZE = 0x00100000;
        /// This value indicates the right to read or change the system access control list (SACL) in the security descriptor for the file/directory or named pipe. For the SACL data pub structure, see ACL in [MS-DTYP].
        const ACCESS_SYSTEM_SECURITY = 0x01000000;
        /// This value indicates that the client is requesting an open to the file with the highest level of access the client has on this file. If no access is granted for the client on this file, the server MUST fail the open with STATUS_ACCESS_DENIED.
        const MAXIMUM_ALLOWED = 0x02000000;
        /// This value indicates a request for all the access flags that are previously listed except MAXIMUM_ALLOWED and ACCESS_SYSTEM_SECURITY.
        const GENERIC_ALL = 0x10000000;
        /// This value indicates a request for the following combination of access flags listed above: FILE_READ_ATTRIBUTES| FILE_EXECUTE| SYNCHRONIZE| READ_CONTROL.
        const GENERIC_EXECUTE = 0x20000000;
        /// This value indicates a request for the following combination of access flags listed above: FILE_WRITE_DATA| FILE_APPEND_DATA| FILE_WRITE_ATTRIBUTES| FILE_WRITE_EA| SYNCHRONIZE| READ_CONTROL.
        const GENERIC_WRITE = 0x40000000;
        /// This value indicates a request for the following combination of access flags listed above: FILE_READ_DATA| FILE_READ_ATTRIBUTES| FILE_READ_EA| SYNCHRONIZE| READ_CONTROL.
        const GENERIC_READ = 0x80000000;

        const _ = !0;
    }
}

bitflags! {
    /// [2.6] File Attributes \[MS-FSCC\]
    ///
    /// [2.6]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/ca28ec38-f155-4768-81d6-4bfeb8586fc9
    #[derive(Debug, PartialEq, Clone)]
    pub struct FileAttributes: u32 {
        const FILE_ATTRIBUTE_READONLY = 0x00000001;
        const FILE_ATTRIBUTE_HIDDEN = 0x00000002;
        const FILE_ATTRIBUTE_SYSTEM = 0x00000004;
        const FILE_ATTRIBUTE_DIRECTORY = 0x00000010;
        const FILE_ATTRIBUTE_ARCHIVE = 0x00000020;
        const FILE_ATTRIBUTE_NORMAL = 0x00000080;
        const FILE_ATTRIBUTE_TEMPORARY = 0x00000100;
        const FILE_ATTRIBUTE_SPARSE_FILE = 0x00000200;
        const FILE_ATTRIBUTE_REPARSE_POINT = 0x00000400;
        const FILE_ATTRIBUTE_COMPRESSED = 0x00000800;
        const FILE_ATTRIBUTE_OFFLINE = 0x00001000;
        const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED = 0x00002000;
        const FILE_ATTRIBUTE_ENCRYPTED = 0x00004000;
        const FILE_ATTRIBUTE_INTEGRITY_STREAM = 0x00008000;
        const FILE_ATTRIBUTE_NO_SCRUB_DATA = 0x00020000;
        const FILE_ATTRIBUTE_RECALL_ON_OPEN = 0x00040000;
        const FILE_ATTRIBUTE_PINNED = 0x00080000;
        const FILE_ATTRIBUTE_UNPINNED = 0x00100000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS = 0x00400000;

        const _ = !0;
    }
}

bitflags! {
    /// Specified in [2.2.13] SMB2 CREATE Request
    ///
    /// Undefined bits are kept so a decoded value round-trips, which makes `all()` every bit rather than the
    /// three sharing modes. A request must not send it: [2.1.5.1] Server Requests an Open of a File fails an open
    /// with `STATUS_INVALID_PARAMETER` when ShareAccess has any other bit.
    ///
    /// [2.2.13]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/e8fb45c1-a03d-44ca-b7ae-47385cfd7997
    /// [2.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/8ada5fbe-db4e-49fd-aef6-20d54b748e40
    #[derive(Debug, PartialEq, Clone)]
    pub struct SharedAccess: u32 {
        const FILE_SHARE_READ = 0x00000001;
        const FILE_SHARE_WRITE = 0x00000002;
        const FILE_SHARE_DELETE = 0x00000004;

        const _ = !0;
    }
}

/// Defined in [2.2.13] SMB2 CREATE Request
///
/// Mutually exclusive disposition values (0 through 5), not combinable bit flags.
/// Modeled as a newtype for infallible parsing and round-trip correctness.
///
/// See FreeRDP's [drive_file.c] for context about how these should be interpreted.
///
/// [2.2.13]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/e8fb45c1-a03d-44ca-b7ae-47385cfd7997
/// [drive_file.c]: https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L207
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct CreateDisposition(u32);

impl CreateDisposition {
    pub const FILE_SUPERSEDE: Self = Self(0x00000000);
    pub const FILE_OPEN: Self = Self(0x00000001);
    pub const FILE_CREATE: Self = Self(0x00000002);
    pub const FILE_OPEN_IF: Self = Self(0x00000003);
    pub const FILE_OVERWRITE: Self = Self(0x00000004);
    pub const FILE_OVERWRITE_IF: Self = Self(0x00000005);
}

impl From<u32> for CreateDisposition {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<CreateDisposition> for u32 {
    fn from(value: CreateDisposition) -> Self {
        value.0
    }
}

bitflags! {
    /// Defined in [2.2.13] SMB2 CREATE Request
    ///
    /// [2.2.13]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-smb2/e8fb45c1-a03d-44ca-b7ae-47385cfd7997
    #[derive(Debug, PartialEq, Clone)]
    pub struct CreateOptions: u32 {
        const FILE_DIRECTORY_FILE = 0x00000001;
        const FILE_WRITE_THROUGH = 0x00000002;
        const FILE_SEQUENTIAL_ONLY = 0x00000004;
        const FILE_NO_INTERMEDIATE_BUFFERING = 0x00000008;
        const FILE_SYNCHRONOUS_IO_ALERT = 0x00000010;
        const FILE_SYNCHRONOUS_IO_NONALERT = 0x00000020;
        const FILE_NON_DIRECTORY_FILE = 0x00000040;
        const FILE_COMPLETE_IF_OPLOCKED = 0x00000100;
        const FILE_NO_EA_KNOWLEDGE = 0x00000200;
        const FILE_RANDOM_ACCESS = 0x00000800;
        const FILE_DELETE_ON_CLOSE = 0x00001000;
        const FILE_OPEN_BY_FILE_ID = 0x00002000;
        const FILE_OPEN_FOR_BACKUP_INTENT = 0x00004000;
        const FILE_NO_COMPRESSION = 0x00008000;
        const FILE_OPEN_REMOTE_INSTANCE = 0x00000400;
        const FILE_OPEN_REQUIRING_OPLOCK = 0x00010000;
        const FILE_DISALLOW_EXCLUSIVE = 0x00020000;
        const FILE_RESERVE_OPFILTER = 0x00100000;
        const FILE_OPEN_REPARSE_POINT = 0x00200000;
        const FILE_OPEN_NO_RECALL = 0x00400000;
        const FILE_OPEN_FOR_FREE_SPACE_QUERY = 0x00800000;

        const _ = !0;
    }
}

/// [2.2.1.5.1] Device Create Response (DR_CREATE_RSP)
///
/// [2.2.1.5.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/99e5fca5-b37a-41e4-bc69-8d7da7860f76
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceCreateResponse {
    pub device_io_reply: DeviceIoResponse,
    pub file_id: u32,
    pub information: Information,
}

impl DeviceCreateResponse {
    const NAME: &'static str = "DR_CREATE_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(self.file_id);
        dst.write_u8(self.information.bits());
        Ok(())
    }

    /// Decodes the body of a create response.
    ///
    /// [MS-RDPEFS] 2.2.1.5.1 lets a client skip `Information` when `IoStatus` is `STATUS_SUCCESS`, and the server then
    /// takes it as 0 (`FILE_SUPERSEDED`); all Windows clients do so for a printer (footnote 7).
    /// A response with any other status still has to carry the field here; a printer's goes through
    /// [`Self::decode_printer`].
    ///
    /// [MS-RDPEFS]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/34d9de58-b2b5-40b6-b970-f82d4603bdb5
    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* FileId */);
        let file_id = src.read_u32();
        let information = if device_io_reply.io_status == NtStatus::SUCCESS && src.is_empty() {
            Information::empty()
        } else {
            ensure_size!(ctx: Self::NAME, in: src, size: 1 /* Information */);
            Information::from_bits_retain(src.read_u8())
        };

        Ok(Self {
            device_io_reply,
            file_id,
            information,
        })
    }

    /// Decodes the body of a printer's create response, the [MS-RDPEPC 2.2.2.10] Client Printer Create Response
    /// (`DR_PRN_CREATE_RSP`).
    ///
    /// That message is the completion header and `FileId` and nothing else, whatever the status.
    /// So `Information` is read when the response has it, and is 0 when the response ends at `FileId`.
    ///
    /// [MS-RDPEPC 2.2.2.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpepc/2654f0b5-0694-4d4d-997f-1e9bf2e1caeb
    pub fn decode_printer(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4 /* FileId */);
        let file_id = src.read_u32();
        let information = if src.is_empty() {
            Information::empty()
        } else {
            Information::from_bits_retain(src.read_u8())
        };

        Ok(Self {
            device_io_reply,
            file_id,
            information,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoReply
        + 4 // FileId
        + 1 // Information
    }
}

bitflags! {
    /// Defined in [2.2.1.5.1] Device Create Response (DR_CREATE_RSP)
    ///
    /// [2.2.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/99e5fca5-b37a-41e4-bc69-8d7da7860f76
    #[derive(Debug, PartialEq, Clone)]
    pub struct Information: u8 {
        /// A new file was created.
        const FILE_SUPERSEDED = 0x00000000;
        /// An existing file was opened.
        const FILE_OPENED = 0x00000001;
        /// A new file was created.
        const FILE_CREATED = 0x00000002;
        /// An existing file was overwritten.
        const FILE_OVERWRITTEN = 0x00000003;

        const _ = !0;
    }
}

impl Information {
    /// FILE_SUPERSEDED
    pub fn file_superseded() -> Self {
        Self::FILE_SUPERSEDED
    }

    /// FILE_OPENED
    pub fn file_opened() -> Self {
        Self::FILE_OPENED
    }

    /// FILE_CREATED
    pub fn file_created() -> Self {
        Self::FILE_CREATED
    }

    /// FILE_OVERWRITTEN
    pub fn file_overwritten() -> Self {
        Self::FILE_OVERWRITTEN
    }
}

/// [2.2.3.3.8] Server Drive Query Information Request (DR_DRIVE_QUERY_INFORMATION_REQ)
///
/// `Length` bounds the consumed `QueryBuffer`; the padding and buffer contents are ignored like the [analogous FreeRDP code].
///
/// [2.2.3.3.8]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/e43dcd68-2980-40a9-9238-344b6cf94946
/// [analogous FreeRDP code]: https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L384
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveQueryInformationRequest {
    pub device_io_request: DeviceIoRequest,
    pub file_info_class_lvl: FileInformationClassLevel,
}

impl ServerDriveQueryInformationRequest {
    const NAME: &'static str = "ServerDriveQueryInformationRequest";
    const PADDING_SIZE: usize = 24;
    const FIXED_PART_SIZE: usize = 4 /* FsInformationClass */ + 4 /* Length */ + Self::PADDING_SIZE /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::FIXED_PART_SIZE);
        let file_info_class_lvl = FileInformationClassLevel::from(src.read_u32());
        let query_buffer_length = cast_length!(Self::NAME, "Length", src.read_u32(), in: src)?;
        read_padding!(src, Self::PADDING_SIZE);
        ensure_size!(ctx: Self::NAME, in: src, size: query_buffer_length);
        src.advance(query_buffer_length);

        Ok(Self {
            device_io_request: dev_io_req,
            file_info_class_lvl,
        })
    }

    /// Encodes an empty `QueryBuffer` because this representation retains only the information class.
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.file_info_class_lvl.clone().into());
        dst.write_u32(0); // Length
        write_padding!(dst, Self::PADDING_SIZE);
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

/// [2.4] File Information Classes \[MS-FSCC\]
///
/// [2.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/4718fc40-e539-4014-8e33-b675af74e3e1
#[derive(PartialEq, Eq, Clone)]
pub struct FileInformationClassLevel(u32);

impl FileInformationClassLevel {
    /// FileBasicInformation
    pub const FILE_BASIC_INFORMATION: Self = Self(4);
    /// FileStandardInformation
    pub const FILE_STANDARD_INFORMATION: Self = Self(5);
    /// FileAttributeTagInformation
    pub const FILE_ATTRIBUTE_TAG_INFORMATION: Self = Self(35);
    /// FileDirectoryInformation
    pub const FILE_DIRECTORY_INFORMATION: Self = Self(1);
    /// FileFullDirectoryInformation
    pub const FILE_FULL_DIRECTORY_INFORMATION: Self = Self(2);
    /// FileBothDirectoryInformation
    pub const FILE_BOTH_DIRECTORY_INFORMATION: Self = Self(3);
    /// FileNamesInformation
    pub const FILE_NAMES_INFORMATION: Self = Self(12);
    /// FileEndOfFileInformation
    pub const FILE_END_OF_FILE_INFORMATION: Self = Self(20);
    /// FileDispositionInformation
    pub const FILE_DISPOSITION_INFORMATION: Self = Self(13);
    /// FileRenameInformation
    pub const FILE_RENAME_INFORMATION: Self = Self(10);
    /// FileAllocationInformation
    pub const FILE_ALLOCATION_INFORMATION: Self = Self(19);
    /// FileStreamInformation
    pub const FILE_STREAM_INFORMATION: Self = Self(22);
}

impl Display for FileInformationClassLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            FileInformationClassLevel::FILE_BASIC_INFORMATION => write!(f, "FileBasicInformation"),
            FileInformationClassLevel::FILE_STANDARD_INFORMATION => write!(f, "FileStandardInformation"),
            FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION => write!(f, "FileAttributeTagInformation"),
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => write!(f, "FileDirectoryInformation"),
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => write!(f, "FileFullDirectoryInformation"),
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => write!(f, "FileBothDirectoryInformation"),
            FileInformationClassLevel::FILE_NAMES_INFORMATION => write!(f, "FileNamesInformation"),
            FileInformationClassLevel::FILE_END_OF_FILE_INFORMATION => write!(f, "FileEndOfFileInformation"),
            FileInformationClassLevel::FILE_DISPOSITION_INFORMATION => write!(f, "FileDispositionInformation"),
            FileInformationClassLevel::FILE_RENAME_INFORMATION => write!(f, "FileRenameInformation"),
            FileInformationClassLevel::FILE_ALLOCATION_INFORMATION => write!(f, "FileAllocationInformation"),
            FileInformationClassLevel::FILE_STREAM_INFORMATION => write!(f, "FileStreamInformation"),
            _ => write!(f, "FileInformationClassLevel({})", self.0),
        }
    }
}

impl Debug for FileInformationClassLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            FileInformationClassLevel::FILE_BASIC_INFORMATION => write!(f, "FileBasicInformation"),
            FileInformationClassLevel::FILE_STANDARD_INFORMATION => write!(f, "FileStandardInformation"),
            FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION => write!(f, "FileAttributeTagInformation"),
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => write!(f, "FileDirectoryInformation"),
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => write!(f, "FileFullDirectoryInformation"),
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => write!(f, "FileBothDirectoryInformation"),
            FileInformationClassLevel::FILE_STREAM_INFORMATION => write!(f, "FileStreamInformation"),
            FileInformationClassLevel::FILE_NAMES_INFORMATION => write!(f, "FileNamesInformation"),
            _ => write!(f, "FileInformationClassLevel({})", self.0),
        }
    }
}

impl From<u32> for FileInformationClassLevel {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<FileInformationClassLevel> for u32 {
    fn from(file_info_class_lvl: FileInformationClassLevel) -> Self {
        file_info_class_lvl.0
    }
}

/// [2.2.3.4.7] Client Drive Set Volume Information Response (DR_DRIVE_SET_VOLUME_INFORMATION_RSP)
///
/// [2.2.3.4.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/e0e57e87-5e7e-4ae6-9f66-4e0a64e2b5d1
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveSetVolumeInformationResponse {
    pub device_io_reply: DeviceIoResponse,
    pub length: u32,
}

impl ClientDriveSetVolumeInformationResponse {
    const NAME: &'static str = "DR_DRIVE_SET_VOLUME_INFORMATION_RSP";

    pub fn new(req: ServerDriveSetVolumeInformationRequest, io_status: NtStatus) -> Self {
        Self {
            device_io_reply: DeviceIoResponse::new(req.device_io_request, io_status),
            length: req.set_volume_buffer_length,
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(self.length);
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = src.read_u32();

        Ok(Self {
            device_io_reply,
            length,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
    }
}

/// [2.2.3.4.8] Client Drive Query Information Response (DR_DRIVE_QUERY_INFORMATION_RSP)
///
/// [2.2.3.4.8]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/37ef4fb1-6a95-4200-9fbf-515464f034a4
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveQueryInformationResponse {
    pub device_io_response: DeviceIoResponse,
    /// If [`Self::device_io_response`] has an `io_status` besides [`NtStatus::SUCCESS`],
    /// this field can be omitted (set to `None`).
    pub buffer: Option<FileInformationClass>,
}

impl ClientDriveQueryInformationResponse {
    const NAME: &'static str = "DR_DRIVE_QUERY_INFORMATION_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_response.encode(dst)?;
        if let Some(buffer) = &self.buffer {
            dst.write_u32(cast_length!(
                "ClientDriveQueryInformationResponse",
                "buffer.size()",
                buffer.size(), in: dst)?);
            buffer.encode(dst)?;
        } else {
            dst.write_u32(0); // Length = 0
        }
        Ok(())
    }

    /// Decodes the response body. `file_info_class_lvl` is not carried on the wire here (per
    /// MS-RDPEFS 2.2.3.4.8): the receiver must already know it from the [`ServerDriveQueryInformationRequest`]
    /// this completes, so it is supplied by the caller rather than read from `src`.
    pub fn decode_for_class(
        file_info_class_lvl: FileInformationClassLevel,
        device_io_response: DeviceIoResponse,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "Length", src.read_u32())?;
        let buffer = if length == 0 {
            None
        } else {
            ensure_size!(ctx: Self::NAME, in: src, size: length);
            Some(FileInformationClass::decode(file_info_class_lvl, length, src)?)
        };

        Ok(Self {
            device_io_response,
            buffer,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_response.size() // DeviceIoResponse
        + 4 // Length
        + if let Some(buffer) = &self.buffer {
            buffer.size() // Buffer
        } else {
            0
        }
    }
}

/// [2.2.3.3] Query Security request extension (IRP_MJ_QUERY_SECURITY).
///
/// The native `mstscax.dll` handler consumes only the security-information
/// mask. Any trailing bytes are ignored rather than treated as a length-bound
/// response buffer.
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveQuerySecurityRequest {
    pub device_io_request: DeviceIoRequest,
    pub security_information: SecurityInformation,
}

impl ServerDriveQuerySecurityRequest {
    const FIXED_PART_SIZE: usize = 4; // SecurityInformation

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "ServerDriveQuerySecurityRequest", in: src, size: Self::FIXED_PART_SIZE);
        let security_information = SecurityInformation::from_bits_retain(src.read_u32());

        Ok(Self {
            device_io_request: dev_io_req,
            security_information,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveQuerySecurityRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.security_information.bits());
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

bitflags! {
    /// Security information mask shared by Query Security and Set Security IRPs.
    ///
    /// The Windows object-security flags are kept as bit flags rather than an
    /// enum: protection and inheritance bits are meaningful alongside owner,
    /// group, DACL, and SACL selection bits.
    #[derive(Debug, PartialEq, Clone, Copy)]
    pub struct SecurityInformation: u32 {
        /// OWNER_SECURITY_INFORMATION
        const OWNER = 0x0000_0001;
        /// GROUP_SECURITY_INFORMATION
        const GROUP = 0x0000_0002;
        /// DACL_SECURITY_INFORMATION
        const DACL = 0x0000_0004;
        /// SACL_SECURITY_INFORMATION
        const SACL = 0x0000_0008;
        /// LABEL_SECURITY_INFORMATION
        const LABEL = 0x0000_0010;
        /// ATTRIBUTE_SECURITY_INFORMATION
        const ATTRIBUTE = 0x0000_0020;
        /// SCOPE_SECURITY_INFORMATION
        const SCOPE = 0x0000_0040;
        /// PROCESS_TRUST_LABEL_SECURITY_INFORMATION
        const PROCESS_TRUST_LABEL = 0x0000_0080;
        /// BACKUP_SECURITY_INFORMATION
        const BACKUP = 0x0001_0000;
        /// UNPROTECTED_SACL_SECURITY_INFORMATION
        const UNPROTECTED_SACL = 0x1000_0000;
        /// UNPROTECTED_DACL_SECURITY_INFORMATION
        const UNPROTECTED_DACL = 0x2000_0000;
        /// PROTECTED_SACL_SECURITY_INFORMATION
        const PROTECTED_SACL = 0x4000_0000;
        /// PROTECTED_DACL_SECURITY_INFORMATION
        const PROTECTED_DACL = 0x8000_0000;

        const _ = !0;
    }
}

/// Query Security response carrying a self-relative security descriptor.
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveQuerySecurityResponse {
    pub device_io_response: DeviceIoResponse,
    /// This field is omitted for unsuccessful requests.
    pub security_descriptor: Option<Vec<u8>>,
}

impl ClientDriveQuerySecurityResponse {
    const NAME: &'static str = "DR_DRIVE_QUERY_SECURITY_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_response.encode(dst)?;
        let security_descriptor = self.security_descriptor.as_deref().unwrap_or_default();
        dst.write_u32(cast_length!(
            "ClientDriveQuerySecurityResponse",
            "security_descriptor.len()",
            security_descriptor.len()
        )?);
        dst.write_slice(security_descriptor);
        Ok(())
    }

    pub fn decode(device_io_response: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "Length", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: length);
        let security_descriptor = if length == 0 {
            None
        } else {
            Some(src.read_slice(length).to_vec())
        };

        Ok(Self {
            device_io_response,
            security_descriptor,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_response.size() // DeviceIoResponse
            + 4 // Length
            + self.security_descriptor.as_ref().map_or(0, Vec::len) // SecurityDescriptor
    }
}

/// [2.2.3.3] Set Security request extension (IRP_MJ_SET_SECURITY).
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveSetSecurityRequest {
    pub device_io_request: DeviceIoRequest,
    pub security_information: SecurityInformation,
    pub security_descriptor: Vec<u8>,
}

impl ServerDriveSetSecurityRequest {
    const FIXED_PART_SIZE: usize = 4 /* SecurityInformation */ + 4 /* Length */ + 24 /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(
            ctx: "ServerDriveSetSecurityRequest",
            in: src,
            size: Self::FIXED_PART_SIZE
        );
        let security_information = SecurityInformation::from_bits_retain(src.read_u32());
        let length = cast_length!("ServerDriveSetSecurityRequest", "length", src.read_u32())?;
        read_padding!(src, 24); // Padding
        ensure_size!(ctx: "ServerDriveSetSecurityRequest", in: src, size: length);
        let security_descriptor = src.read_slice(length).to_vec();

        Ok(Self {
            device_io_request: dev_io_req,
            security_information,
            security_descriptor,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveSetSecurityRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.security_information.bits());
        dst.write_u32(cast_length!(
            "ServerDriveSetSecurityRequest",
            "length",
            self.security_descriptor.len()
        )?);
        write_padding!(dst, 24); // Padding
        dst.write_slice(&self.security_descriptor);
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE + self.security_descriptor.len()
    }
}

/// Set Security completion.
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveSetSecurityResponse {
    pub device_io_response: DeviceIoResponse,
    pub length: u32,
}

impl ClientDriveSetSecurityResponse {
    const NAME: &'static str = "DR_DRIVE_SET_SECURITY_RSP";

    pub fn new(req: &ServerDriveSetSecurityRequest, io_status: NtStatus) -> EncodeResult<Self> {
        Ok(Self {
            device_io_response: DeviceIoResponse::new(req.device_io_request.clone(), io_status),
            length: cast_length!(
                "ClientDriveSetSecurityResponse",
                "security_descriptor.len()",
                req.security_descriptor.len()
            )?,
        })
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_response.encode(dst)?;
        dst.write_u32(self.length);
        Ok(())
    }

    pub fn decode(device_io_response: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = src.read_u32();

        Ok(Self {
            device_io_response,
            length,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_response.size() // DeviceIoResponse
            + 4 // Length
    }
}

/// [2.4] File Information Classes \[MS-FSCC\]
///
/// [2.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/4718fc40-e539-4014-8e33-b675af74e3e1
#[derive(Debug, PartialEq, Clone)]
pub enum FileInformationClass {
    Basic(FileBasicInformation),
    Standard(FileStandardInformation),
    AttributeTag(FileAttributeTagInformation),
    BothDirectory(FileBothDirectoryInformation),
    FullDirectory(FileFullDirectoryInformation),
    Names(FileNamesInformation),
    Directory(FileDirectoryInformation),
    EndOfFile(FileEndOfFileInformation),
    Disposition(FileDispositionInformation),
    Rename(FileRenameInformation),
    Allocation(FileAllocationInformation),
    Stream(FileStreamInformation),
}

impl FileInformationClass {
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::Basic(f) => f.encode(dst),
            Self::Standard(f) => f.encode(dst),
            Self::AttributeTag(f) => f.encode(dst),
            Self::BothDirectory(f) => f.encode(dst),
            Self::FullDirectory(f) => f.encode(dst),
            Self::Names(f) => f.encode(dst),
            Self::Directory(f) => f.encode(dst),
            Self::Stream(f) => f.encode(dst),
            Self::EndOfFile(f) => f.encode(dst),
            Self::Disposition(f) => f.encode(dst),
            Self::Rename(f) => f.encode(dst),
            Self::Allocation(f) => f.encode(dst),
        }
    }

    pub fn decode(
        file_info_class_level: FileInformationClassLevel,
        length: usize,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Self> {
        match file_info_class_level {
            FileInformationClassLevel::FILE_BASIC_INFORMATION => Ok(FileBasicInformation::decode(src)?.into()),
            FileInformationClassLevel::FILE_STANDARD_INFORMATION => Ok(FileStandardInformation::decode(src)?.into()),
            FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION => {
                Ok(FileAttributeTagInformation::decode(src)?.into())
            }
            FileInformationClassLevel::FILE_END_OF_FILE_INFORMATION => {
                Ok(FileEndOfFileInformation::decode(src)?.into())
            }
            FileInformationClassLevel::FILE_DISPOSITION_INFORMATION => {
                Ok(FileDispositionInformation::decode(src, length)?.into())
            }
            FileInformationClassLevel::FILE_RENAME_INFORMATION => Ok(FileRenameInformation::decode(src)?.into()),
            FileInformationClassLevel::FILE_ALLOCATION_INFORMATION => {
                Ok(FileAllocationInformation::decode(src)?.into())
            }
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => Ok(FileDirectoryInformation::decode(src)?.into()),
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                Ok(FileFullDirectoryInformation::decode(src)?.into())
            }
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => {
                Ok(FileBothDirectoryInformation::decode(src)?.into())
            }
            FileInformationClassLevel::FILE_NAMES_INFORMATION => Ok(FileNamesInformation::decode(src)?.into()),
            _ => Err(unsupported_value_err!(
                "FileInformationClass::decode",
                "FileInformationClassLevel",
                file_info_class_level.to_string(), in: src)),
        }
    }

    pub fn size(&self) -> usize {
        match self {
            Self::Basic(_) => FileBasicInformation::size(),
            Self::Standard(_) => FileStandardInformation::size(),
            Self::AttributeTag(_) => FileAttributeTagInformation::size(),
            Self::BothDirectory(f) => f.size(),
            Self::FullDirectory(f) => f.size(),
            Self::Names(f) => f.size(),
            Self::Directory(f) => f.size(),
            Self::EndOfFile(_) => FileEndOfFileInformation::size(),
            Self::Disposition(_) => FileDispositionInformation::size(),
            Self::Rename(f) => f.size(),
            Self::Allocation(_) => FileAllocationInformation::size(),
            Self::Stream(f) => f.size(),
        }
    }
}

impl Display for FileInformationClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic(_) => write!(f, "FileBasicInformation"),
            Self::Standard(_) => write!(f, "FileStandardInformation"),
            Self::AttributeTag(_) => write!(f, "FileAttributeTagInformation"),
            Self::BothDirectory(_) => write!(f, "FileBothDirectoryInformation"),
            Self::FullDirectory(_) => write!(f, "FileFullDirectoryInformation"),
            Self::Names(_) => write!(f, "FileNamesInformation"),
            Self::Directory(_) => write!(f, "FileDirectoryInformation"),
            Self::EndOfFile(_) => write!(f, "FileEndOfFileInformation"),
            Self::Disposition(_) => write!(f, "FileDispositionInformation"),
            Self::Rename(_) => write!(f, "FileRenameInformation"),
            Self::Allocation(_) => write!(f, "FileAllocationInformation"),
            Self::Stream(_) => write!(f, "FileStreamInformation"),
        }
    }
}

impl From<FileBasicInformation> for FileInformationClass {
    fn from(f: FileBasicInformation) -> Self {
        Self::Basic(f)
    }
}

impl From<FileStandardInformation> for FileInformationClass {
    fn from(f: FileStandardInformation) -> Self {
        Self::Standard(f)
    }
}

impl From<FileAttributeTagInformation> for FileInformationClass {
    fn from(f: FileAttributeTagInformation) -> Self {
        Self::AttributeTag(f)
    }
}

impl From<FileBothDirectoryInformation> for FileInformationClass {
    fn from(f: FileBothDirectoryInformation) -> Self {
        Self::BothDirectory(f)
    }
}

impl From<FileFullDirectoryInformation> for FileInformationClass {
    fn from(f: FileFullDirectoryInformation) -> Self {
        Self::FullDirectory(f)
    }
}

impl From<FileNamesInformation> for FileInformationClass {
    fn from(f: FileNamesInformation) -> Self {
        Self::Names(f)
    }
}

impl From<FileDirectoryInformation> for FileInformationClass {
    fn from(f: FileDirectoryInformation) -> Self {
        Self::Directory(f)
    }
}

impl From<FileEndOfFileInformation> for FileInformationClass {
    fn from(f: FileEndOfFileInformation) -> Self {
        Self::EndOfFile(f)
    }
}

impl From<FileDispositionInformation> for FileInformationClass {
    fn from(f: FileDispositionInformation) -> Self {
        Self::Disposition(f)
    }
}

impl From<FileRenameInformation> for FileInformationClass {
    fn from(f: FileRenameInformation) -> Self {
        Self::Rename(f)
    }
}

impl From<FileAllocationInformation> for FileInformationClass {
    fn from(f: FileAllocationInformation) -> Self {
        Self::Allocation(f)
    }
}

impl From<FileStreamInformation> for FileInformationClass {
    fn from(f: FileStreamInformation) -> Self {
        Self::Stream(f)
    }
}

/// [2.4.49] FileStreamInformation [MS-FSCC].
///
/// `buffer` contains one or more native `FILE_STREAM_INFORMATION` elements.
/// Each element carries a stream name, size, and allocation size. The Windows
/// backend returns this opaque buffer directly from `NtQueryInformationFile`,
/// preserving the required 8-byte alignment between entries.
///
/// [MS-FSCC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc
#[derive(Debug, PartialEq, Clone)]
pub struct FileStreamInformation {
    buffer: Vec<u8>,
}

impl FileStreamInformation {
    /// Creates a response from a valid `FILE_STREAM_INFORMATION` buffer.
    ///
    /// The buffer is intentionally opaque because the RDPDR query-information
    /// response has the same wire representation as the native Windows query.
    /// Callers must supply entries encoded according to MS-FSCC section 2.4.49.
    pub fn from_buffer(buffer: Vec<u8>) -> Self {
        Self { buffer }
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_slice(&self.buffer);
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.buffer.len()
    }
}

/// [2.4.7] FileBasicInformation \[MS-FSCC\]
///
/// [2.4.7]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/16023025-8a78-492f-8b96-c873b042ac50
#[derive(Debug, PartialEq, Clone)]
pub struct FileBasicInformation {
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub file_attributes: FileAttributes,
    // NOTE: The `reserved` field in the spec MUST not be serialized and sent over RDP, or it will break the server implementation.
    // FreeRDP does the same: https://github.com/FreeRDP/FreeRDP/blob/1adb263813ca2e76a893ef729a04db8f94b5d757/channels/drive/client/drive_file.c#L508
}

impl FileBasicInformation {
    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileBasicInformation", in: src, size: Self::size());
        let creation_time = src.read_i64();
        let last_access_time = src.read_i64();
        let last_write_time = src.read_i64();
        let change_time = src.read_i64();
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        Ok(Self {
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            file_attributes,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_i64(self.creation_time);
        dst.write_i64(self.last_access_time);
        dst.write_i64(self.last_write_time);
        dst.write_i64(self.change_time);
        dst.write_u32(self.file_attributes.bits());
        Ok(())
    }

    pub fn size() -> usize {
        8 // CreationTime
        + 8 // LastAccessTime
        + 8 // LastWriteTime
        + 8 // ChangeTime
        + 4 // FileAttributes
    }
}

/// [2.4.41] FileStandardInformation \[MS-FSCC\]
///
/// [2.4.41]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/5afa7f66-619c-48f3-955f-68c4ece704ae
#[derive(Debug, PartialEq, Clone)]
pub struct FileStandardInformation {
    pub allocation_size: i64,
    pub end_of_file: i64,
    pub number_of_links: u32,
    /// Set to TRUE to indicate that a file deletion has been requested; set to FALSE
    /// otherwise.
    pub delete_pending: Boolean,
    /// Set to TRUE to indicate that the file is a directory; set to FALSE otherwise.
    pub directory: Boolean,
    // NOTE: `reserved` field omitted.
}

impl FileStandardInformation {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_i64(self.allocation_size);
        dst.write_i64(self.end_of_file);
        dst.write_u32(self.number_of_links);
        dst.write_u8(self.delete_pending.into());
        dst.write_u8(self.directory.into());
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileStandardInformation", in: src, size: Self::size());
        let allocation_size = src.read_i64();
        let end_of_file = src.read_i64();
        let number_of_links = src.read_u32();
        let delete_pending = Boolean::from(src.read_u8());
        let directory = Boolean::from(src.read_u8());

        Ok(Self {
            allocation_size,
            end_of_file,
            number_of_links,
            delete_pending,
            directory,
        })
    }

    pub fn size() -> usize {
        8 // AllocationSize
        + 8 // EndOfFile
        + 4 // NumberOfLinks
        + 1 // DeletePending
        + 1 // Directory
    }
}

/// [2.1.8] Boolean
///
/// [2.1.8]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/8ce7b38c-d3cc-415d-ab39-944000ea77ff
#[derive(Debug, PartialEq, Clone, Copy)]
#[repr(u8)]
pub enum Boolean {
    True = 1,
    False = 0,
}

impl From<Boolean> for u8 {
    fn from(boolean: Boolean) -> Self {
        match boolean {
            Boolean::True => 1,
            Boolean::False => 0,
        }
    }
}

impl From<u8> for Boolean {
    fn from(value: u8) -> Self {
        match value {
            1 => Boolean::True,
            _ => Boolean::False,
        }
    }
}

/// [2.4.6] FileAttributeTagInformation \[MS-FSCC\]
///
/// [2.4.6]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/d295752f-ce89-4b98-8553-266d37c84f0e?redirectedfrom=MSDN
#[derive(Debug, PartialEq, Clone)]
pub struct FileAttributeTagInformation {
    pub file_attributes: FileAttributes,
    pub reparse_tag: u32,
}

impl FileAttributeTagInformation {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_u32(self.file_attributes.bits());
        dst.write_u32(self.reparse_tag);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileAttributeTagInformation", in: src, size: Self::size());
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        let reparse_tag = src.read_u32();

        Ok(Self {
            file_attributes,
            reparse_tag,
        })
    }

    fn size() -> usize {
        4 // FileAttributes
        + 4 // ReparseTag
    }
}

/// [2.4.8] FileBothDirectoryInformation \[MS-FSCC\]
///
/// [2.4.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/270df317-9ba5-4ccb-ba00-8d22be139bc5
#[derive(Debug, PartialEq, Clone)]
pub struct FileBothDirectoryInformation {
    pub next_entry_offset: u32,
    pub file_index: u32,
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub end_of_file: i64,
    pub allocation_size: i64,
    pub file_attributes: FileAttributes,
    pub ea_size: u32,
    pub short_name_length: i8,
    // reserved: u8: MUST NOT be added,
    // see https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L907
    pub short_name: [u8; 24], // 24 bytes
    pub file_name: String,
}

impl FileBothDirectoryInformation {
    pub fn new(
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_size: i64,
        file_attributes: FileAttributes,
        file_name: String,
    ) -> Self {
        // Default field values taken from
        // https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L871
        Self {
            next_entry_offset: 0,
            file_index: 0,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file: file_size,
            allocation_size: file_size,
            file_attributes,
            ea_size: 0,
            short_name_length: 0,
            short_name: [0; 24],
            file_name,
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.next_entry_offset);
        dst.write_u32(self.file_index);
        dst.write_i64(self.creation_time);
        dst.write_i64(self.last_access_time);
        dst.write_i64(self.last_write_time);
        dst.write_i64(self.change_time);
        dst.write_i64(self.end_of_file);
        dst.write_i64(self.allocation_size);
        dst.write_u32(self.file_attributes.bits());
        dst.write_u32(cast_length!(
            "FileBothDirectoryInformation::encode",
            "file_name_length",
            encoded_str_len(&self.file_name, CharacterSet::Unicode, false), in: dst)?);
        dst.write_u32(self.ea_size);
        dst.write_i8(self.short_name_length);
        // reserved u8 MUST NOT be added,
        // see https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L907
        dst.write_slice(&self.short_name);
        write_string_to_cursor(dst, &self.file_name, CharacterSet::Unicode, false)?;
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        const FIXED_PART_SIZE: usize = 4 // NextEntryOffset
            + 4 // FileIndex
            + 8 // CreationTime
            + 8 // LastAccessTime
            + 8 // LastWriteTime
            + 8 // ChangeTime
            + 8 // EndOfFile
            + 8 // AllocationSize
            + 4 // FileAttributes
            + 4 // FileNameLength
            + 4 // EaSize
            + 1 // ShortNameLength
            + 24; // ShortName
        ensure_size!(ctx: "FileBothDirectoryInformation", in: src, size: FIXED_PART_SIZE);
        let next_entry_offset = src.read_u32();
        let file_index = src.read_u32();
        let creation_time = src.read_i64();
        let last_access_time = src.read_i64();
        let last_write_time = src.read_i64();
        let change_time = src.read_i64();
        let end_of_file = src.read_i64();
        let allocation_size = src.read_i64();
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        let file_name_length = cast_length!("FileBothDirectoryInformation", "file_name_length", src.read_u32())?;
        let ea_size = src.read_u32();
        let short_name_length = i8::from_ne_bytes([src.read_u8()]);
        // reserved u8 MUST NOT be present, see the encode-side note above.
        let mut short_name = [0u8; 24];
        short_name.copy_from_slice(src.read_slice(24));
        ensure_size!(ctx: "FileBothDirectoryInformation", in: src, size: file_name_length);
        let file_name = decode_string(src.read_slice(file_name_length), CharacterSet::Unicode, false)?;

        Ok(Self {
            next_entry_offset,
            file_index,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file,
            allocation_size,
            file_attributes,
            ea_size,
            short_name_length,
            short_name,
            file_name,
        })
    }

    fn size(&self) -> usize {
        4 // NextEntryOffset
        + 4 // FileIndex
        + 8 // CreationTime
        + 8 // LastAccessTime
        + 8 // LastWriteTime
        + 8 // ChangeTime
        + 8 // EndOfFile
        + 8 // AllocationSize
        + 4 // FileAttributes
        + 4 // FileNameLength
        + 4 // EaSize
        + 1 // ShortNameLength
        + 24 // ShortName
        + encoded_str_len(&self.file_name, CharacterSet::Unicode, false)
    }
}

/// [2.4.14] FileFullDirectoryInformation \[MS-FSCC\]
///
/// [2.4.14]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/e8d926d1-3a22-4654-be9c-58317a85540b
#[derive(Debug, PartialEq, Clone)]
pub struct FileFullDirectoryInformation {
    pub next_entry_offset: u32,
    pub file_index: u32,
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub end_of_file: i64,
    pub allocation_size: i64,
    pub file_attributes: FileAttributes,
    pub ea_size: u32,
    pub file_name: String,
}

impl FileFullDirectoryInformation {
    pub fn new(
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_size: i64,
        file_attributes: FileAttributes,
        file_name: String,
    ) -> Self {
        // Default field values taken from
        // https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L871
        Self {
            next_entry_offset: 0,
            file_index: 0,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file: file_size,
            allocation_size: file_size,
            file_attributes,
            ea_size: 0,
            file_name,
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.next_entry_offset);
        dst.write_u32(self.file_index);
        dst.write_i64(self.creation_time);
        dst.write_i64(self.last_access_time);
        dst.write_i64(self.last_write_time);
        dst.write_i64(self.change_time);
        dst.write_i64(self.end_of_file);
        dst.write_i64(self.allocation_size);
        dst.write_u32(self.file_attributes.bits());
        dst.write_u32(cast_length!(
            "FileFullDirectoryInformation::encode",
            "file_name_length",
            encoded_str_len(&self.file_name, CharacterSet::Unicode, false), in: dst)?);
        dst.write_u32(self.ea_size);
        write_string_to_cursor(dst, &self.file_name, CharacterSet::Unicode, false)?;
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        const FIXED_PART_SIZE: usize = 4 // NextEntryOffset
            + 4 // FileIndex
            + 8 // CreationTime
            + 8 // LastAccessTime
            + 8 // LastWriteTime
            + 8 // ChangeTime
            + 8 // EndOfFile
            + 8 // AllocationSize
            + 4 // FileAttributes
            + 4 // FileNameLength
            + 4; // EaSize
        ensure_size!(ctx: "FileFullDirectoryInformation", in: src, size: FIXED_PART_SIZE);
        let next_entry_offset = src.read_u32();
        let file_index = src.read_u32();
        let creation_time = src.read_i64();
        let last_access_time = src.read_i64();
        let last_write_time = src.read_i64();
        let change_time = src.read_i64();
        let end_of_file = src.read_i64();
        let allocation_size = src.read_i64();
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        let file_name_length = cast_length!("FileFullDirectoryInformation", "file_name_length", src.read_u32())?;
        let ea_size = src.read_u32();
        ensure_size!(ctx: "FileFullDirectoryInformation", in: src, size: file_name_length);
        let file_name = decode_string(src.read_slice(file_name_length), CharacterSet::Unicode, false)?;

        Ok(Self {
            next_entry_offset,
            file_index,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file,
            allocation_size,
            file_attributes,
            ea_size,
            file_name,
        })
    }

    fn size(&self) -> usize {
        4 // NextEntryOffset
        + 4 // FileIndex
        + 8 // CreationTime
        + 8 // LastAccessTime
        + 8 // LastWriteTime
        + 8 // ChangeTime
        + 8 // EndOfFile
        + 8 // AllocationSize
        + 4 // FileAttributes
        + 4 // FileNameLength
        + 4 // EaSize
        + encoded_str_len(&self.file_name, CharacterSet::Unicode, false)
    }
}

/// [2.4.28] FileNamesInformation \[MS-FSCC\]
///
/// [2.4.28]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/a289f7a8-83d2-4927-8c88-b2d328dde5a5?redirectedfrom=MSDN
#[derive(Debug, PartialEq, Clone)]
pub struct FileNamesInformation {
    pub next_entry_offset: u32,
    pub file_index: u32,
    pub file_name: String,
}

impl FileNamesInformation {
    pub fn new(file_name: String) -> Self {
        // Default field values taken from
        // https://github.com/FreeRDP/FreeRDP/blob/dfa231c0a55b005af775b833f92f6bcd30363d77/channels/drive/client/drive_file.c#L912
        Self {
            next_entry_offset: 0,
            file_index: 0,
            file_name,
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.next_entry_offset);
        dst.write_u32(self.file_index);
        dst.write_u32(cast_length!(
            "FileNamesInformation::encode",
            "file_name_length",
            encoded_str_len(&self.file_name, CharacterSet::Unicode, false), in: dst)?);
        write_string_to_cursor(dst, &self.file_name, CharacterSet::Unicode, false)?;
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        const FIXED_PART_SIZE: usize = 4 // NextEntryOffset
            + 4 // FileIndex
            + 4; // FileNameLength
        ensure_size!(ctx: "FileNamesInformation", in: src, size: FIXED_PART_SIZE);
        let next_entry_offset = src.read_u32();
        let file_index = src.read_u32();
        let file_name_length = cast_length!("FileNamesInformation", "file_name_length", src.read_u32())?;
        ensure_size!(ctx: "FileNamesInformation", in: src, size: file_name_length);
        let file_name = decode_string(src.read_slice(file_name_length), CharacterSet::Unicode, false)?;

        Ok(Self {
            next_entry_offset,
            file_index,
            file_name,
        })
    }

    fn size(&self) -> usize {
        4 // NextEntryOffset
        + 4 // FileIndex
        + 4 // FileNameLength
        + encoded_str_len(&self.file_name, CharacterSet::Unicode, false)
    }
}

/// [2.4.10] FileDirectoryInformation \[MS-FSCC\]
///
/// [2.4.10]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/b38bf518-9057-4c88-9ddd-5e2d3976a64b
#[derive(Debug, PartialEq, Clone)]
pub struct FileDirectoryInformation {
    pub next_entry_offset: u32,
    pub file_index: u32,
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub end_of_file: i64,
    pub allocation_size: i64,
    pub file_attributes: FileAttributes,
    pub file_name: String,
}

impl FileDirectoryInformation {
    pub fn new(
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_size: i64,
        file_attributes: FileAttributes,
        file_name: String,
    ) -> Self {
        // Default field values taken from
        // https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_file.c#L796
        Self {
            next_entry_offset: 0,
            file_index: 0,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file: file_size,
            allocation_size: file_size,
            file_attributes,
            file_name,
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.next_entry_offset);
        dst.write_u32(self.file_index);
        dst.write_i64(self.creation_time);
        dst.write_i64(self.last_access_time);
        dst.write_i64(self.last_write_time);
        dst.write_i64(self.change_time);
        dst.write_i64(self.end_of_file);
        dst.write_i64(self.allocation_size);
        dst.write_u32(self.file_attributes.bits());
        dst.write_u32(cast_length!(
            "FileDirectoryInformation::encode",
            "file_name_length",
            encoded_str_len(&self.file_name, CharacterSet::Unicode, false), in: dst)?);
        write_string_to_cursor(dst, &self.file_name, CharacterSet::Unicode, false)?;
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        const FIXED_PART_SIZE: usize = 4 // NextEntryOffset
            + 4 // FileIndex
            + 8 // CreationTime
            + 8 // LastAccessTime
            + 8 // LastWriteTime
            + 8 // ChangeTime
            + 8 // EndOfFile
            + 8 // AllocationSize
            + 4 // FileAttributes
            + 4; // FileNameLength
        ensure_size!(ctx: "FileDirectoryInformation", in: src, size: FIXED_PART_SIZE);
        let next_entry_offset = src.read_u32();
        let file_index = src.read_u32();
        let creation_time = src.read_i64();
        let last_access_time = src.read_i64();
        let last_write_time = src.read_i64();
        let change_time = src.read_i64();
        let end_of_file = src.read_i64();
        let allocation_size = src.read_i64();
        let file_attributes = FileAttributes::from_bits_retain(src.read_u32());
        let file_name_length = cast_length!("FileDirectoryInformation", "file_name_length", src.read_u32())?;
        ensure_size!(ctx: "FileDirectoryInformation", in: src, size: file_name_length);
        let file_name = decode_string(src.read_slice(file_name_length), CharacterSet::Unicode, false)?;

        Ok(Self {
            next_entry_offset,
            file_index,
            creation_time,
            last_access_time,
            last_write_time,
            change_time,
            end_of_file,
            allocation_size,
            file_attributes,
            file_name,
        })
    }

    fn size(&self) -> usize {
        4 // NextEntryOffset
        + 4 // FileIndex
        + 8 // CreationTime
        + 8 // LastAccessTime
        + 8 // LastWriteTime
        + 8 // ChangeTime
        + 8 // EndOfFile
        + 8 // AllocationSize
        + 4 // FileAttributes
        + 4 // FileNameLength
        + encoded_str_len(&self.file_name, CharacterSet::Unicode, false)
    }
}

/// [2.2.1.4.2] Device Close Request (DR_CLOSE_REQ)
///
/// [2.2.1.4.2]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/3ec6627f-9e0f-4941-a828-3fc6ed63d9e7
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceCloseRequest {
    pub device_io_request: DeviceIoRequest,
    // Padding (32 bytes): ignored as per FreeRDP:
    // https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L236
}

impl DeviceCloseRequest {
    const FIXED_PART_SIZE: usize = 32; // Padding

    pub fn decode(dev_io_req: DeviceIoRequest) -> Self {
        Self {
            device_io_request: dev_io_req,
        }
    }

    /// The 32-byte padding this decodes past (see the struct's own doc comment) is only
    /// ignorable on the read side because it is unread here, not because the wire format
    /// omits it; a real peer still expects a fixed-size `DR_CLOSE_REQ`, so encode writes it.
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "DeviceCloseRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        write_padding!(dst, Self::FIXED_PART_SIZE);
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

/// [2.2.1.4] Device I/O Request (DR_DEVICE_IOREQUEST) for an `IRP_MJ_FLUSH_BUFFERS` operation.
///
/// Flush requests have no operation-specific payload beyond the shared Device I/O Request header.
///
/// [2.2.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/89bb51af-c54d-40fb-81c1-d1bb353c4536
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceFlushBuffersRequest {
    pub device_io_request: DeviceIoRequest,
}

impl DeviceFlushBuffersRequest {
    pub fn decode(device_io_request: DeviceIoRequest) -> Self {
        Self { device_io_request }
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.device_io_request.encode(dst)
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size()
    }
}

/// [2.2.1.5] Device I/O Response (DR_DEVICE_IOCOMPLETION) for an `IRP_MJ_FLUSH_BUFFERS` operation.
///
/// Flush responses have no operation-specific payload beyond the shared Device I/O Response header.
///
/// [2.2.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/1c412a84-0776-4984-b35c-3f0445fcae65
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceFlushBuffersResponse {
    pub device_io_response: DeviceIoResponse,
}

impl DeviceFlushBuffersResponse {
    const NAME: &'static str = "DR_FLUSH_BUFFERS_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.device_io_response.encode(dst)
    }

    pub fn decode(device_io_response: DeviceIoResponse) -> Self {
        Self { device_io_response }
    }

    pub fn size(&self) -> usize {
        self.device_io_response.size()
    }
}

/// [2.2.1.5.2] Device Close Response (DR_CLOSE_RSP)
///
/// [2.2.1.5.2]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/0dae7031-cfd8-4f14-908c-ec06e14997b5
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceCloseResponse {
    pub device_io_response: DeviceIoResponse,
    // Padding (4 bytes):  An array of 4 bytes. Reserved. This field can be set to any value and MUST be ignored.
}

impl DeviceCloseResponse {
    const NAME: &'static str = "DR_CLOSE_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_response.encode(dst)?;
        dst.write_u32(0); // Padding
        Ok(())
    }

    pub fn decode(device_io_response: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        read_padding!(src, 4); // Padding: reserved, MUST be ignored.

        Ok(Self { device_io_response })
    }

    pub fn size(&self) -> usize {
        self.device_io_response.size() // DeviceIoResponse
        + 4 // Padding
    }
}

/// [2.2.3.3.10] Server Drive Query Directory Request (DR_DRIVE_QUERY_DIRECTORY_REQ)
///
/// [2.2.3.3.10]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/458019d2-5d5a-4fd4-92ef-8c05f8d7acb1
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveQueryDirectoryRequest {
    pub device_io_request: DeviceIoRequest,
    pub file_info_class_lvl: FileInformationClassLevel,
    pub initial_query: u8,
    pub path: String,
}

impl ServerDriveQueryDirectoryRequest {
    const FIXED_PART_SIZE: usize = 4 /* FsInformationClass */ + 1 /* InitialQuery */ + 4 /* PathLength */ + 23 /* Padding */;

    pub fn decode(device_io_request: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Self::decode_class(device_io_request, src)?
            .supported_or_invalid("ServerDriveQueryDirectoryRequest::decode", "file_info_class_lvl")
    }

    fn decode_class(device_io_request: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<ClassDecode<Self>> {
        ensure_fixed_part_size!(in: src);
        let file_info_class_lvl = FileInformationClassLevel::from(src.read_u32());
        let initial_query = src.read_u8();
        let path_length_field = src.read_u32();
        let path_length = cast_length!("ServerDriveQueryDirectoryRequest", "path_length", path_length_field, in: src)?;
        // Padding (23 bytes): An array of 23 bytes. This field is unused and MUST be ignored.
        read_padding!(src, 23);

        ensure_size!(in: src, size: path_length);

        // This field MUST contain one of the following values.
        if !matches!(
            file_info_class_lvl,
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION
                | FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION
                | FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION
                | FileInformationClassLevel::FILE_NAMES_INFORMATION
        ) {
            read_padding!(src, path_length);
            return Ok(ClassDecode::Unsupported {
                device_io_request,
                length: path_length_field,
            });
        }

        let path = if initial_query == 0 {
            // MS-RDPEFS explicitly ignores the continuation path, including its
            // declared length and contents.
            read_padding!(src, path_length);
            String::new()
        } else {
            decode_string(src.read_slice(path_length), CharacterSet::Unicode, true)?
        };

        Ok(ClassDecode::Supported(Self {
            device_io_request,
            file_info_class_lvl,
            initial_query,
            path,
        }))
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveQueryDirectoryRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.file_info_class_lvl.clone().into());
        dst.write_u8(self.initial_query);
        let path_len = if self.initial_query == 0 {
            0
        } else {
            cast_length!(
                "ServerDriveQueryDirectoryRequest",
                "path_length",
                encoded_str_len(&self.path, CharacterSet::Unicode, true)
            )?
        };
        dst.write_u32(path_len);
        write_padding!(dst, 23); // Padding
        if self.initial_query != 0 {
            write_string_to_cursor(dst, &self.path, CharacterSet::Unicode, true)?;
        }
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size()
            + Self::FIXED_PART_SIZE
            + if self.initial_query == 0 {
                0
            } else {
                encoded_str_len(&self.path, CharacterSet::Unicode, true)
            }
    }
}

/// 2.2.3.3.11 Server Drive NotifyChange Directory Request (DR_DRIVE_NOTIFY_CHANGE_DIRECTORY_REQ)
///
/// [2.2.3.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/ed05e73d-e53e-4261-a1e1-365a70ba6512
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveNotifyChangeDirectoryRequest {
    pub device_io_request: DeviceIoRequest,
    pub watch_tree: u8,
    pub completion_filter: u32,
}

impl ServerDriveNotifyChangeDirectoryRequest {
    const FIXED_PART_SIZE: usize = 1 /* WatchTree */ + 4 /* CompletionFilter */ + 27 /* Padding */;

    pub fn decode(device_io_request: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let watch_tree = src.read_u8();
        let completion_filter = src.read_u32();
        // Padding (27 bytes): An array of 27 bytes. This field is unused and MUST be ignored.
        read_padding!(src, 27);

        Ok(Self {
            device_io_request,
            watch_tree,
            completion_filter,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveNotifyChangeDirectoryRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u8(self.watch_tree);
        dst.write_u32(self.completion_filter);
        write_padding!(dst, 27); // Padding
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

/// [2.2.3.4.10] Client Drive Query Directory Response (DR_DRIVE_QUERY_DIRECTORY_RSP)
///
/// [2.2.3.4.10]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/9c929407-a833-4893-8f20-90c984756140
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveQueryDirectoryResponse {
    pub device_io_reply: DeviceIoResponse,
    /// All records in the response, in wire order.
    ///
    /// Directory records must have the same information class.
    /// Their `next_entry_offset` fields are derived when encoding, rather than trusted.
    /// A single non-directory record is also accepted for compatibility.
    pub entries: Vec<FileInformationClass>,
}

impl ClientDriveQueryDirectoryResponse {
    const NAME: &'static str = "DR_DRIVE_QUERY_DIRECTORY_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if let Some(first) = self.entries.first() {
            if self
                .entries
                .iter()
                .any(|entry| core::mem::discriminant(entry) != core::mem::discriminant(first))
            {
                return Err(invalid_field_err!(
                    Self::NAME,
                    "entries",
                    "information classes do not match"
                ));
            }
            if 1 < self.entries.len() && !Self::is_directory_entry(first) {
                return Err(invalid_field_err!(
                    Self::NAME,
                    "entries",
                    "non-directory records cannot be chained"
                ));
            }
        }

        let buffer_size = self.buffer_size();
        let length = cast_length!(Self::NAME, "Length", buffer_size, in: dst)?;
        let size = self.device_io_reply.size()
            + 4 /* Length */
            + if self.entries.is_empty() { 1 /* Padding */ } else { buffer_size };
        ensure_size!(in: dst, size: size);
        self.device_io_reply.encode(dst)?;
        dst.write_u32(length);
        for (index, entry) in self.entries.iter().enumerate() {
            let size = entry.size();
            let padding = if index + 1 < self.entries.len() {
                Self::alignment_padding(size)
            } else {
                0
            };
            let next_entry_offset = if index + 1 < self.entries.len() {
                cast_length!(Self::NAME, "NextEntryOffset", size + padding, in: dst)?
            } else {
                0u32
            };
            let start = dst.pos();
            entry.encode(dst)?;
            if Self::is_directory_entry(entry) {
                // UNTESTED: Normalizing offsets must not clone records or strings, since batches can be large.
                // Check allocations when changing this in-place update.
                dst.inner_mut()[start..start + 4].copy_from_slice(&next_entry_offset.to_le_bytes());
            }
            write_padding!(dst, padding);
        }
        if self.entries.is_empty() {
            // Preserve the single-byte padding used by existing clients for empty responses.
            write_padding!(dst, 1);
        }
        Ok(())
    }

    /// Decodes the response body. `file_info_class_lvl` is not carried on the wire (per
    /// MS-RDPEFS 2.2.3.4.10): the receiver must already know it from the
    /// [`ServerDriveQueryDirectoryRequest`] this completes, so it is supplied by the caller.
    ///
    /// The declared buffer length bounds every record, including its name and padding.
    /// Non-final offsets must be 8-byte aligned and include the complete record.
    /// The final record may be unpadded or padded to the next 8-byte boundary.
    /// Alignment bytes are ignored, as required by MS-FSCC.
    /// A single remaining byte outside the buffer is accepted as optional response padding.
    pub fn decode_for_class(
        file_info_class_lvl: FileInformationClassLevel,
        device_io_reply: DeviceIoResponse,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "Length", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: length);
        let mut body = ReadCursor::new(src.read_slice(length));
        let mut entries = Vec::new();
        let layout = match file_info_class_lvl {
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => Some((64, 60)),
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => Some((68, 60)),
            FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => Some((93, 60)),
            FileInformationClassLevel::FILE_NAMES_INFORMATION => Some((12, 8)),
            _ => None,
        };
        if let Some((fixed_size, name_length_offset)) = layout {
            // INVARIANT: Each non-final record consumes a positive, aligned number of bounded bytes.
            while !body.is_empty() {
                ensure_size!(ctx: Self::NAME, in: body, size: fixed_size);
                let next_entry_offset = cast_length!(Self::NAME, "NextEntryOffset", body.peek_u32())?;
                let record_length = if next_entry_offset == 0 {
                    body.len()
                } else {
                    if !(next_entry_offset < body.len() && next_entry_offset % 8 == 0) {
                        return Err(invalid_field_err!(
                            Self::NAME,
                            "NextEntryOffset",
                            "invalid record boundary"
                        ));
                    }
                    next_entry_offset
                };
                let mut record = ReadCursor::new(body.read_slice(record_length));
                ensure_size!(ctx: Self::NAME, in: record, size: fixed_size);
                // Each class header includes the complete FileNameLength field.
                let name_length = ReadCursor::new(&record.remaining()[name_length_offset..]).read_u32();
                if !name_length.is_multiple_of(2) {
                    return Err(invalid_field_err!(
                        Self::NAME,
                        "FileNameLength",
                        "odd UTF-16 byte length"
                    ));
                }
                if file_info_class_lvl == FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION {
                    let short_name_length = record.remaining()[68];
                    if !(short_name_length <= 24 && short_name_length.is_multiple_of(2)) {
                        return Err(invalid_field_err!(
                            Self::NAME,
                            "ShortNameLength",
                            "invalid UTF-16 byte length"
                        ));
                    }
                }
                let entry = FileInformationClass::decode(file_info_class_lvl.clone(), record_length, &mut record)?;
                if next_entry_offset == 0
                    && !(record.is_empty() || record.len() == Self::alignment_padding(record.pos()))
                {
                    return Err(invalid_field_err!(
                        Self::NAME,
                        "Padding",
                        "invalid directory record padding length"
                    ));
                }
                entries.push(entry);
                if next_entry_offset == 0 {
                    break;
                }
            }
        } else if !body.is_empty() {
            entries.push(FileInformationClass::decode(file_info_class_lvl, length, &mut body)?);
            if !body.is_empty() {
                return Err(invalid_field_err!(
                    Self::NAME,
                    "Length",
                    "trailing non-directory record data"
                ));
            }
        }
        // The cursor may also contain a following message, which must not be consumed as padding.
        if src.len() == 1 {
            read_padding!(src, 1);
        }

        Ok(Self {
            device_io_reply,
            entries,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
            + 4 /* Length */
            + if self.entries.is_empty() { 1 /* Padding */ } else { self.buffer_size() }
    }

    fn buffer_size(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let size = entry.size();
                size + if index + 1 < self.entries.len() {
                    Self::alignment_padding(size)
                } else {
                    0
                }
            })
            .sum()
    }

    fn alignment_padding(size: usize) -> usize {
        (8 - size % 8) % 8
    }

    fn is_directory_entry(entry: &FileInformationClass) -> bool {
        matches!(
            entry,
            FileInformationClass::Directory(_)
                | FileInformationClass::FullDirectory(_)
                | FileInformationClass::BothDirectory(_)
                | FileInformationClass::Names(_)
        )
    }
}

/// [2.2.3.3.6] Server Drive Query Volume Information Request
///
/// We only need to read the buffer up to the FileInformationClass to get the job done, so the rest of the fields in
/// this structure are discarded. See FreeRDP:
/// <https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L464>
///
/// [2.2.3.3.6]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/484e622d-0e2b-423c-8461-7de38878effb
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveQueryVolumeInformationRequest {
    pub device_io_request: DeviceIoRequest,
    pub fs_info_class_lvl: FileSystemInformationClassLevel,
}

impl ServerDriveQueryVolumeInformationRequest {
    const FIXED_PART_SIZE: usize = 4 /* FsInformationClass */ + 4 /* Length */ + 24 /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Self::decode_class(dev_io_req, src)?
            .supported_or_invalid("ServerDriveQueryVolumeInformationRequest::decode", "fs_info_class_lvl")
    }

    fn decode_class(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<ClassDecode<Self>> {
        ensure_fixed_part_size!(in: src);
        let fs_info_class_lvl = FileSystemInformationClassLevel::from(src.read_u32());

        // We only need to read the buffer up to the FileInformationClass to get the job done, so the rest of the fields in
        // this structure are discarded. See FreeRDP:
        // https://github.com/FreeRDP/FreeRDP/blob/511444a65e7aa2f537c5e531fa68157a50c1bd4d/channels/drive/client/drive_main.c#L464
        let length_field = src.read_u32(); // Length
        let length = cast_length!("ServerDriveQueryVolumeInformationRequest", "length", length_field, in: src)?;
        read_padding!(src, 24); // Padding
        ensure_size!(in: src, size: length);
        read_padding!(src, length); // QueryVolumeBuffer

        // This field MUST contain one of the following values.
        if !matches!(
            fs_info_class_lvl,
            FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION
                | FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION
                | FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION
                | FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION
                | FileSystemInformationClassLevel::FILE_FS_DEVICE_INFORMATION
        ) {
            return Ok(ClassDecode::Unsupported {
                device_io_request: dev_io_req,
                length: length_field,
            });
        }

        Ok(ClassDecode::Supported(Self {
            device_io_request: dev_io_req,
            fs_info_class_lvl,
        }))
    }

    /// A request built by this crate never carries a QueryVolumeBuffer: decode already
    /// discards it (see the struct's own doc comment), so there is no round-tripped content
    /// to write back. Length is encoded as 0 accordingly.
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveQueryVolumeInformationRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.fs_info_class_lvl.clone().into());
        dst.write_u32(0); // Length
        write_padding!(dst, 24); // Padding
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

/// [2.2.3.3.7] Server Drive Set Volume Information Request (DR_DRIVE_SET_VOLUME_INFORMATION_REQ)
///
/// [2.2.3.3.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/1bd714f0-2ca6-4651-97f2-778c22d5e36e
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveSetVolumeInformationRequest {
    pub device_io_request: DeviceIoRequest,
    pub set_volume_buffer_length: u32,
    /// Requested volume label decoded from `FileFsLabelInformation`.
    ///
    /// Implementations may reject relabeling according to their local security
    /// policy, but retaining the value keeps the request fully decoded.
    pub volume_label: UnframedString,
}

impl ServerDriveSetVolumeInformationRequest {
    const FIXED_PART_SIZE: usize = 4 /* FsInformationClass */ + 4 /* Length */ + 24 /* Padding */;

    pub fn decode(device_io_request: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let (fs_info_class_lvl, set_volume_buffer_length, buffer) = Self::decode_frame(src)?;
        // This field MUST contain the following value.
        if fs_info_class_lvl != FileSystemInformationClassLevel::FILE_FS_LABEL_INFORMATION {
            return Err(invalid_field_err!(
                "ServerDriveSetVolumeInformationRequest::decode",
                "fs_info_class_lvl",
                "received invalid level"
            ));
        }

        if buffer.len() < 4 {
            return Err(invalid_field_err!(
                "ServerDriveSetVolumeInformationRequest::decode",
                "set_volume_buffer_length",
                "buffer is shorter than FileFsLabelInformation"
            ));
        }
        let label_length = cast_length!(
            "ServerDriveSetVolumeInformationRequest",
            "volume_label_length",
            u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]])
        )?;
        let volume_label = UnframedString::decode_from_byte_len(&mut ReadCursor::new(&buffer[4..]), label_length)?;

        Ok(Self {
            device_io_request,
            set_volume_buffer_length,
            volume_label,
        })
    }

    /// Reads the FsInformationClass, the Length field and the SetVolumeBuffer it declares.
    fn decode_frame<'a>(src: &mut ReadCursor<'a>) -> DecodeResult<(FileSystemInformationClassLevel, u32, &'a [u8])> {
        ensure_fixed_part_size!(in: src);
        let fs_info_class_lvl = FileSystemInformationClassLevel::from(src.read_u32());
        let set_volume_buffer_length = src.read_u32();
        read_padding!(src, 24);
        let length = cast_length!(
            "ServerDriveSetVolumeInformationRequest",
            "set_volume_buffer_length",
            set_volume_buffer_length
        )?;
        ensure_size!(in: src, size: length);

        Ok((fs_info_class_lvl, set_volume_buffer_length, src.read_slice(length)))
    }
}

/// [2.5] File System Information Classes [MS-FSCC]
///
/// [2.5] <https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/ee12042a-9352-46e3-9f67-c094b75fe6c3>
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct FileSystemInformationClassLevel(u32);

impl FileSystemInformationClassLevel {
    /// FileFsVolumeInformation
    pub const FILE_FS_VOLUME_INFORMATION: Self = Self(1);
    /// FileFsLabelInformation
    pub const FILE_FS_LABEL_INFORMATION: Self = Self(2);
    /// FileFsSizeInformation
    pub const FILE_FS_SIZE_INFORMATION: Self = Self(3);
    /// FileFsDeviceInformation
    pub const FILE_FS_DEVICE_INFORMATION: Self = Self(4);
    /// FileFsAttributeInformation
    pub const FILE_FS_ATTRIBUTE_INFORMATION: Self = Self(5);
    /// FileFsControlInformation
    pub const FILE_FS_CONTROL_INFORMATION: Self = Self(6);
    /// FileFsFullSizeInformation
    pub const FILE_FS_FULL_SIZE_INFORMATION: Self = Self(7);
    /// FileFsObjectIdInformation
    pub const FILE_FS_OBJECT_ID_INFORMATION: Self = Self(8);
    /// FileFsDriverPathInformation
    pub const FILE_FS_DRIVER_PATH_INFORMATION: Self = Self(9);
    /// FileFsVolumeFlagsInformation
    pub const FILE_FS_VOLUME_FLAGS_INFORMATION: Self = Self(10);
    /// FileFsSectorSizeInformation
    pub const FILE_FS_SECTOR_SIZE_INFORMATION: Self = Self(11);
}

impl From<u32> for FileSystemInformationClassLevel {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<FileSystemInformationClassLevel> for u32 {
    fn from(fs_info_class_lvl: FileSystemInformationClassLevel) -> Self {
        fs_info_class_lvl.0
    }
}

/// [2.5] File System Information Classes
///
/// [2.5]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/ee12042a-9352-46e3-9f67-c094b75fe6c3
#[derive(Debug, PartialEq, Clone)]
pub enum FileSystemInformationClass {
    FileFsVolumeInformation(FileFsVolumeInformation),
    FileFsSizeInformation(FileFsSizeInformation),
    FileFsAttributeInformation(FileFsAttributeInformation),
    FileFsFullSizeInformation(FileFsFullSizeInformation),
    FileFsDeviceInformation(FileFsDeviceInformation),
}

impl FileSystemInformationClass {
    /// `length` is unused by every variant currently decodable here (each has a
    /// self-describing fixed or length-prefixed layout), but is accepted for symmetry with
    /// [`FileInformationClass::decode`] and in case a future variant needs it.
    fn decode(
        fs_info_class_lvl: FileSystemInformationClassLevel,
        _length: usize,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Self> {
        match fs_info_class_lvl {
            FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION => {
                Ok(FileFsVolumeInformation::decode(src)?.into())
            }
            FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION => Ok(FileFsSizeInformation::decode(src)?.into()),
            FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION => {
                Ok(FileFsAttributeInformation::decode(src)?.into())
            }
            FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION => {
                Ok(FileFsFullSizeInformation::decode(src)?.into())
            }
            FileSystemInformationClassLevel::FILE_FS_DEVICE_INFORMATION => {
                Ok(FileFsDeviceInformation::decode(src)?.into())
            }
            _ => Err(unsupported_value_err!(
                "FileSystemInformationClass::decode",
                "FileSystemInformationClassLevel",
                format!("{fs_info_class_lvl:?}")
            )),
        }
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        match self {
            Self::FileFsVolumeInformation(f) => f.encode(dst),
            Self::FileFsSizeInformation(f) => f.encode(dst),
            Self::FileFsAttributeInformation(f) => f.encode(dst),
            Self::FileFsFullSizeInformation(f) => f.encode(dst),
            Self::FileFsDeviceInformation(f) => f.encode(dst),
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::FileFsVolumeInformation(f) => f.size(),
            Self::FileFsSizeInformation(f) => f.size(),
            Self::FileFsAttributeInformation(f) => f.size(),
            Self::FileFsFullSizeInformation(_) => FileFsFullSizeInformation::size(),
            Self::FileFsDeviceInformation(_) => FileFsDeviceInformation::size(),
        }
    }
}

impl From<FileFsVolumeInformation> for FileSystemInformationClass {
    fn from(file_fs_vol_info: FileFsVolumeInformation) -> Self {
        Self::FileFsVolumeInformation(file_fs_vol_info)
    }
}

impl From<FileFsSizeInformation> for FileSystemInformationClass {
    fn from(file_fs_vol_info: FileFsSizeInformation) -> Self {
        Self::FileFsSizeInformation(file_fs_vol_info)
    }
}

impl From<FileFsAttributeInformation> for FileSystemInformationClass {
    fn from(file_fs_vol_info: FileFsAttributeInformation) -> Self {
        Self::FileFsAttributeInformation(file_fs_vol_info)
    }
}

impl From<FileFsFullSizeInformation> for FileSystemInformationClass {
    fn from(file_fs_vol_info: FileFsFullSizeInformation) -> Self {
        Self::FileFsFullSizeInformation(file_fs_vol_info)
    }
}

impl From<FileFsDeviceInformation> for FileSystemInformationClass {
    fn from(file_fs_vol_info: FileFsDeviceInformation) -> Self {
        Self::FileFsDeviceInformation(file_fs_vol_info)
    }
}

/// [2.5.9] FileFsVolumeInformation
///
/// [2.5.9]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/bf691378-c34e-4a13-976e-404ea1a87738
#[derive(Debug, PartialEq, Clone)]
pub struct FileFsVolumeInformation {
    pub volume_creation_time: i64,
    pub volume_serial_number: u32,
    pub supports_objects: Boolean,
    pub volume_label: UnframedString,
}

impl FileFsVolumeInformation {
    const TERMINATOR_SIZE: usize = 2;

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_i64(self.volume_creation_time);
        dst.write_u32(self.volume_serial_number);
        dst.write_u32(cast_length!(
            "FileFsVolumeInformation::encode",
            "volume_label_length",
            self.volume_label.wire_size() + Self::TERMINATOR_SIZE, in: dst)?);
        dst.write_u8(self.supports_objects.into());
        // MS-RDPEFS requires the FileFsVolumeInformation reserved byte to be
        // omitted from the RDPDR query-volume response.
        self.volume_label.encode_into(dst)?;
        dst.write_u16(0);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileFsVolumeInformation", in: src, size: 17);
        let volume_creation_time = src.read_i64();
        let volume_serial_number = src.read_u32();
        let volume_label_length = cast_length!("FileFsVolumeInformation", "volume_label_length", src.read_u32())?;
        let supports_objects = Boolean::from(src.read_u8());
        // MS-RDPEFS omits the FileFsVolumeInformation reserved byte from this response, matching encode above.
        ensure_size!(ctx: "FileFsVolumeInformation", in: src, size: volume_label_length);
        let bytes = src.read_slice(volume_label_length);
        let count = bytes
            .chunks_exact(2)
            .position(|unit| unit == [0, 0])
            .unwrap_or(bytes.len() / 2);
        let volume_label = UnframedString::decode(&mut ReadCursor::new(bytes), count)?;

        Ok(Self {
            volume_creation_time,
            volume_serial_number,
            supports_objects,
            volume_label,
        })
    }

    pub fn size(&self) -> usize {
        8 // VolumeCreationTime
        + 4 // VolumeSerialNumber
        + 4 // VolumeLabelLength
        + 1 // SupportsObjects
        + self.volume_label.wire_size() // VolumeLabel
        + Self::TERMINATOR_SIZE // Null terminator
    }
}

/// [2.5.8] FileFsSizeInformation
///
/// [2.5.8]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/e13e068c-e3a7-4dd4-94fd-3892b492e6e7
#[derive(Debug, PartialEq, Clone)]
pub struct FileFsSizeInformation {
    pub total_alloc_units: i64,
    pub available_alloc_units: i64,
    pub sectors_per_alloc_unit: u32,
    pub bytes_per_sector: u32,
}

impl FileFsSizeInformation {
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_i64(self.total_alloc_units);
        dst.write_i64(self.available_alloc_units);
        dst.write_u32(self.sectors_per_alloc_unit);
        dst.write_u32(self.bytes_per_sector);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileFsSizeInformation", in: src, size: 24);
        let total_alloc_units = src.read_i64();
        let available_alloc_units = src.read_i64();
        let sectors_per_alloc_unit = src.read_u32();
        let bytes_per_sector = src.read_u32();

        Ok(Self {
            total_alloc_units,
            available_alloc_units,
            sectors_per_alloc_unit,
            bytes_per_sector,
        })
    }

    pub fn size(&self) -> usize {
        8 // TotalAllocationUnits
        + 8 // AvailableAllocationUnits
        + 4 // SectorsPerAllocationUnit
        + 4 // BytesPerSector
    }
}

/// [2.5.1] FileFsAttributeInformation
///
/// [2.5.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/ebc7e6e5-4650-4e54-b17c-cf60f6fbeeaa
#[derive(Debug, PartialEq, Clone)]
pub struct FileFsAttributeInformation {
    pub file_system_attributes: FileSystemAttributes,
    pub max_component_name_len: u32,
    pub file_system_name: UnframedString,
}

impl FileFsAttributeInformation {
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.file_system_attributes.bits());
        dst.write_u32(self.max_component_name_len);
        dst.write_u32(cast_length!(
            "FileFsAttributeInformation::encode",
            "file_system_name_length",
            self.file_system_name.wire_size(), in: dst)?);
        self.file_system_name.encode_into(dst)?;
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileFsAttributeInformation", in: src, size: 12);
        let file_system_attributes = FileSystemAttributes::from_bits_retain(src.read_u32());
        let max_component_name_len = src.read_u32();
        let file_system_name_length =
            cast_length!("FileFsAttributeInformation", "file_system_name_length", src.read_u32())?;
        ensure_size!(ctx: "FileFsAttributeInformation", in: src, size: file_system_name_length);
        let file_system_name = UnframedString::decode(
            &mut ReadCursor::new(src.read_slice(file_system_name_length)),
            file_system_name_length / 2,
        )?;

        Ok(Self {
            file_system_attributes,
            max_component_name_len,
            file_system_name,
        })
    }

    pub fn size(&self) -> usize {
        4 // FileSystemAttributes
        + 4 // MaximumComponentNameLength
        + 4 // FileSystemNameLength
        + self.file_system_name.wire_size() // FileSystemName
    }
}

/// [2.5.4] FileFsFullSizeInformation
///
/// [2.5.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/63768db7-9012-4209-8cca-00781e7322f5
#[derive(Debug, PartialEq, Clone)]
pub struct FileFsFullSizeInformation {
    pub total_alloc_units: i64,
    pub caller_available_alloc_units: i64,
    pub actual_available_alloc_units: i64,
    pub sectors_per_alloc_unit: u32,
    pub bytes_per_sector: u32,
}

impl FileFsFullSizeInformation {
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_i64(self.total_alloc_units);
        dst.write_i64(self.caller_available_alloc_units);
        dst.write_i64(self.actual_available_alloc_units);
        dst.write_u32(self.sectors_per_alloc_unit);
        dst.write_u32(self.bytes_per_sector);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileFsFullSizeInformation", in: src, size: Self::size());
        let total_alloc_units = src.read_i64();
        let caller_available_alloc_units = src.read_i64();
        let actual_available_alloc_units = src.read_i64();
        let sectors_per_alloc_unit = src.read_u32();
        let bytes_per_sector = src.read_u32();

        Ok(Self {
            total_alloc_units,
            caller_available_alloc_units,
            actual_available_alloc_units,
            sectors_per_alloc_unit,
            bytes_per_sector,
        })
    }

    pub fn size() -> usize {
        8 // TotalAllocationUnits
        + 8 // CallerAvailableAllocationUnits
        + 8 // ActualAvailableAllocationUnits
        + 4 // SectorsPerAllocationUnit
        + 4 // BytesPerSector
    }
}

/// [2.5.10] FileFsDeviceInformation
///
/// [2.5.10]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/616b66d5-b335-4e1c-8f87-b4a55e8d3e4a
#[derive(Debug, PartialEq, Clone)]
pub struct FileFsDeviceInformation {
    pub device_type: u32,
    pub characteristics: Characteristics,
}

impl FileFsDeviceInformation {
    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_u32(self.device_type);
        dst.write_u32(self.characteristics.bits());
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: "FileFsDeviceInformation", in: src, size: Self::size());
        let device_type = src.read_u32();
        let characteristics = Characteristics::from_bits_retain(src.read_u32());

        Ok(Self {
            device_type,
            characteristics,
        })
    }

    pub fn size() -> usize {
        4 // DeviceType
        + 4 // Characteristics
    }
}

bitflags! {
    /// See [2.5.1] FileFsAttributeInformation.
    ///
    /// [2.5.1]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/ebc7e6e5-4650-4e54-b17c-cf60f6fbeeaa
    #[derive(Debug, PartialEq, Clone)]
    pub struct FileSystemAttributes: u32 {
        const FILE_SUPPORTS_USN_JOURNAL = 0x02000000;
        const FILE_SUPPORTS_OPEN_BY_FILE_ID = 0x01000000;
        const FILE_SUPPORTS_EXTENDED_ATTRIBUTES = 0x00800000;
        const FILE_SUPPORTS_HARD_LINKS = 0x00400000;
        const FILE_SUPPORTS_TRANSACTIONS = 0x00200000;
        const FILE_SEQUENTIAL_WRITE_ONCE = 0x00100000;
        const FILE_READ_ONLY_VOLUME = 0x00080000;
        const FILE_NAMED_STREAMS = 0x00040000;
        const FILE_SUPPORTS_ENCRYPTION = 0x00020000;
        const FILE_SUPPORTS_OBJECT_IDS = 0x00010000;
        const FILE_VOLUME_IS_COMPRESSED = 0x00008000;
        const FILE_SUPPORTS_REMOTE_STORAGE = 0x00000100;
        const FILE_SUPPORTS_REPARSE_POINTS = 0x00000080;
        const FILE_SUPPORTS_SPARSE_FILES = 0x00000040;
        const FILE_VOLUME_QUOTAS = 0x00000020;
        const FILE_FILE_COMPRESSION = 0x00000010;
        const FILE_PERSISTENT_ACLS = 0x00000008;
        const FILE_UNICODE_ON_DISK = 0x00000004;
        const FILE_CASE_PRESERVED_NAMES = 0x00000002;
        const FILE_CASE_SENSITIVE_SEARCH = 0x00000001;
        const FILE_SUPPORT_INTEGRITY_STREAMS = 0x04000000;
        const FILE_SUPPORTS_BLOCK_REFCOUNTING = 0x08000000;
        const FILE_SUPPORTS_SPARSE_VDL = 0x10000000;

        const _ = !0;
    }
}

bitflags! {
    /// See [2.5.10] FileFsDeviceInformation.
    ///
    /// [2.5.10]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/616b66d5-b335-4e1c-8f87-b4a55e8d3e4a
    #[derive(Debug, PartialEq, Clone)]
    pub struct Characteristics: u32 {
        const FILE_REMOVABLE_MEDIA = 0x00000001;
        const FILE_READ_ONLY_DEVICE = 0x00000002;
        const FILE_FLOPPY_DISKETTE = 0x00000004;
        const FILE_WRITE_ONCE_MEDIA = 0x00000008;
        const FILE_REMOTE_DEVICE = 0x00000010;
        const FILE_DEVICE_IS_MOUNTED = 0x00000020;
        const FILE_VIRTUAL_VOLUME = 0x00000040;
        const FILE_DEVICE_SECURE_OPEN = 0x00000100;
        const FILE_CHARACTERISTIC_TS_DEVICE = 0x00001000;
        const FILE_CHARACTERISTIC_WEBDAV_DEVICE = 0x00002000;
        const FILE_DEVICE_ALLOW_APPCONTAINER_TRAVERSAL = 0x00020000;
        const FILE_PORTABLE_DEVICE = 0x0004000;

        const _ = !0;
    }
}

/// [2.2.3.4.6] Client Drive Query Volume Information Response (DR_DRIVE_QUERY_VOLUME_INFORMATION_RSP)
///
/// [2.2.3.4.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/fbdc7db8-a268-4420-8b5e-ce689ad1d4ac
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveQueryVolumeInformationResponse {
    pub device_io_reply: DeviceIoResponse,
    pub buffer: Option<FileSystemInformationClass>,
}

impl ClientDriveQueryVolumeInformationResponse {
    const NAME: &'static str = "DR_DRIVE_QUERY_VOLUME_INFORMATION_RSP";

    pub fn new(
        device_io_request: DeviceIoRequest,
        io_status: NtStatus,
        buffer: Option<FileSystemInformationClass>,
    ) -> Self {
        Self {
            device_io_reply: DeviceIoResponse::new(device_io_request, io_status),
            buffer,
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(cast_length!(
            "ClientDriveQueryVolumeInformationResponse",
            "length",
            self.buffer.as_ref().map_or(0, |buf| buf.size()), in: dst)?);
        if let Some(buffer) = &self.buffer {
            buffer.encode(dst)?;
        }

        Ok(())
    }

    /// Decodes the response body. `fs_info_class_lvl` is not carried on the wire (per
    /// MS-RDPEFS 2.2.3.4.6): the receiver must already know it from the
    /// [`ServerDriveQueryVolumeInformationRequest`] this completes, so it is supplied by the caller.
    pub fn decode_for_class(
        fs_info_class_lvl: FileSystemInformationClassLevel,
        device_io_reply: DeviceIoResponse,
        src: &mut ReadCursor<'_>,
    ) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "length", src.read_u32())?;
        let buffer = if length == 0 {
            None
        } else {
            ensure_size!(ctx: Self::NAME, in: src, size: length);
            Some(FileSystemInformationClass::decode(fs_info_class_lvl, length, src)?)
        };

        Ok(Self {
            device_io_reply,
            buffer,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
        + if let Some(buffer) = &self.buffer {
            buffer.size() // Buffer
        } else {
            0
        }
    }
}

/// [2.2.1.4.3] Device Read Request (DR_READ_REQ)
///
/// [2.2.1.4.3]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/3192516d-36a6-47c5-987a-55c214aa0441
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceReadRequest {
    pub device_io_request: DeviceIoRequest,
    pub length: u32,
    pub offset: u64,
}

impl DeviceReadRequest {
    const FIXED_PART_SIZE: usize = 4 /* Length */ + 8 /* Offset */ + 20 /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let length = src.read_u32();
        let offset = src.read_u64();
        // Padding (20 bytes):  An array of 20 bytes. Reserved. This field can be set to any value and MUST be ignored.
        read_padding!(src, 20);

        Ok(Self {
            device_io_request: dev_io_req,
            length,
            offset,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "DeviceReadRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.length);
        dst.write_u64(self.offset);
        write_padding!(dst, 20); // Padding
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE
    }
}

/// [2.2.1.5.3] Device Read Response (DR_READ_RSP)
///
/// [2.2.1.5.3]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/d35d3f91-fc5b-492b-80be-47f483ad1dc9
pub struct DeviceReadResponse {
    pub device_io_reply: DeviceIoResponse,
    pub read_data: Vec<u8>,
}

impl DeviceReadResponse {
    const NAME: &'static str = "DR_READ_RSP";

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(cast_length!("DeviceReadResponse", "length", self.read_data.len(), in: dst)?);
        dst.write_slice(&self.read_data);
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "length", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: length);
        let read_data = src.read_slice(length).to_vec();

        Ok(Self {
            device_io_reply,
            read_data,
        })
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
        + self.read_data.len() // ReadData
    }
}

impl Debug for DeviceReadResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceReadResponse")
            .field("device_io_reply", &self.device_io_reply)
            .field("read_data", &format!("Vec<u8> of length {}", self.read_data.len()))
            .finish()
    }
}

/// [2.2.1.4.4] Device Write Request (DR_WRITE_REQ)
///
/// [2.2.1.4.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2e25f0aa-a4ce-4ff3-ad62-ab6098280a3a
#[derive(PartialEq, Clone)]
pub struct DeviceWriteRequest {
    pub device_io_request: DeviceIoRequest,
    pub offset: u64,
    pub write_data: Vec<u8>,
}

impl DeviceWriteRequest {
    const FIXED_PART_SIZE: usize = 4 /* Length */ + 8 /* Offset */ + 20 /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let length = cast_length!("DeviceWriteRequest", "length", src.read_u32(), in: src)?;
        let offset = src.read_u64();
        // Padding (20 bytes):  An array of 20 bytes. Reserved. This field can be set to any value and MUST be ignored.
        read_padding!(src, 20);

        ensure_size!(in: src, size: length);
        let write_data = src.read_slice(length).to_vec();

        Ok(Self {
            device_io_request: dev_io_req,
            offset,
            write_data,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "DeviceWriteRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(cast_length!("DeviceWriteRequest", "length", self.write_data.len())?);
        dst.write_u64(self.offset);
        write_padding!(dst, 20); // Padding
        dst.write_slice(&self.write_data);
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE + self.write_data.len()
    }
}

impl Debug for DeviceWriteRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceWriteRequest")
            .field("device_io_request", &self.device_io_request)
            .field("offset", &self.offset)
            .field("write_data", &format!("Vec<u8> of length {}", self.write_data.len()))
            .finish()
    }
}

/// [2.2.1.5.4] Device Write Response (DR_WRITE_RSP)
///
/// [2.2.1.5.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/58160a47-2379-4c4a-a99d-24a1a666c02a
#[derive(Debug, PartialEq, Clone)]
pub struct DeviceWriteResponse {
    pub device_io_reply: DeviceIoResponse,
    pub length: u32,
}

impl DeviceWriteResponse {
    const NAME: &'static str = "DR_WRITE_RSP";

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(self.length);
        write_padding!(dst, 1); // Padding
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 5);
        let length = src.read_u32();
        read_padding!(src, 1); // Padding

        Ok(Self {
            device_io_reply,
            length,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
        + 1 // Padding
    }
}

/// [2.2.3.3.9] Server Drive Set Information Request (DR_DRIVE_SET_INFORMATION_REQ)
///
/// [2.2.3.3.9]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/b5d3104b-0e42-4cf8-9059-e9fe86615e5c
#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveSetInformationRequest {
    pub device_io_request: DeviceIoRequest,
    pub set_buffer: FileInformationClass,
}

impl ServerDriveSetInformationRequest {
    const FIXED_PART_SIZE: usize = 4 /* FileInformationClass */ + 4 /* Length */ + 24 /* Padding */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Self::decode_class(dev_io_req, src)?.supported_or_invalid(
            "ServerDriveSetInformationRequest::decode",
            "file_information_class_level",
        )
    }

    fn decode_class(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<ClassDecode<Self>> {
        ensure_fixed_part_size!(in: src);
        let file_information_class_level = FileInformationClassLevel::from(src.read_u32());
        let length_field = src.read_u32();
        let length = cast_length!("ServerDriveSetInformationRequest", "length", length_field, in: src)?;

        read_padding!(src, 24); // Padding

        // This field MUST contain one of the following values.
        if !matches!(
            file_information_class_level,
            FileInformationClassLevel::FILE_BASIC_INFORMATION
                | FileInformationClassLevel::FILE_END_OF_FILE_INFORMATION
                | FileInformationClassLevel::FILE_DISPOSITION_INFORMATION
                | FileInformationClassLevel::FILE_RENAME_INFORMATION
                | FileInformationClassLevel::FILE_ALLOCATION_INFORMATION
        ) {
            ensure_size!(in: src, size: length);
            read_padding!(src, length); // SetBuffer
            return Ok(ClassDecode::Unsupported {
                device_io_request: dev_io_req,
                length: length_field,
            });
        }

        let set_buffer = FileInformationClass::decode(file_information_class_level, length, src)?;

        Ok(ClassDecode::Supported(Self {
            device_io_request: dev_io_req,
            set_buffer,
        }))
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        // Only the five classes decode() (and this crate's own FileInformationClass::encode)
        // support are valid on the wire for a Set Information request; see both above.
        let file_information_class_level = match &self.set_buffer {
            FileInformationClass::Basic(_) => FileInformationClassLevel::FILE_BASIC_INFORMATION,
            FileInformationClass::EndOfFile(_) => FileInformationClassLevel::FILE_END_OF_FILE_INFORMATION,
            FileInformationClass::Disposition(_) => FileInformationClassLevel::FILE_DISPOSITION_INFORMATION,
            FileInformationClass::Rename(_) => FileInformationClassLevel::FILE_RENAME_INFORMATION,
            FileInformationClass::Allocation(_) => FileInformationClassLevel::FILE_ALLOCATION_INFORMATION,
            _ => {
                return Err(unsupported_value_err!(
                    "ServerDriveSetInformationRequest::encode",
                    "FileInformationClass",
                    self.set_buffer.to_string()
                ));
            }
        };

        ensure_size!(ctx: "ServerDriveSetInformationRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(file_information_class_level.into());
        dst.write_u32(cast_length!(
            "ServerDriveSetInformationRequest",
            "length",
            self.set_buffer.size()
        )?);
        write_padding!(dst, 24); // Padding
        self.set_buffer.encode(dst)
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE + self.set_buffer.size()
    }
}

/// 2.4.13 FileEndOfFileInformation
///
/// [2.4.13]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/75241cca-3167-472f-8058-a52d77c6bb17
#[derive(Debug, PartialEq, Clone)]
pub struct FileEndOfFileInformation {
    pub end_of_file: i64,
}

impl FileEndOfFileInformation {
    const FIXED_PART_SIZE: usize = 8; // EndOfFile

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let end_of_file = src.read_i64();
        Ok(Self { end_of_file })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_i64(self.end_of_file);
        Ok(())
    }

    fn size() -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// [2.4.11] FileDispositionInformation
///
/// [2.4.11]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/12c3dd1c-14f6-4229-9d29-75fb2cb392f6
#[derive(Debug, PartialEq, Clone)]
pub struct FileDispositionInformation {
    pub delete_pending: u8,
}

impl FileDispositionInformation {
    const FIXED_PART_SIZE: usize = 1; // DeletePending

    fn decode(src: &mut ReadCursor<'_>, length: usize) -> DecodeResult<Self> {
        // https://github.com/FreeRDP/FreeRDP/blob/dfa231c0a55b005af775b833f92f6bcd30363d77/channels/drive/client/drive_file.c#L684-L692
        let delete_pending = if length != 0 {
            ensure_fixed_part_size!(in: src);
            src.read_u8()
        } else {
            1
        };
        Ok(Self { delete_pending })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_u8(self.delete_pending);
        Ok(())
    }

    fn size() -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// [2.4.37] FileRenameInformation
///
/// [2.4.37]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/1d2673a8-8fb9-4868-920a-775ccaa30cf8
#[derive(Debug, PartialEq, Clone)]
pub struct FileRenameInformation {
    pub replace_if_exists: Boolean,
    /// `file_name` is the relative path to the new location of the file
    pub file_name: String,
}

impl FileRenameInformation {
    const FIXED_PART_SIZE: usize = 1 /* ReplaceIfExists */ + 1 /* RootDirectory */ + 4 /* FileNameLength */;

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let replace_if_exists = Boolean::from(src.read_u8());
        let _ = src.read_u8(); // RootDirectory
        let file_name_length = cast_length!("FileRenameInformation", "file_name_length", src.read_u32(), in: src)?;

        ensure_size!(in: src, size: file_name_length);
        let file_name = decode_string(src.read_slice(file_name_length), CharacterSet::Unicode, true)?;

        Ok(Self {
            replace_if_exists,
            file_name,
        })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(self.replace_if_exists.into());
        dst.write_u8(0); // RootDirectory: MS-RDPEFS 2.2.3.3.9.1 requires zero for network operations.
        dst.write_u32(cast_length!(
            "FileRenameInformation",
            "file_name_length",
            encoded_str_len(&self.file_name, CharacterSet::Unicode, true)
        )?);
        write_string_to_cursor(dst, &self.file_name, CharacterSet::Unicode, true)
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + encoded_str_len(&self.file_name, CharacterSet::Unicode, true)
    }
}

/// [2.4.4] FileAllocationInformation
///
/// [2.4.4]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/0201c69b-50db-412d-bab3-dd97aeede13b
#[derive(Debug, PartialEq, Clone)]
pub struct FileAllocationInformation {
    pub allocation_size: i64,
}

impl FileAllocationInformation {
    const FIXED_PART_SIZE: usize = 8; // AllocationSize

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        let allocation_size = src.read_i64();
        Ok(Self { allocation_size })
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::size());
        dst.write_i64(self.allocation_size);
        Ok(())
    }

    fn size() -> usize {
        Self::FIXED_PART_SIZE
    }
}

/// [2.2.3.4.9] Client Drive Set Information Response (DR_DRIVE_SET_INFORMATION_RSP)
///
/// [2.2.3.4.9]: https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/16b893d5-5d8b-49d1-8dcb-ee21e7612970
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveSetInformationResponse {
    pub(crate) device_io_reply: DeviceIoResponse,
    /// This field MUST be equal to the Length field in the Server Drive Set Information Request (section 2.2.3.3.9).
    pub(crate) length: u32,
}

impl ClientDriveSetInformationResponse {
    const NAME: &'static str = "DR_DRIVE_SET_INFORMATION_RSP";

    /// Returns the device and completion identifiers and the operation status.
    pub fn device_io_reply(&self) -> &DeviceIoResponse {
        &self.device_io_reply
    }

    /// Returns the length acknowledged by the client.
    pub fn length(&self) -> u32 {
        self.length
    }

    pub fn new(req: &ServerDriveSetInformationRequest, io_status: NtStatus) -> EncodeResult<Self> {
        Ok(Self {
            device_io_reply: DeviceIoResponse::new(req.device_io_request.clone(), io_status),
            length: cast_length!("ClientDriveSetInformationResponse", "length", req.set_buffer.size())?,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(self.length);
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = src.read_u32();

        Ok(Self {
            device_io_reply,
            length,
        })
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
    }
}

/// [2.2.3.4.11] Client Drive NotifyChange Directory Response (DR_DRIVE_NOTIFY_CHANGE_DIRECTORY_RSP)
///
/// [2.2.3.4.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/099ae8f2-f761-496e-a407-5e2dbe3b80cb
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveNotifyChangeDirectoryResponse {
    pub device_io_reply: DeviceIoResponse,
    pub buffer: Vec<u8>,
}

impl ClientDriveNotifyChangeDirectoryResponse {
    const NAME: &'static str = "DR_DRIVE_NOTIFY_CHANGE_DIRECTORY_RSP";

    pub fn new(device_io_request: DeviceIoRequest, io_status: NtStatus, buffer: Vec<u8>) -> Self {
        Self {
            device_io_reply: DeviceIoResponse::new(device_io_request, io_status),
            buffer,
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        dst.write_u32(cast_length!(
            "ClientDriveNotifyChangeDirectoryResponse",
            "length",
            self.buffer.len()
        )?);
        dst.write_slice(&self.buffer);
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 4);
        let length = cast_length!(Self::NAME, "length", src.read_u32())?;
        ensure_size!(ctx: Self::NAME, in: src, size: length);
        let buffer = src.read_slice(length).to_vec();

        Ok(Self {
            device_io_reply,
            buffer,
        })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 4 // Length
        + self.buffer.len() // Buffer
    }
}

/// 2.2.3.3.12 Server Drive Lock Control Request (DR_DRIVE_LOCK_REQ)
///
/// [2.2.3.3.12]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/a96fe85c-620c-40ce-8858-a6bc38609b0a
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum LockOperation {
    /// RDP_LOWIO_OP_SHAREDLOCK
    Shared,
    /// RDP_LOWIO_OP_EXCLUSIVELOCK
    Exclusive,
    /// RDP_LOWIO_OP_UNLOCK
    Unlock,
    /// RDP_LOWIO_OP_UNLOCK_MULTIPLE
    UnlockMultiple,
}

impl TryFrom<u32> for LockOperation {
    type Error = DecodeError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0x0000_0002 => Ok(Self::Shared),
            0x0000_0003 => Ok(Self::Exclusive),
            0x0000_0004 => Ok(Self::Unlock),
            0x0000_0005 => Ok(Self::UnlockMultiple),
            _ => Err(invalid_field_err!(
                "LockOperation::try_from",
                "value",
                "invalid lock operation"
            )),
        }
    }
}

/// [2.2.1.6] RDP_LOCK_INFO
///
/// [2.2.1.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/2e02e6c5-2c00-4a25-aea6-5f5f5d8a8912
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct RdpLockInfo {
    pub length: u64,
    pub offset: u64,
}

#[derive(Debug, PartialEq, Clone)]
pub struct ServerDriveLockControlRequest {
    pub device_io_request: DeviceIoRequest,
    pub operation: LockOperation,
    pub wait: bool,
    pub locks: Vec<RdpLockInfo>,
}

impl ServerDriveLockControlRequest {
    const FIXED_PART_SIZE: usize = 4 /* Operation */
        + 4 /* Flags */
        + 4 /* NumLocks */
        + 20 /* Padding2 */;
    const LOCK_INFO_SIZE: usize = 8 /* Length */ + 8 /* Offset */;

    pub fn decode(dev_io_req: DeviceIoRequest, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::FIXED_PART_SIZE);
        let operation = LockOperation::try_from(src.read_u32())?;
        let wait = src.read_u32() & 1 != 0;
        let locks_count: usize = cast_length!("ServerDriveLockControlRequest", "num_locks", src.read_u32())?;
        // Padding2 (20 bytes): This field is unused and MUST be ignored.
        read_padding!(src, 20);
        let locks_size = locks_count.checked_mul(Self::LOCK_INFO_SIZE).ok_or_else(|| {
            invalid_field_err!("ServerDriveLockControlRequest::decode", "num_locks", "too many locks")
        })?;
        ensure_size!(in: src, size: locks_size);

        let mut locks = Vec::with_capacity(locks_count);
        for _ in 0..locks_count {
            locks.push(RdpLockInfo {
                length: src.read_u64(),
                offset: src.read_u64(),
            });
        }

        Ok(Self {
            device_io_request: dev_io_req,
            operation,
            wait,
            locks,
        })
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: "ServerDriveLockControlRequest", in: dst, size: self.size());
        self.device_io_request.encode(dst)?;
        dst.write_u32(self.operation.into());
        dst.write_u32(u32::from(self.wait)); // Flags: bit 0 is the only defined flag (wait)
        dst.write_u32(cast_length!(
            "ServerDriveLockControlRequest",
            "num_locks",
            self.locks.len()
        )?);
        write_padding!(dst, 20); // Padding2
        for lock in &self.locks {
            dst.write_u64(lock.length);
            dst.write_u64(lock.offset);
        }
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.device_io_request.size() + Self::FIXED_PART_SIZE + self.locks.len() * Self::LOCK_INFO_SIZE
    }
}

impl From<LockOperation> for u32 {
    fn from(operation: LockOperation) -> Self {
        match operation {
            LockOperation::Shared => 0x0000_0002,
            LockOperation::Exclusive => 0x0000_0003,
            LockOperation::Unlock => 0x0000_0004,
            LockOperation::UnlockMultiple => 0x0000_0005,
        }
    }
}

/// [2.2.3.4.12] Client Drive Lock Control Response (DR_DRIVE_LOCK_RSP)
///
/// [2.2.3.4.12]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/f79e76cc-bb96-4e94-a677-1971edf97057
#[derive(Debug, PartialEq, Clone)]
pub struct ClientDriveLockControlResponse {
    pub device_io_reply: DeviceIoResponse,
}

impl ClientDriveLockControlResponse {
    const NAME: &'static str = "DR_DRIVE_LOCK_RSP";

    pub fn new(device_io_request: DeviceIoRequest, io_status: NtStatus) -> Self {
        Self {
            device_io_reply: DeviceIoResponse::new(device_io_request, io_status),
        }
    }

    pub fn name(&self) -> &'static str {
        Self::NAME
    }

    pub fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.device_io_reply.encode(dst)?;
        write_padding!(dst, 5);
        Ok(())
    }

    pub fn decode(device_io_reply: DeviceIoResponse, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: 5);
        read_padding!(src, 5);

        Ok(Self { device_io_reply })
    }

    pub fn size(&self) -> usize {
        self.device_io_reply.size() // DeviceIoResponse
        + 5 // Padding
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_capabilities_advertise_minor_version_13() {
        let reply = VersionAndIdPdu::new_client_announce_reply(VersionAndIdPdu {
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR_12,
            client_id: 42,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        })
        .expect("valid server announce request");
        assert_eq!(reply.version_minor, VERSION_MINOR_13);

        let CapabilityData::General(general) = CapabilityMessage::new_general(0).capability_data else {
            panic!("new general capability must contain general data");
        };
        assert_eq!(general.protocol_minor_version, VERSION_MINOR_13);
        assert_eq!(general.io_code_1, IoCode1::REQUIRED);
        // Without ENABLE_ASYNCIO, MS-RDPEFS requires the server to serialize
        // reads and writes for each redirected file.
        assert!(general.extra_flags_1.is_empty());
    }

    #[test]
    fn client_announce_reply_uses_a_generated_id_for_legacy_servers() {
        let server_announce = VersionAndIdPdu {
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR_RDP51,
            client_id: 42,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        };

        let reply = VersionAndIdPdu::new_client_announce_reply_with_legacy_client_id(server_announce, 7)
            .expect("valid server announce");

        assert_eq!(reply.client_id, 7);
        assert_eq!(reply.version_minor, VERSION_MINOR_13);
    }

    #[test]
    fn general_capability_version_one_decodes_without_special_device_count() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(u16::from(CapabilityType::General)).to_le_bytes());
        payload.extend_from_slice(&40u16.to_le_bytes()); // CapabilityHeader + v1 GeneralCapabilitySet
        payload.extend_from_slice(&GENERAL_CAPABILITY_VERSION_01.to_le_bytes());
        payload.resize(40, 0);
        let mut cursor = ReadCursor::new(&payload);

        let capability = CapabilityMessage::decode(&mut cursor).expect("valid version one general capability");

        assert!(cursor.is_empty());
        let CapabilityData::General(general) = capability.capability_data else {
            panic!("decoded capability must be general");
        };
        assert_eq!(general.special_type_device_cap, 0);

        let mut encoded = vec![0; capability.size()];
        capability
            .encode(&mut WriteCursor::new(&mut encoded))
            .expect("encode version one general capability");
        assert_eq!(encoded, payload);
    }

    #[test]
    fn general_capability_rejects_a_length_for_the_wrong_version() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(u16::from(CapabilityType::General)).to_le_bytes());
        payload.extend_from_slice(&44u16.to_le_bytes()); // v2 length with a v1 header
        payload.extend_from_slice(&GENERAL_CAPABILITY_VERSION_01.to_le_bytes());
        payload.resize(40, 0);

        assert!(CapabilityMessage::decode(&mut ReadCursor::new(&payload)).is_err());
    }

    #[test]
    fn continuation_directory_queries_ignore_the_path_contents() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::DirectoryControl,
            minor_function: MinorFunction::from(0),
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32::from(FileInformationClassLevel::FILE_NAMES_INFORMATION).to_le_bytes());
        payload.push(0); // InitialQuery
        payload.extend_from_slice(&1u32.to_le_bytes()); // ignored PathLength
        payload.extend_from_slice(&[0; 23]); // Padding
        payload.push(0xFF); // invalid UTF-16 and not null-terminated, but ignored

        let decoded = ServerDriveQueryDirectoryRequest::decode(request, &mut ReadCursor::new(&payload))
            .expect("continuation query with an ignored path");

        assert_eq!(decoded.initial_query, 0);
        assert!(decoded.path.is_empty());
    }

    #[test]
    fn volume_information_label_uses_the_rdpdr_layout() {
        let volume = FileFsVolumeInformation {
            volume_creation_time: 0,
            volume_serial_number: 0,
            supports_objects: Boolean::from(0),
            volume_label: "C".into(),
        };
        let attributes = FileFsAttributeInformation {
            file_system_attributes: FileSystemAttributes::empty(),
            max_component_name_len: 255,
            file_system_name: "NTFS".into(),
        };

        let mut volume_bytes = vec![0; volume.size()];
        volume
            .encode(&mut WriteCursor::new(&mut volume_bytes))
            .expect("encode volume information");
        assert_eq!(
            u32::from_le_bytes(volume_bytes[12..16].try_into().expect("volume label length")),
            4
        );
        assert_eq!(&volume_bytes[17..], &[b'C', 0, 0, 0]);

        let mut attribute_bytes = vec![0; attributes.size()];
        attributes
            .encode(&mut WriteCursor::new(&mut attribute_bytes))
            .expect("encode attribute information");
        assert_eq!(
            u32::from_le_bytes(attribute_bytes[8..12].try_into().expect("file-system name length")),
            8
        );
        assert_eq!(attribute_bytes.len(), 20);
    }

    #[test]
    fn query_volume_response_preserves_named_stream_attributes() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::QueryVolumeInformation,
            minor_function: MinorFunction::from(0),
        };
        let response = ClientDriveQueryVolumeInformationResponse::new(
            request,
            NtStatus::SUCCESS,
            Some(
                FileFsAttributeInformation {
                    file_system_attributes: FileSystemAttributes::FILE_NAMED_STREAMS,
                    max_component_name_len: 255,
                    file_system_name: "NTFS".into(),
                }
                .into(),
            ),
        );
        let mut bytes = vec![0; response.size()];

        response
            .encode(&mut WriteCursor::new(&mut bytes))
            .expect("encode volume information response");

        assert_eq!(bytes.len(), 36);
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().expect("buffer length")), 20);
        assert_eq!(
            u32::from_le_bytes(bytes[16..20].try_into().expect("file-system attributes")),
            FileSystemAttributes::FILE_NAMED_STREAMS.bits()
        );
        assert_eq!(&bytes[28..], &[b'N', 0, b'T', 0, b'F', 0, b'S', 0]);
    }

    #[test]
    fn directory_notification_response_omits_optional_trailing_padding() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::DirectoryControl,
            minor_function: MinorFunction::from(2),
        };
        let response = ClientDriveNotifyChangeDirectoryResponse::new(
            request,
            NtStatus::SUCCESS,
            vec![
                0, 0, 0, 0, // NextEntryOffset
                1, 0, 0, 0, // Action
                2, 0, 0, 0, // FileNameLength
                b'a', 0, // FileName
            ],
        );
        let mut bytes = vec![0; response.size()];
        response
            .encode(&mut WriteCursor::new(&mut bytes))
            .expect("encode directory notification response");

        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().expect("buffer length")), 14);
        assert_eq!(&bytes[16..30], &[0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, b'a', 0]);
        assert_eq!(bytes.len(), 30);
    }

    #[test]
    fn lock_control_request_decodes_all_ranges() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x0000_0003u32.to_le_bytes()); // Operation: exclusive
        payload.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // Wait
        payload.extend_from_slice(&2u32.to_le_bytes()); // NumLocks
        payload.extend_from_slice(&[0; 20]); // Padding2
        payload.extend_from_slice(&0x20u64.to_le_bytes()); // First length
        payload.extend_from_slice(&0x40u64.to_le_bytes()); // First offset
        payload.extend_from_slice(&0x80u64.to_le_bytes()); // Second length
        payload.extend_from_slice(&0x100u64.to_le_bytes()); // Second offset
        let mut cursor = ReadCursor::new(&payload);
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::LockControl,
            minor_function: MinorFunction::from(0),
        };

        let decoded = ServerDriveLockControlRequest::decode(request, &mut cursor).expect("valid lock request");

        assert_eq!(decoded.operation, LockOperation::Exclusive);
        assert!(decoded.wait);
        assert_eq!(
            decoded.locks,
            [
                RdpLockInfo {
                    length: 0x20,
                    offset: 0x40,
                },
                RdpLockInfo {
                    length: 0x80,
                    offset: 0x100,
                },
            ]
        );
    }

    #[test]
    fn security_requests_decode_and_responses_preserve_lengths() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::QuerySecurity,
            minor_function: MinorFunction::from(0),
        };
        let mut query_payload = Vec::new();
        query_payload.extend_from_slice(&SecurityInformation::OWNER.bits().to_le_bytes());

        let query = ServerDriveIoRequest::decode(request.clone(), &mut ReadCursor::new(&query_payload))
            .expect("valid query security request");
        let ServerDriveIoRequest::ServerDriveQuerySecurityRequest(query) = query else {
            panic!("decoded request must be query security");
        };
        assert_eq!(query.security_information, SecurityInformation::OWNER);

        let descriptor = vec![1, 2, 3, 4];
        let mut set_payload = Vec::new();
        set_payload.extend_from_slice(&SecurityInformation::DACL.bits().to_le_bytes());
        set_payload.extend_from_slice(&4u32.to_le_bytes()); // Length
        set_payload.extend_from_slice(&[0; 24]); // Padding
        set_payload.extend_from_slice(&descriptor);
        let set_request = DeviceIoRequest {
            major_function: MajorFunction::SetSecurity,
            ..request
        };
        let set = ServerDriveIoRequest::decode(set_request, &mut ReadCursor::new(&set_payload))
            .expect("valid set security request");
        let ServerDriveIoRequest::ServerDriveSetSecurityRequest(set) = set else {
            panic!("decoded request must be set security");
        };
        assert_eq!(set.security_descriptor, descriptor);

        let query_response = ClientDriveQuerySecurityResponse {
            device_io_response: DeviceIoResponse::new(query.device_io_request, NtStatus::SUCCESS),
            security_descriptor: Some(descriptor.clone()),
        };
        let mut query_bytes = vec![0; query_response.size()];
        query_response
            .encode(&mut WriteCursor::new(&mut query_bytes))
            .expect("encode query security response");
        assert_eq!(
            u32::from_le_bytes(query_bytes[12..16].try_into().expect("response length")),
            4
        );
        assert_eq!(&query_bytes[16..], descriptor.as_slice());

        let set_response =
            ClientDriveSetSecurityResponse::new(&set, NtStatus::SUCCESS).expect("construct set security response");
        let mut set_bytes = vec![0; set_response.size()];
        set_response
            .encode(&mut WriteCursor::new(&mut set_bytes))
            .expect("encode set security response");
        assert_eq!(
            u32::from_le_bytes(set_bytes[12..16].try_into().expect("response length")),
            4
        );
    }

    #[test]
    fn lock_control_request_rejects_unknown_operation() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // Operation
        payload.extend_from_slice(&0u32.to_le_bytes()); // Flags
        payload.extend_from_slice(&0u32.to_le_bytes()); // NumLocks
        payload.extend_from_slice(&[0; 20]); // Padding2
        let mut cursor = ReadCursor::new(&payload);
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::LockControl,
            minor_function: MinorFunction::from(0),
        };

        assert!(ServerDriveLockControlRequest::decode(request, &mut cursor).is_err());
    }

    #[test]
    fn device_control_request_retains_declared_input_buffer() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&64u32.to_le_bytes()); // OutputBufferLength
        payload.extend_from_slice(&3u32.to_le_bytes()); // InputBufferLength
        payload.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes()); // IoControlCode
        payload.extend_from_slice(&[0; 20]); // Padding
        payload.extend_from_slice(&[1, 2, 3]); // InputBuffer
        let mut cursor = ReadCursor::new(&payload);
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::DeviceControl,
            minor_function: MinorFunction::from(0),
        };

        let decoded = DeviceControlRequest::<AnyIoCtlCode>::decode_with_input_buffer(request, &mut cursor)
            .expect("valid control request");

        assert_eq!(decoded.request.output_buffer_length, 64);
        assert_eq!(decoded.input_buffer, [1, 2, 3]);
    }

    #[test]
    fn device_control_request_decode_leaves_the_input_buffer_for_the_caller() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&64u32.to_le_bytes()); // OutputBufferLength
        payload.extend_from_slice(&3u32.to_le_bytes()); // InputBufferLength
        payload.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes()); // IoControlCode
        payload.extend_from_slice(&[0; 20]); // Padding
        payload.extend_from_slice(&[1, 2, 3]); // InputBuffer
        let mut cursor = ReadCursor::new(&payload);
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::DeviceControl,
            minor_function: MinorFunction::from(0),
        };

        let decoded =
            DeviceControlRequest::<AnyIoCtlCode>::decode(request, &mut cursor).expect("valid control request");

        assert_eq!(decoded.input_buffer_length, 3);
        assert_eq!(cursor.read_slice(3), [1, 2, 3]);
    }

    #[test]
    fn device_control_request_keeps_its_public_struct_literal_shape() {
        let request = DeviceControlRequest {
            header: DeviceIoRequest {
                device_id: 1,
                file_id: 2,
                completion_id: 3,
                major_function: MajorFunction::DeviceControl,
                minor_function: MinorFunction::from(0),
            },
            output_buffer_length: 64,
            input_buffer_length: 0,
            io_control_code: AnyIoCtlCode(0),
        };

        assert_eq!(request.output_buffer_length, 64);
    }

    #[test]
    fn flush_buffers_request_decodes_without_an_operation_payload() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::FlushBuffers,
            minor_function: MinorFunction::from(0),
        };

        let decoded =
            ServerDriveIoRequest::decode(request.clone(), &mut ReadCursor::new(&[])).expect("valid flush request");

        assert_eq!(
            decoded,
            ServerDriveIoRequest::DeviceFlushBuffersRequest(DeviceFlushBuffersRequest {
                device_io_request: request,
            })
        );
    }

    #[test]
    fn set_volume_information_request_validates_the_label_buffer_length() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::SetVolumeInformation,
            minor_function: MinorFunction::from(0),
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&2u32.to_le_bytes()); // FsInformationClass
        payload.extend_from_slice(&8u32.to_le_bytes()); // Length
        payload.extend_from_slice(&[0; 24]); // Padding
        payload.extend_from_slice(&4u32.to_le_bytes()); // VolumeLabelLength
        payload.extend_from_slice(&[b'C', 0, b'D', 0]); // VolumeLabel

        let decoded = ServerDriveSetVolumeInformationRequest::decode(request.clone(), &mut ReadCursor::new(&payload))
            .expect("valid set-volume request");

        assert_eq!(decoded.device_io_request, request);
        // oracle: reference std::char::decode_utf16
        assert_eq!(decoded.volume_label.to_native().unwrap(), "CD");

        payload[4..8].copy_from_slice(&4u32.to_le_bytes()); // Length
        assert!(ServerDriveSetVolumeInformationRequest::decode(request, &mut ReadCursor::new(&payload)).is_err());
    }

    #[test]
    fn volume_updates_remain_outside_drive_dispatch() {
        let request = DeviceIoRequest {
            device_id: 1,
            file_id: 2,
            completion_id: 3,
            major_function: MajorFunction::SetVolumeInformation,
            minor_function: MinorFunction::from(0),
        };

        assert!(ServerDriveIoRequest::decode(request, &mut ReadCursor::new(&[])).is_err());
    }

    #[test]
    fn file_stream_information_query_response_preserves_the_native_buffer() {
        let mut stream_information = Vec::new();
        stream_information.extend_from_slice(&0u32.to_le_bytes()); // NextEntryOffset
        stream_information.extend_from_slice(&14u32.to_le_bytes()); // StreamNameLength
        stream_information.extend_from_slice(&5i64.to_le_bytes()); // StreamSize
        stream_information.extend_from_slice(&4_096i64.to_le_bytes()); // StreamAllocationSize
        for code_unit in "::$DATA".encode_utf16() {
            stream_information.extend_from_slice(&code_unit.to_le_bytes());
        }
        let response = ClientDriveQueryInformationResponse {
            device_io_response: DeviceIoResponse::new(
                DeviceIoRequest {
                    device_id: 1,
                    file_id: 2,
                    completion_id: 3,
                    major_function: MajorFunction::QueryInformation,
                    minor_function: MinorFunction::from(0),
                },
                NtStatus::SUCCESS,
            ),
            buffer: Some(FileStreamInformation::from_buffer(stream_information.clone()).into()),
        };
        let mut encoded = vec![0; response.size()];

        response
            .encode(&mut WriteCursor::new(&mut encoded))
            .expect("encode stream information response");

        assert_eq!(
            u32::from_le_bytes(encoded[12..16].try_into().expect("response length")),
            u32::try_from(stream_information.len()).expect("test buffer fits in u32")
        );
        assert_eq!(&encoded[16..], stream_information.as_slice());
    }
}
