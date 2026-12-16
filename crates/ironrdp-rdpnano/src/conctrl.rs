//! Connection control (`CONCTRL`) PDUs that set up the AVD side transport.
//!
//! The Windows App client always loads the `CONCTRL` static virtual channel.
//! Once the channel opens it advertises its capabilities, and the session host confirms them before any other PDU
//! type is accepted.
//! Over the channel the session host can then send the Initiate Multitransport Request that starts the side transport
//! and, once the MS-RDPEMT tunnel is up, the request that moves virtual channels to it; the client answers the latter
//! with a channel transfer response.
//! The side transport signaling PDUs (types 21 and 22) are in [`crate::signaling`].
//! The session host's side (its capabilities, type 24, and its choice between type 29 and the Soft-Sync Request) is
//! described under "Host side" in [`PROTOCOL.md`], which holds the evidence.
//!
//! Every PDU starts with a 16-bit type and a 16-bit field the client writes as 0.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#connection-control-channel

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_fixed_part_size,
    ensure_size, invalid_field_err,
};

/// PDU type of [`CapsAdvertisePdu`], sent by the client.
pub const PDU_TYPE_CAPS_ADVERTISE: u16 = 1;

/// PDU type of [`CapsConfirmPdu`], sent by the session host.
pub const PDU_TYPE_CAPS_CONFIRM: u16 = 2;

/// PDU type of [`MultitransportInitiatePdu`].
pub const PDU_TYPE_MULTITRANSPORT_INITIATE_REQUEST: u16 = 23;

/// PDU type of [`ChannelTransferRequestPdu`].
pub const PDU_TYPE_CHANNEL_TRANSFER_REQUEST: u16 = 29;

/// PDU type of [`ChannelTransferResponsePdu`].
pub const PDU_TYPE_CHANNEL_TRANSFER_RESPONSE: u16 = 30;

/// PDU types the client accepts before the capabilities are confirmed: the capabilities confirm and types 38 and 40.
pub const PDU_TYPES_BEFORE_ACTIVE: [u16; 3] = [PDU_TYPE_CAPS_CONFIRM, 38, 40];

/// Magic number opening a capability set: `CAPS` in ASCII.
pub const CAPS_MAGIC: u32 = 0x5350_4143;

/// Version of the only capability set.
pub const CAPS_VERSION: u32 = 1;

/// Highest PDU type the client handles, which it advertises and caps the negotiated version with.
pub const CLIENT_MAX_PDU_TYPE: u16 = 43;

/// Value the client advertises in the last 16-bit field of its capability set.
pub const CLIENT_CAPS_AT14: u16 = 1;

/// PDU type of [`MultitransportResponsePdu`], sent by the client.
pub const PDU_TYPE_MULTITRANSPORT_RESPONSE: u16 = 24;

/// Highest PDU type a session host confirms by default.
pub const HOST_MAX_PDU_TYPE: u16 = 24;

/// Highest PDU type a session host confirms when its configuration enables the connection sequence over the channel.
pub const HOST_MAX_PDU_TYPE_CONNECT_SEQUENCE: u16 = 35;

/// Lowest maximum PDU type a session host accepts from a client; it closes the channel below it.
pub const HOST_MIN_CLIENT_PDU_TYPE: u16 = 19;

/// Tunnel type a session host moves channels to: the UDP-FEC-R tunnel, as MS-RDPEDYC numbers it.
pub const TUNNEL_TYPE_UDP_FEC_R: u16 = 1;

/// The UDP-FEC-L tunnel, as MS-RDPEDYC numbers it.
pub const TUNNEL_TYPE_UDP_FEC_L: u16 = 3;

/// Negotiated version from which a session host moves channels with [`ChannelTransferRequestPdu`].
pub const CHANNEL_TRANSFER_MIN_VERSION: u16 = PDU_TYPE_CHANNEL_TRANSFER_REQUEST;

/// How a session host moves virtual channels to the tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelMove {
    /// [`ChannelTransferRequestPdu`] over the channel, answered with [`ChannelTransferResponsePdu`].
    ConnectionControl,
    /// The MS-RDPEDYC Soft-Sync Request over the TCP `DRDYNVC` channel.
    SoftSync,
}

impl ChannelMove {
    /// The method a session host uses: the channel transfer PDUs when the negotiated version allows type 29, the
    /// Soft-Sync Request otherwise, including when the capabilities were never exchanged (`None`).
    pub fn for_negotiated_version(negotiated_version: Option<u16>) -> Self {
        match negotiated_version {
            Some(version) if CHANNEL_TRANSFER_MIN_VERSION <= version => Self::ConnectionControl,
            _ => Self::SoftSync,
        }
    }
}

