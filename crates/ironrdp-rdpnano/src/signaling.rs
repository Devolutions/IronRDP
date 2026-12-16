//! Side transport signaling carried inside the RDP connection, and the rendezvous link handshake.
//!
//! Once the RDP connection runs over its main transport, the Windows App client and the session host exchange ICE
//! session descriptions over the `CONCTRL` static virtual channel, as connection control PDUs of type 21 whose body is
//! UTF-8 JSON.
//! The same PDU carries the sideband operations of the link aggregator.
//! The rendezvous link, a WebSocket through the RD Gateway, opens with a 6-byte handshake.
//! See [`PROTOCOL.md`] for the layouts.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#side-transport-signaling

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

/// Connection control PDU type carrying side transport signaling.
pub const PDU_TYPE_ICE_INFO: u16 = 21;

/// Connection control PDU type carrying side transport configuration.
pub const PDU_TYPE_SIDE_TRANSPORT_CONFIG: u16 = 22;

/// Version of [`IceInfoPdu`] and [`SideTransportConfigPdu`].
pub const SIGNALING_VERSION: u16 = 1;

/// Magic word opening the rendezvous link handshake.
pub const RENDEZVOUS_MAGIC: u32 = 0x34A8_67FA;

/// Source of a sideband message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebandSource {
    /// The ICE side transport.
    Ice,
    /// The link aggregator (SMILES) and the rendezvous source.
    Smiles,
    /// Any other source, kept raw.
    Other(u8),
}

/// ICE message type: session description (`IceInitialCandidates`).
pub const ICE_MESSAGE_SESSION_DESCRIPTION: u8 = 0;

/// ICE message type: relay cloning information.
pub const ICE_MESSAGE_CLONE_INFO: u8 = 1;

/// ICE message type: relay cloning control.
pub const ICE_MESSAGE_CLONE_CONTROL: u8 = 2;

/// Sideband type of an [`IceInfoPdu`]: message type, source and epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidebandType(pub u32);

impl SidebandType {
    /// Builds a type from its fields; `message` keeps 4 bits and `epoch` 2 bits.
    pub fn new(source: SidebandSource, message: u8, epoch: u8) -> Self {
        let source = match source {
            SidebandSource::Ice => 0,
            SidebandSource::Smiles => 0xF,
            SidebandSource::Other(source) => source & 0x0F,
        };
        Self(u32::from(message & 0x0F) | (u32::from(source) << 4) | (u32::from(epoch & 0x03) << 8))
    }

    /// Message type (bits 0..=3).
    pub fn message(self) -> u8 {
        u8::try_from(self.0 & 0x0F).unwrap_or(0)
    }

    /// Source (bits 4..=7).
    pub fn source(self) -> SidebandSource {
        match u8::try_from((self.0 >> 4) & 0x0F).unwrap_or(0) {
            0 => SidebandSource::Ice,
            0xF => SidebandSource::Smiles,
            other => SidebandSource::Other(other),
        }
    }

    /// ICE epoch (bits 8..=9).
    pub fn epoch(self) -> u8 {
        u8::try_from((self.0 >> 8) & 0x03).unwrap_or(0)
    }
}

/// Connection control PDU of type 21: a sideband message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceInfoPdu {
    pub sideband_type: SidebandType,
    /// UTF-8 JSON, without a terminating NUL; 1 to 65535 bytes.
    pub data: Vec<u8>,
}

impl IceInfoPdu {
    const FIXED_SIZE: usize = 2 /* type */ + 2 /* reserved */ + 4 /* sidebandType */ + 2 /* version */ + 2 /* length */;
}

impl Encode for IceInfoPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        if self.data.is_empty() {
            return Err(invalid_field_err!("length", "empty sideband message", in: dst));
        }
        dst.write_u16(PDU_TYPE_ICE_INFO);
        dst.write_u16(0);
        dst.write_u32(self.sideband_type.0);
        dst.write_u16(SIGNALING_VERSION);
        dst.write_u16(cast_length!("length", self.data.len(), in: dst)?);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "IceInfoPdu"
    }

    fn size(&self) -> usize {
        Self::FIXED_SIZE + self.data.len()
    }
}

impl<'de> Decode<'de> for IceInfoPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::FIXED_SIZE);
        if src.read_u16() != PDU_TYPE_ICE_INFO {
            return Err(invalid_field_err!("type", "not an ICE info PDU", in: src));
        }
        src.advance(2);
        let sideband_type = SidebandType(src.read_u32());
        if src.read_u16() != SIGNALING_VERSION {
            return Err(invalid_field_err!("version", "unsupported version", in: src));
        }
        let length = usize::from(src.read_u16());
        // The receiver rejects a PDU shorter than 13 bytes, so a message without JSON is never sent alone; this crate
        // refuses it rather than accept trailing bytes it would drop.
        if length == 0 {
            return Err(invalid_field_err!("length", "empty sideband message", in: src));
        }
        ensure_size!(in: src, size: length);
        Ok(Self {
            sideband_type,
            data: src.read_slice(length).to_vec(),
        })
    }
}

