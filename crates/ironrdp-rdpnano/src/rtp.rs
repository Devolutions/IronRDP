//! RTP framing of every Nano datagram.
//!
//! Each datagram is an [RFC 3550] RTP packet whose payload type selects the filter of the Nano stack that consumes it.
//! The SSRC carries the connection ID in its high 16 bits and the multiplexed channel ID in its low 16 bits.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [RFC 3550]: https://www.rfc-editor.org/rfc/rfc3550#section-5.1
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#rtp-framing

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

const FIXED_HEADER_SIZE: usize = 1 /* V|P|X|CC */ + 1 /* M|PT */ + 2 /* sequence */ + 4 /* timestamp */ + 4 /* SSRC */;
const EXTENSION_HEADER_SIZE: usize = 2 /* profile */ + 2 /* length in words */;
const RTP_VERSION: u8 = 2;

/// RTP payload type, which names the Nano filter a packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PayloadType(pub u8);

impl PayloadType {
    /// Data of a multiplexed channel.
    pub const CHANNEL_DATA: Self = Self(35);

    /// Connection handshake filter.
    pub const CONNECTION_HANDSHAKE: Self = Self(96);

    /// Channel multiplexer control protocol.
    pub const MUX_CONTROL: Self = Self(97);

    /// Rate controller SYN and SYN-ACK.
    pub const RATE_CONTROL_INIT: Self = Self(100);

    /// UDP keepalive filter.
    pub const KEEPALIVE: Self = Self(101);

    /// UDP connection prober, which also probes the path MTU.
    pub const CONNECTION_PROBER: Self = Self(102);

    /// Rate controller feedback, consumed below the multiplexer.
    pub const RATE_CONTROL: Self = Self(104);

    /// FIN packets of the graceful close handshake.
    pub const FIN: Self = Self(106);
}

/// Builds the SSRC of a packet from its connection and channel IDs.
pub fn ssrc(connection_id: u16, channel_id: u16) -> u32 {
    (u32::from(connection_id) << 16) | u32::from(channel_id)
}

/// Returns the connection ID carried in the high 16 bits of an SSRC.
pub fn connection_id(ssrc: u32) -> u16 {
    let [high, low, _, _] = ssrc.to_be_bytes();
    u16::from_be_bytes([high, low])
}

/// Returns the channel ID carried in the low 16 bits of an SSRC.
pub fn channel_id(ssrc: u32) -> u16 {
    let [_, _, high, low] = ssrc.to_be_bytes();
    u16::from_be_bytes([high, low])
}

/// Whether a datagram is an RTCP packet rather than an RTP one.
///
/// The client checks for version 2 and a second byte between 193 and 223, the RTCP packet type range.
pub fn is_rtcp(datagram: &[u8]) -> bool {
    match datagram {
        [first, second, ..] => first & 0xC0 == 0x80 && (193..=223).contains(second),
        _ => false,
    }
}

/// RTP fixed header fields the Nano stack uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: PayloadType,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// RTP header extension, kept as raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpExtension<'a> {
    pub profile: u16,
    /// Extension data; its length is a multiple of 4.
    pub data: &'a [u8],
}

/// RTP packet borrowing its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub header: RtpHeader,
    pub extension: Option<RtpExtension<'a>>,
    pub payload: &'a [u8],
    /// Number of padding bytes after the payload, the count byte included; 0 means no padding.
    pub padding: u8,
}

impl<'a> RtpPacket<'a> {
    /// Builds a packet with neither extension nor padding.
    pub fn new(header: RtpHeader, payload: &'a [u8]) -> Self {
        Self {
            header,
            extension: None,
            payload,
            padding: 0,
        }
    }
}

impl Encode for RtpPacket<'_> {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());

        if let Some(extension) = &self.extension
            && extension.data.len() % 4 != 0
        {
            return Err(invalid_field_err!("extension", "length is not a multiple of 4", in: dst));
        }

        let mut first = RTP_VERSION << 6;
        if self.padding != 0 {
            first |= 0x20;
        }
        if self.extension.is_some() {
            first |= 0x10;
        }
        dst.write_u8(first);
        let mut second = self.header.payload_type.0 & 0x7F;
        if self.header.marker {
            second |= 0x80;
        }
        dst.write_u8(second);
        dst.write_u16_be(self.header.sequence_number);
        dst.write_u32_be(self.header.timestamp);
        dst.write_u32_be(self.header.ssrc);

        if let Some(extension) = &self.extension {
            dst.write_u16_be(extension.profile);
            dst.write_u16_be(cast_length!("extension length", extension.data.len() / 4)?);
            dst.write_slice(extension.data);
        }

        dst.write_slice(self.payload);

        if self.padding != 0 {
            for _ in 1..self.padding {
                dst.write_u8(0);
            }
            dst.write_u8(self.padding);
        }

        Ok(())
    }

    fn name(&self) -> &'static str {
        "RtpPacket"
    }

    fn size(&self) -> usize {
        let extension_size = self
            .extension
            .as_ref()
            .map_or(0, |extension| EXTENSION_HEADER_SIZE + extension.data.len());
        FIXED_HEADER_SIZE + extension_size + self.payload.len() + usize::from(self.padding)
    }
}

impl<'de> Decode<'de> for RtpPacket<'de> {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: FIXED_HEADER_SIZE);

        let first = src.read_u8();
        if first >> 6 != RTP_VERSION {
            return Err(invalid_field_err!("version", "not RTP version 2", in: src));
        }
        let has_padding = first & 0x20 != 0;
        let has_extension = first & 0x10 != 0;
        let csrc_count = usize::from(first & 0x0F);

        let second = src.read_u8();
        let header = RtpHeader {
            marker: second & 0x80 != 0,
            payload_type: PayloadType(second & 0x7F),
            sequence_number: src.read_u16_be(),
            timestamp: src.read_u32_be(),
            ssrc: src.read_u32_be(),
        };

        // The contributing sources are skipped: the Nano stack never sets them.
        ensure_size!(in: src, size: csrc_count * 4);
        src.advance(csrc_count * 4);

        let extension = if has_extension {
            ensure_size!(in: src, size: EXTENSION_HEADER_SIZE);
            let profile = src.read_u16_be();
            let length = usize::from(src.read_u16_be()) * 4;
            ensure_size!(in: src, size: length);
            Some(RtpExtension {
                profile,
                data: src.read_slice(length),
            })
        } else {
            None
        };

        let rest = src.read_slice(src.len());
        let (payload, padding) = if has_padding {
            let Some(&count) = rest.last() else {
                return Err(invalid_field_err!("padding", "padding flag set on an empty payload", in: src));
            };
            if count == 0 || rest.len() < usize::from(count) {
                return Err(invalid_field_err!("padding", "padding count exceeds the payload", in: src));
            }
            (&rest[..rest.len() - usize::from(count)], count)
        } else {
            (rest, 0)
        };

        Ok(Self {
            header,
            extension,
            payload,
            padding,
        })
    }
}