/// Builds an ICE descriptor the way a session host hands a client's session description to its ICE agent: two zero
/// bytes, then the JSON.
///
/// That is the form an Initiate Multitransport Response with `hrResponse` 1 carries after its 8 bytes.
pub fn coded_ice_descriptor(json: &[u8]) -> Vec<u8> {
    let mut descriptor = Vec::with_capacity(2 + json.len());
    descriptor.extend_from_slice(&[0, 0]);
    descriptor.extend_from_slice(json);
    descriptor
}

/// Reads the type of a connection control PDU.
pub fn pdu_type(pdu: &[u8]) -> Option<u16> {
    let (pdu_type, _) = pdu.split_first_chunk::<2>()?;
    Some(u16::from_le_bytes(*pdu_type))
}

/// Whether the client accepts a PDU of `pdu_type` before the capabilities are confirmed.
pub fn accepted_before_active(pdu_type: u16) -> bool {
    PDU_TYPES_BEFORE_ACTIVE.contains(&pdu_type)
}

/// The version-1 capability set, 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionControlCaps {
    /// Highest PDU type the sender handles.
    pub max_pdu_type: u16,
    /// Last 16-bit field; the client advertises 1 and stores the session host's value without reading it further.
    pub at14: u16,
}

impl ConnectionControlCaps {
    const NAME: &'static str = "ConnectionControlCaps";
    const FIXED_PART_SIZE: usize = 4 /* magic */ + 4 /* version */ + 4 /* length */ + 2 /* maxPduType */ + 2 /* at14 */;

    /// The capability set the Windows App client advertises.
    pub fn client() -> Self {
        Self {
            max_pdu_type: CLIENT_MAX_PDU_TYPE,
            at14: CLIENT_CAPS_AT14,
        }
    }

    /// The capability set a session host confirms: [`HOST_MAX_PDU_TYPE_CONNECT_SEQUENCE`] when its configuration
    /// enables the connection sequence over the channel, [`HOST_MAX_PDU_TYPE`] otherwise, and 0 in the last field.
    pub fn host(connect_sequence: bool) -> Self {
        Self {
            max_pdu_type: if connect_sequence {
                HOST_MAX_PDU_TYPE_CONNECT_SEQUENCE
            } else {
                HOST_MAX_PDU_TYPE
            },
            at14: 0,
        }
    }
}

impl Encode for ConnectionControlCaps {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_fixed_part_size!(in: dst);
        dst.write_u32(CAPS_MAGIC);
        dst.write_u32(CAPS_VERSION);
        dst.write_u32(cast_length!("length", Self::FIXED_PART_SIZE, in: dst)?);
        dst.write_u16(self.max_pdu_type);
        dst.write_u16(self.at14);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE
    }
}

impl<'de> Decode<'de> for ConnectionControlCaps {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        if src.read_u32() != CAPS_MAGIC {
            return Err(invalid_field_err!("magic", "not a capability set", in: src));
        }
        if src.read_u32() != CAPS_VERSION {
            return Err(invalid_field_err!("version", "unsupported capability set version", in: src));
        }
        // The client takes the session host's set only when it is exactly 16 bytes long.
        if usize::try_from(src.read_u32()).ok() != Some(Self::FIXED_PART_SIZE) {
            return Err(invalid_field_err!("length", "unexpected capability set length", in: src));
        }
        Ok(Self {
            max_pdu_type: src.read_u16(),
            at14: src.read_u16(),
        })
    }
}

/// Connection control PDU of type 1: the client's capabilities, sent when the channel opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsAdvertisePdu {
    pub caps: ConnectionControlCaps,
}

impl CapsAdvertisePdu {
    const NAME: &'static str = "CapsAdvertisePdu";
    const HEADER_SIZE: usize = 2 /* type */ + 2 /* reserved */;

    /// The capabilities advertise the Windows App client sends.
    pub fn client() -> Self {
        Self {
            caps: ConnectionControlCaps::client(),
        }
    }
}

impl Encode for CapsAdvertisePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_CAPS_ADVERTISE);
        dst.write_u16(0);
        self.caps.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::HEADER_SIZE + self.caps.size()
    }
}

