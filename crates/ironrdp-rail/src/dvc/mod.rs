//! RAIL over dynamic virtual channels.
//!
//! No Microsoft Open Specification documents these channels.
//! The layouts follow the Windows App 2.0.1747.0 client as recorded in [`PROTOCOL.md`].
//!
//! On [`CHANNEL_NAME`], a capability exchange takes the place of the static channel's handshake and client
//! status PDUs, after which the channel carries the ordinary [`RailPdu`](crate::RailPdu)s.
//! [`V2_CHANNEL_NAME`] carries a different PDU set, of which only the capability exchange PDUs are implemented here.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

#[cfg(feature = "dvc")]
pub mod client;

/// Dynamic virtual channel carrying RAIL PDUs after a capability exchange.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::RAIL";

/// Dynamic virtual channel carrying the second-generation RemoteApp protocol.
pub const V2_CHANNEL_NAME: &str = "Microsoft::Windows::RDS::RAILV2";

/// Order type of the client's [`CapsAdvertisePdu`], sharing the RAIL order type space.
pub const ORDER_TYPE_CAPS_ADVERTISE: u16 = 0x0028;

/// Order type of the server's [`CapsConfirmPdu`], sharing the RAIL order type space.
pub const ORDER_TYPE_CAPS_CONFIRM: u16 = 0x0029;

/// Highest RAIL order type the Windows App client understands, which is the one it advertises.
///
/// The client also caps the value the server confirms at this one.
pub const MAX_PDU_TYPE: u16 = ORDER_TYPE_CAPS_CONFIRM;

/// Capability set version on [`CHANNEL_NAME`].
pub const CAPABILITY_VERSION_1: u32 = 1;

/// Capability set version on [`V2_CHANNEL_NAME`].
pub const CAPABILITY_VERSION_2: u32 = 2;

/// Client status flags the Windows App client never advertises on [`CHANNEL_NAME`].
///
/// They are [`ClientStatusPdu`](crate::ClientStatusPdu) `ZORDER_SYNC`, `WINDOW_RESIZE_MARGIN`, `HIGH_DPI_ICONS`,
/// `APPBAR_REMOTING`, `POWER_DISPLAY_REQUEST`, and `GET_APPID_RESPONSE_EX`.
pub const CLIENT_STATUS_FLAGS_NOT_ADVERTISED: u32 = 0x0000_01F4;

/// Signature that starts a capability set: the ASCII bytes `CAPS`.
const CAPABILITY_SIGNATURE: u32 = 0x5350_4143;

pub(crate) const HEADER_SIZE: usize = 2 /* orderType */ + 2 /* orderLength */;
const CAPABILITY_HEADER_SIZE: usize = 4 /* signature */ + 4 /* version */ + 4 /* length */;
const CAPABILITY_SIZE: usize = CAPABILITY_HEADER_SIZE + 2 /* maxPduType */ + 2 /* reserved */ + 4 /* flags */;
const V1_PDU_FIXED_SIZE: usize = HEADER_SIZE + 4 /* clientStatusFlags or reserved */;
const V2_CAPS_PDU_SIZE: usize = HEADER_SIZE + CAPABILITY_SIZE;

/// RAIL DVC capability set.
///
/// It starts with the `CAPS` signature, a version, and a length that counts the whole set.
/// Windows App writes 20-byte sets and reads [`Self::max_pdu_type`] and [`Self::flags`] only from a 20-byte set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    pub version: u32,
    /// Highest PDU type the sender understands.
    pub max_pdu_type: u16,
    /// Windows App sends 0 on [`CHANNEL_NAME`] and `0x0032` on [`V2_CHANNEL_NAME`]; its meaning was not recovered.
    pub reserved: u16,
    pub flags: u32,
    /// Bytes past the 20 known ones, kept so a longer set survives decoding.
    pub trailing: Vec<u8>,
}

impl CapabilitySet {
    const NAME: &'static str = "RAIL_DVC_CAPABILITY_SET";

    /// Creates a 20-byte capability set.
    pub fn new(version: u32, max_pdu_type: u16, reserved: u16, flags: u32) -> Self {
        Self {
            version,
            max_pdu_type,
            reserved,
            flags,
            trailing: Vec::new(),
        }
    }

    fn encode_unchecked(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(CAPABILITY_SIGNATURE);
        dst.write_u32(self.version);
        dst.write_u32(cast_length!(Self::NAME, "length", self.size())?);
        dst.write_u16(self.max_pdu_type);
        dst.write_u16(self.reserved);
        dst.write_u32(self.flags);
        dst.write_slice(&self.trailing);
        Ok(())
    }
}

impl Encode for CapabilitySet {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        self.encode_unchecked(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        CAPABILITY_SIZE + self.trailing.len()
    }
}