/// Connection control PDU of type 22: side transport configuration.
///
/// The first entry, when present, is the ICE port range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideTransportConfigPdu {
    /// Bytes 2..8, whose meaning was not recovered.
    pub at2: [u8; 6],
    pub entries: Vec<u32>,
}

impl SideTransportConfigPdu {
    const FIXED_SIZE: usize = 2 /* type */ + 6 /* at2 */ + 2 /* version */ + 2 /* count */;
    /// The receiver rejects a PDU shorter than 16 bytes.
    const MIN_SIZE: usize = 16;
}

impl Encode for SideTransportConfigPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(PDU_TYPE_SIDE_TRANSPORT_CONFIG);
        dst.write_slice(&self.at2);
        dst.write_u16(SIGNALING_VERSION);
        dst.write_u16(cast_length!("count", self.entries.len(), in: dst)?);
        for entry in &self.entries {
            dst.write_u32(*entry);
        }
        for _ in Self::FIXED_SIZE + 4 * self.entries.len()..self.size() {
            dst.write_u8(0);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "SideTransportConfigPdu"
    }

    fn size(&self) -> usize {
        (Self::FIXED_SIZE + 4 * self.entries.len()).max(Self::MIN_SIZE)
    }
}

impl<'de> Decode<'de> for SideTransportConfigPdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::MIN_SIZE);
        if src.read_u16() != PDU_TYPE_SIDE_TRANSPORT_CONFIG {
            return Err(invalid_field_err!("type", "not a side transport config PDU", in: src));
        }
        let at2 = src.read_array();
        if src.read_u16() != SIGNALING_VERSION {
            return Err(invalid_field_err!("version", "unsupported version", in: src));
        }
        let count = usize::from(src.read_u16());
        ensure_size!(in: src, size: 4 * count);
        let entries = core::iter::repeat_with(|| src.read_u32()).take(count).collect();
        src.advance(src.len());
        Ok(Self { at2, entries })
    }
}

/// Step of the rendezvous link handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendezvousOpen {
    /// `ClientRequestOpen`, sent by the client once the WebSocket is up.
    ClientRequest,
    /// `ServerRespondOpen`.
    ServerResponse,
}

impl RendezvousOpen {
    const SIZE: usize = 4 /* magic */ + 2 /* kind */;
}

impl Encode for RendezvousOpen {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::SIZE);
        dst.write_u32(RENDEZVOUS_MAGIC);
        dst.write_u16(match self {
            Self::ClientRequest => 1,
            Self::ServerResponse => 2,
        });
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RendezvousOpen"
    }

    fn size(&self) -> usize {
        Self::SIZE
    }
}

impl<'de> Decode<'de> for RendezvousOpen {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::SIZE);
        if src.read_u32() != RENDEZVOUS_MAGIC {
            return Err(invalid_field_err!("magic", "wrong magic word", in: src));
        }
        match src.read_u16() {
            1 => Ok(Self::ClientRequest),
            2 => Ok(Self::ServerResponse),
            _ => Err(invalid_field_err!("kind", "unknown handshake step", in: src)),
        }
    }
}

/// First message of the direct UDP link to the listener (`ClientRequestOpen`), proving the client with the security
/// cookie hash; the listener answers with [`RendezvousOpen::ServerResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenerOpenRequest {
    /// `ConnectorToListener.SecurityCookieHash`.
    pub security_cookie_hash: [u8; 32],
}

impl ListenerOpenRequest {
    const SIZE: usize = 4 /* magic */ + 2 /* kind */ + 32 /* cookie hash */;
}

impl Encode for ListenerOpenRequest {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: Self::SIZE);
        RendezvousOpen::ClientRequest.encode(dst)?;
        dst.write_slice(&self.security_cookie_hash);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "ListenerOpenRequest"
    }

    fn size(&self) -> usize {
        Self::SIZE
    }
}

impl<'de> Decode<'de> for ListenerOpenRequest {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::SIZE);
        if RendezvousOpen::decode(src)? != RendezvousOpen::ClientRequest {
            return Err(invalid_field_err!("kind", "not a client request", in: src));
        }
        Ok(Self {
            security_cookie_hash: src.read_array(),
        })
    }
}