impl<'de> Decode<'de> for CapsAdvertisePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::HEADER_SIZE);
        if src.read_u16() != PDU_TYPE_CAPS_ADVERTISE {
            return Err(invalid_field_err!("type", "not a capabilities advertise PDU", in: src));
        }
        src.advance(2);
        Ok(Self {
            caps: ConnectionControlCaps::decode(src)?,
        })
    }
}

/// Connection control PDU of type 2: the session host's capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsConfirmPdu {
    pub caps: ConnectionControlCaps,
}

impl CapsConfirmPdu {
    const NAME: &'static str = "CapsConfirmPdu";
    const HEADER_SIZE: usize = 2 /* type */ + 2 /* reserved */;

    /// The confirm a session host sends; see [`ConnectionControlCaps::host`].
    pub fn host(connect_sequence: bool) -> Self {
        Self {
            caps: ConnectionControlCaps::host(connect_sequence),
        }
    }

    /// Version both sides use: the session host's highest PDU type, at most [`CLIENT_MAX_PDU_TYPE`].
    pub fn negotiated_version(&self) -> u16 {
        self.caps.max_pdu_type.min(CLIENT_MAX_PDU_TYPE)
    }
}

impl Encode for CapsConfirmPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_CAPS_CONFIRM);
        dst.write_u16(0);
        self.caps.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::HEADER_SIZE + self.caps.size()
    }
}

impl<'de> Decode<'de> for CapsConfirmPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::HEADER_SIZE);
        if src.read_u16() != PDU_TYPE_CAPS_CONFIRM {
            return Err(invalid_field_err!("type", "not a capabilities confirm PDU", in: src));
        }
        src.advance(2);
        Ok(Self {
            caps: ConnectionControlCaps::decode(src)?,
        })
    }
}

/// Body of an Initiate Multitransport Request, as the client's handler reads it from either the MS-RDPBCGR PDU or
/// connection control PDU type 23.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultitransportInitiate {
    pub request_id: u32,
    pub requested_protocol: u16,
    /// Bit `0x1`: data follows the cookie; bit `0x2`: its last 4 bytes are an ICE port range.
    pub reserved: u16,
    pub security_cookie: [u8; 16],
    /// Bytes after the cookie.
    ///
    /// The client reads nothing from them but the port range.
    pub trailing: Vec<u8>,
}

impl MultitransportInitiate {
    const NAME: &'static str = "MultitransportInitiate";
    const FIXED_PART_SIZE: usize = 4 /* requestId */ + 2 /* requestedProtocol */ + 2 /* reserved */ + 16 /* securityCookie */;

    /// Bit of `reserved` announcing data after the cookie.
    pub const RESERVED_TRAILING_DATA: u16 = 0x1;

    /// Bit of `reserved` announcing the ICE port range in the last 4 bytes.
    pub const RESERVED_PORT_RANGE: u16 = 0x2;

    /// ICE port range `(minimum, maximum)` the request carries, as the client reads it.
    ///
    /// The client reads it only with both `reserved` bits set and more than 4 bytes after the cookie, as two
    /// big-endian 16-bit values at the end of the PDU.
    pub fn ice_port_range(&self) -> Option<(u16, u16)> {
        let flags = Self::RESERVED_TRAILING_DATA | Self::RESERVED_PORT_RANGE;
        if self.reserved & flags != flags || self.trailing.len() <= 4 {
            return None;
        }
        let (_, range) = self.trailing.split_last_chunk::<4>()?;
        Some((
            u16::from_be_bytes([range[0], range[1]]),
            u16::from_be_bytes([range[2], range[3]]),
        ))
    }

    /// The session host's ICE descriptor the request carries: with bit `0x1` of `reserved`, the bytes after the cookie,
    /// less the port range when bit `0x2` is set too.
    ///
    /// A session host appends its descriptor this way when it sends the request without the capabilities having
    /// allowed it to send the description over the channel first.
    pub fn coded_ice_descriptor(&self) -> Option<&[u8]> {
        if self.reserved & Self::RESERVED_TRAILING_DATA == 0 {
            return None;
        }
        let range_length = if self.reserved & Self::RESERVED_PORT_RANGE != 0 {
            4
        } else {
            0
        };
        let descriptor = self.trailing.get(..self.trailing.len().checked_sub(range_length)?)?;
        (!descriptor.is_empty()).then_some(descriptor)
    }