impl<'de> Decode<'de> for CapabilitySet {
    /// Decodes one capability set and consumes exactly its `length` bytes.
    ///
    /// Like Windows App, the decoder requires the `CAPS` signature and a length that fits the buffer.
    /// It also requires the 20 bytes Windows App always writes.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: CAPABILITY_HEADER_SIZE);
        if src.read_u32() != CAPABILITY_SIGNATURE {
            return Err(invalid_field_err!(Self::NAME, "signature", "not a capability set", in: src));
        }
        let version = src.read_u32();
        let length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        // The set spans `length` bytes, of which the header was read: the rest must hold the 8 known bytes,
        // so that the reads below fit, and fit in `src`, so that the trailing bytes are there too.
        if !(CAPABILITY_SIZE <= length && length - CAPABILITY_HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                Self::NAME,
                "length",
                "capability set length does not fit its payload",
                in: src
            ));
        }
        let max_pdu_type = src.read_u16();
        let reserved = src.read_u16();
        let flags = src.read_u32();
        let trailing = src.read_slice(length - CAPABILITY_SIZE).to_vec();
        Ok(Self {
            version,
            max_pdu_type,
            reserved,
            flags,
            trailing,
        })
    }
}

/// Client to server on [`CHANNEL_NAME`]: the client's capabilities, sent when the channel opens.
///
/// It replaces the static channel's client handshake and client status PDUs; see [Capability advertisement].
///
/// [Capability advertisement]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md#capability-advertisement
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsAdvertisePdu {
    /// [`ClientStatusPdu`](crate::ClientStatusPdu) flags.
    pub client_status_flags: u32,
    pub capability: CapabilitySet,
}

impl CapsAdvertisePdu {
    const NAME: &'static str = "RAIL_DVC_CAPS_ADVERTISE";

    /// Creates the PDU Windows App sends: version 1, [`MAX_PDU_TYPE`], no capability flags, and the client status flags
    /// without [`CLIENT_STATUS_FLAGS_NOT_ADVERTISED`].
    pub fn new(client_status_flags: u32) -> Self {
        Self {
            client_status_flags: client_status_flags & !CLIENT_STATUS_FLAGS_NOT_ADVERTISED,
            capability: CapabilitySet::new(CAPABILITY_VERSION_1, MAX_PDU_TYPE, 0, 0),
        }
    }
}

impl Encode for CapsAdvertisePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        dst.write_u16(ORDER_TYPE_CAPS_ADVERTISE);
        dst.write_u16(cast_length!(Self::NAME, "orderLength", self.size())?);
        dst.write_u32(self.client_status_flags);
        self.capability.encode_unchecked(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        V1_PDU_FIXED_SIZE + self.capability.size()
    }
}

impl<'de> Decode<'de> for CapsAdvertisePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let mut body = decode_header(
            src,
            ORDER_TYPE_CAPS_ADVERTISE,
            Self::NAME,
            V1_PDU_FIXED_SIZE,
            "orderType",
        )?;
        let client_status_flags = body.read_u32();
        let capability = CapabilitySet::decode(&mut body)?;
        Ok(Self {
            client_status_flags,
            capability,
        })
    }
}

/// Server to client on [`CHANNEL_NAME`]: the capabilities the server accepts.
///
/// It replaces the static channel's server handshake PDU; see [Capability confirmation].
///
/// [Capability confirmation]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md#capability-confirmation
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsConfirmPdu {
    /// Windows App does not read this field; its meaning was not recovered.
    // UNTESTED: the value a server writes here.
    pub reserved: u32,
    /// The first capability set, the only one Windows App reads.
    pub capability: CapabilitySet,
}

impl CapsConfirmPdu {
    const NAME: &'static str = "RAIL_DVC_CAPS_CONFIRM";
}

impl Encode for CapsConfirmPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        dst.write_u16(ORDER_TYPE_CAPS_CONFIRM);
        dst.write_u16(cast_length!(Self::NAME, "orderLength", self.size())?);
        dst.write_u32(self.reserved);
        self.capability.encode_unchecked(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        V1_PDU_FIXED_SIZE + self.capability.size()
    }
}

impl<'de> Decode<'de> for CapsConfirmPdu {
    /// Decodes the PDU from a whole DVC message.
    ///
    /// Like Windows App, the decoder ignores `orderLength` and bytes past the first capability set.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let mut body = decode_header(src, ORDER_TYPE_CAPS_CONFIRM, Self::NAME, V1_PDU_FIXED_SIZE, "orderType")?;
        let reserved = body.read_u32();
        let capability = CapabilitySet::decode(&mut body)?;
        Ok(Self { reserved, capability })
    }
}

/// PDU types of the capability exchange on [`V2_CHANNEL_NAME`], the only layouts that were recovered.
///
/// The server PDU types that follow are listed in [Server PDU types].
///
/// [Server PDU types]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md#server-pdu-types
pub mod v2_pdu_type {
    pub const CAPS_ADVERTISE: u16 = 0;
    pub const CAPS_CONFIRM: u16 = 1;
}