    /// The JSON session description inside [`Self::coded_ice_descriptor`], after its first 2 bytes.
    ///
    /// The session host's ICE agent writes a u16 0 there and rejects a remote descriptor that starts with another value;
    /// IronRDP skips them unread.
    pub fn ice_session_description(&self) -> Option<&[u8]> {
        self.coded_ice_descriptor()?.get(2..).filter(|json| !json.is_empty())
    }
}

impl Encode for MultitransportInitiate {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.request_id);
        dst.write_u16(self.requested_protocol);
        dst.write_u16(self.reserved);
        dst.write_array(self.security_cookie);
        dst.write_slice(&self.trailing);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.trailing.len()
    }
}

impl<'de> Decode<'de> for MultitransportInitiate {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        Ok(Self {
            request_id: src.read_u32(),
            requested_protocol: src.read_u16(),
            reserved: src.read_u16(),
            security_cookie: src.read_array(),
            trailing: src.read_remaining().to_vec(),
        })
    }
}

/// Connection control PDU of type 23: an Initiate Multitransport Request carried over the channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultitransportInitiatePdu {
    pub request: MultitransportInitiate,
}

impl MultitransportInitiatePdu {
    const NAME: &'static str = "MultitransportInitiatePdu";
    const HEADER_SIZE: usize = 2 /* type */ + 2 /* reserved */;
}

impl Encode for MultitransportInitiatePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_MULTITRANSPORT_INITIATE_REQUEST);
        dst.write_u16(0);
        self.request.encode(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::HEADER_SIZE + self.request.size()
    }
}

impl<'de> Decode<'de> for MultitransportInitiatePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::HEADER_SIZE);
        if src.read_u16() != PDU_TYPE_MULTITRANSPORT_INITIATE_REQUEST {
            return Err(invalid_field_err!("type", "not a multitransport initiate PDU", in: src));
        }
        src.advance(2);
        Ok(Self {
            request: MultitransportInitiate::decode(src)?,
        })
    }
}

/// Connection control PDU of type 24: the body of an Initiate Multitransport Response carried over the channel.
///
/// A session host handles it as the MS-RDPBCGR response: `hrResponse` 0 tells it the client is ready for the channels
/// to move, 1 hands it the client's ICE descriptor in `data`, and any other value fails the tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultitransportResponsePdu {
    pub request_id: u32,
    pub hr_response: u32,
    /// Bytes after `hrResponse`: with `hrResponse` 1, a descriptor such as [`coded_ice_descriptor`] builds.
    pub data: Vec<u8>,
}

impl MultitransportResponsePdu {
    const NAME: &'static str = "MultitransportResponsePdu";
    const FIXED_PART_SIZE: usize = 2 /* type */ + 2 /* reserved */ + 4 /* requestId */ + 4 /* hrResponse */;

    /// `hrResponse` telling the session host the client is ready for the channels to move.
    pub const S_OK: u32 = 0;

    /// `hrResponse` telling the session host the PDU carries the client's ICE descriptor.
    pub const ICE_DESCRIPTOR: u32 = 1;
}

impl Encode for MultitransportResponsePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_MULTITRANSPORT_RESPONSE);
        dst.write_u16(0);
        dst.write_u32(self.request_id);
        dst.write_u32(self.hr_response);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.data.len()
    }
}

impl<'de> Decode<'de> for MultitransportResponsePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_fixed_part_size!(in: src);
        if src.read_u16() != PDU_TYPE_MULTITRANSPORT_RESPONSE {
            return Err(invalid_field_err!("type", "not a multitransport response PDU", in: src));
        }
        src.advance(2);
        Ok(Self {
            request_id: src.read_u32(),
            hr_response: src.read_u32(),
            data: src.read_remaining().to_vec(),
        })
    }
}

/// Channels of one tunnel in a [`ChannelTransferRequestPdu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelTransferList {
    /// Tunnel the channels move to, matched against the client's multitransport stacks.
    pub tunnel_type: u16,
    /// IDs of the channels, looked up in the client's virtual channel table.
    pub channel_ids: Vec<u32>,
}

impl ChannelTransferList {
    const FIXED_PART_SIZE: usize = 2 /* tunnelType */ + 2 /* count */;

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + 4 /* channelId */ * self.channel_ids.len()
    }
}

/// Connection control PDU of type 29: moves virtual channels to the side transport's tunnels.
///
/// The client moves every listed channel except `CONCTRL`, answers with [`ChannelTransferResponsePdu`], then moves
/// `CONCTRL` too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelTransferRequestPdu {
    /// Bytes 4 and 5, which the client does not read.
    pub at4: u16,
    pub lists: Vec<ChannelTransferList>,
}

impl ChannelTransferRequestPdu {
    const NAME: &'static str = "ChannelTransferRequestPdu";
    const FIXED_PART_SIZE: usize = 2 /* type */ + 2 /* reserved */ + 2 /* at4 */ + 2 /* count */;
    /// The client rejects a shorter PDU.
    const MIN_SIZE: usize = 16;

    /// The request a session host sends: `at4` 1 and one list moving `channel_ids` to [`TUNNEL_TYPE_UDP_FEC_R`].
    ///
    /// With no channel it is 12 bytes long, which a client rejects.
    pub fn host(channel_ids: Vec<u32>) -> Self {
        Self {
            at4: 1,
            lists: alloc::vec![ChannelTransferList {
                tunnel_type: TUNNEL_TYPE_UDP_FEC_R,
                channel_ids,
            }],
        }
    }

    /// The response the client sends once every list moved: the tunnel type of each list, in order.
    pub fn response(&self) -> ChannelTransferResponsePdu {
        ChannelTransferResponsePdu {
            tunnel_types: self.lists.iter().map(|list| list.tunnel_type).collect(),
        }
    }
}

impl Encode for ChannelTransferRequestPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_CHANNEL_TRANSFER_REQUEST);
        dst.write_u16(0);
        dst.write_u16(self.at4);
        dst.write_u16(cast_length!("count", self.lists.len(), in: dst)?);
        for list in &self.lists {
            dst.write_u16(list.tunnel_type);
            dst.write_u16(cast_length!("channelCount", list.channel_ids.len(), in: dst)?);
            for channel_id in &list.channel_ids {
                dst.write_u32(*channel_id);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + self.lists.iter().map(ChannelTransferList::size).sum::<usize>()
    }
}

impl<'de> Decode<'de> for ChannelTransferRequestPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::MIN_SIZE);
        if src.read_u16() != PDU_TYPE_CHANNEL_TRANSFER_REQUEST {
            return Err(invalid_field_err!("type", "not a channel transfer request PDU", in: src));
        }
        src.advance(2);
        let at4 = src.read_u16();
        let count = usize::from(src.read_u16());
        let mut lists = Vec::with_capacity(count.min(src.len() / ChannelTransferList::FIXED_PART_SIZE));
        for _ in 0..count {
            ensure_size!(in: src, size: ChannelTransferList::FIXED_PART_SIZE);
            let tunnel_type = src.read_u16();
            let channel_count = usize::from(src.read_u16());
            ensure_size!(in: src, size: 4 /* channelId */ * channel_count);
            let channel_ids = core::iter::repeat_with(|| src.read_u32()).take(channel_count).collect();
            lists.push(ChannelTransferList {
                tunnel_type,
                channel_ids,
            });
        }
        Ok(Self { at4, lists })
    }
}

/// Connection control PDU of type 30: the client's answer to a [`ChannelTransferRequestPdu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelTransferResponsePdu {
    /// Tunnel type of each list of the request, in order.
    pub tunnel_types: Vec<u16>,
}

impl ChannelTransferResponsePdu {
    const NAME: &'static str = "ChannelTransferResponsePdu";
    const FIXED_PART_SIZE: usize = 2 /* type */ + 2 /* reserved */ + 2 /* reserved */ + 2 /* count */;
}

impl Encode for ChannelTransferResponsePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_CHANNEL_TRANSFER_RESPONSE);
        dst.write_u16(0);
        dst.write_u16(0);
        dst.write_u16(cast_length!("count", self.tunnel_types.len(), in: dst)?);
        for tunnel_type in &self.tunnel_types {
            dst.write_u16(*tunnel_type);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        Self::FIXED_PART_SIZE + 2 /* tunnelType */ * self.tunnel_types.len()
    }
}

impl<'de> Decode<'de> for ChannelTransferResponsePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::FIXED_PART_SIZE);
        if src.read_u16() != PDU_TYPE_CHANNEL_TRANSFER_RESPONSE {
            return Err(invalid_field_err!("type", "not a channel transfer response PDU", in: src));
        }
        src.advance(4);
        let count = usize::from(src.read_u16());
        ensure_size!(in: src, size: 2 /* tunnelType */ * count);
        let tunnel_types = core::iter::repeat_with(|| src.read_u16()).take(count).collect();
        Ok(Self { tunnel_types })
    }
}