/// Highest PDU type Windows App advertises on [`V2_CHANNEL_NAME`], `WINDOW_MINMAX_INFO`.
pub const V2_MAX_PDU_TYPE: u16 = 25;

/// Value Windows App writes in [`CapabilitySet::reserved`] on [`V2_CHANNEL_NAME`].
pub const V2_CAPABILITY_RESERVED: u16 = 0x0032;

/// Capability flags Windows App can advertise on [`V2_CHANNEL_NAME`]; their meaning was not recovered.
pub const V2_CAPABILITY_FLAGS_ADVERTISED: u32 = 0x0000_0001;

/// Client to server on [`V2_CHANNEL_NAME`]: the client's capabilities, sent when the channel opens; see
/// [Capability exchange].
///
/// [Capability exchange]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md#capability-exchange
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2CapsAdvertisePdu {
    pub capability: CapabilitySet,
}

impl V2CapsAdvertisePdu {
    const NAME: &'static str = "RAIL_V2_CAPS_ADVERTISE";

    /// Creates the PDU Windows App sends: version 2, [`V2_MAX_PDU_TYPE`], [`V2_CAPABILITY_RESERVED`], and the
    /// `flags` within [`V2_CAPABILITY_FLAGS_ADVERTISED`].
    pub fn new(flags: u32) -> Self {
        Self {
            capability: CapabilitySet::new(
                CAPABILITY_VERSION_2,
                V2_MAX_PDU_TYPE,
                V2_CAPABILITY_RESERVED,
                flags & V2_CAPABILITY_FLAGS_ADVERTISED,
            ),
        }
    }
}

impl Encode for V2CapsAdvertisePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        dst.write_u16(v2_pdu_type::CAPS_ADVERTISE);
        dst.write_u16(cast_length!(Self::NAME, "orderLength", self.size())?);
        self.capability.encode_unchecked(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + self.capability.size()
    }
}

impl<'de> Decode<'de> for V2CapsAdvertisePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let mut body = decode_header(src, v2_pdu_type::CAPS_ADVERTISE, Self::NAME, HEADER_SIZE, "pduType")?;
        let capability = CapabilitySet::decode(&mut body)?;
        Ok(Self { capability })
    }
}

/// Server to client on [`V2_CHANNEL_NAME`]: the capabilities the server accepts.
///
/// Windows App checks only that the message is at least 24 bytes long, then reads the highest PDU type and the
/// flags at the offsets a 20-byte capability set places them; see [Capability exchange].
///
/// [Capability exchange]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rail/PROTOCOL.md#capability-exchange
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2CapsConfirmPdu {
    pub max_pdu_type: u16,
    pub flags: u32,
}

impl V2CapsConfirmPdu {
    const NAME: &'static str = "RAIL_V2_CAPS_CONFIRM";
}

impl Encode for V2CapsConfirmPdu {
    /// Encodes the PDU, as a server or a test would send it.
    ///
    /// The bytes Windows App reads must sit where a 20-byte capability set places them, so the encoder fills
    /// the bytes before them with such a set, as the client's [`V2CapsAdvertisePdu`] does, and a zero `reserved`.
    /// The decoder reads none of them.
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(ctx: Self::NAME, in: dst, size: self.size());
        // UNTESTED: the signature, version, length, and reserved values a server writes, which Windows App does not read.
        dst.write_u16(v2_pdu_type::CAPS_CONFIRM);
        dst.write_u16(cast_length!(Self::NAME, "orderLength", self.size())?);
        CapabilitySet::new(CAPABILITY_VERSION_2, self.max_pdu_type, 0, self.flags).encode_unchecked(dst)
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        V2_CAPS_PDU_SIZE
    }
}

impl<'de> Decode<'de> for V2CapsConfirmPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: V2_CAPS_PDU_SIZE);
        if src.read_u16() != v2_pdu_type::CAPS_CONFIRM {
            return Err(invalid_field_err!(Self::NAME, "pduType", "not a capability confirm PDU", in: src));
        }
        src.advance(2 /* pduLength */ + CAPABILITY_HEADER_SIZE);
        let max_pdu_type = src.read_u16();
        src.advance(2 /* reserved */);
        let flags = src.read_u32();
        src.advance(src.len());
        Ok(Self { max_pdu_type, flags })
    }
}

/// Decodes a header whose type, named `type_field`, must be `expected`, and returns a cursor over the rest of the
/// message.
///
/// The message must be at least `min_size` bytes long, which the cursor then holds past the header.
fn decode_header<'de>(
    src: &mut ReadCursor<'de>,
    expected: u16,
    context: &'static str,
    min_size: usize,
    type_field: &'static str,
) -> DecodeResult<ReadCursor<'de>> {
    ensure_size!(ctx: context, in: src, size: min_size);
    if src.read_u16() != expected {
        return Err(invalid_field_err!(context, type_field, "unexpected type", in: src));
    }
    src.advance(2 /* length */);
    Ok(ReadCursor::new(src.read_slice(src.len())))
}
