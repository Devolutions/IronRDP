//! Header of the URCP rate controller, carried as RTP payload type 35.
//!
//! The header is the [MS-RDPEUDP2] packet header with one extension: flag `0x400` announces a forward error correction
//! acknowledgement, placed between the overhead size and the delayed-ACK information.
//! The acknowledgement payload packs its delayed-ACK count in the low nibble, the opposite of what the
//! [`ironrdp_rdpeudp`] codec reads, so this module has its own; the acknowledgement vector and the delayed-ACK
//! information reuse the [`ironrdp_rdpeudp`] codecs, whose layouts match.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [MS-RDPEUDP2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp2/
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#urcp-header

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
pub use ironrdp_rdpeudp::pdu::{AckVectorEntry, AckVectorPayload, DelayAckInfoPayload};

const FLAG_ACK: u16 = 0x001;
const FLAG_DATA: u16 = 0x004;
const FLAG_ACK_VECTOR: u16 = 0x008;
const FLAG_ACK_OF_ACKS: u16 = 0x010;
const FLAG_OVERHEAD_SIZE: u16 = 0x040;
const FLAG_DELAY_ACK_INFO: u16 = 0x100;
const FLAG_FEC_ACK: u16 = 0x400;
const KNOWN_FLAGS: u16 =
    FLAG_ACK | FLAG_DATA | FLAG_ACK_VECTOR | FLAG_ACK_OF_ACKS | FLAG_OVERHEAD_SIZE | FLAG_DELAY_ACK_INFO | FLAG_FEC_ACK;
const FLAGS_MASK: u16 = 0x0FFF;

/// Largest delayed-ACK count the 4-bit field holds.
pub const MAX_DELAYED_ACKS: usize = 15;

/// Largest gap count the 4-bit field of a [`FecAck`] holds.
pub const MAX_FEC_GAPS: usize = 15;

/// Log2 receive window a client writes in the header.
pub const CLIENT_LOG_WINDOW_SIZE: u8 = 13;

/// Log2 receive window a server writes in the header.
pub const SERVER_LOG_WINDOW_SIZE: u8 = 12;

/// Acknowledgement of the packets up to a sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrcpAck {
    /// Low 16 bits of the highest sequence number acknowledged cumulatively.
    pub sequence_number: u16,
    /// Low 24 bits of the receive time of that packet, in units of 4 microseconds.
    pub received_ts: u32,
    /// Milliseconds between the receipt of that packet and this acknowledgement, saturated at 255.
    pub send_ack_time_gap_ms: u8,
    /// Shift applied to each delayed-ACK delta (0..=15).
    pub delay_time_scale: u8,
    /// Microseconds, shifted right by `delay_time_scale`, between consecutive delayed packets; at most
    /// [`MAX_DELAYED_ACKS`].
    pub delay_deltas: Vec<u8>,
}

impl UrcpAck {
    const FIXED_SIZE: usize = 2 /* seq */ + 2 /* tsLow */ + 1 /* tsHigh */ + 1 /* gap */ + 1 /* count|scale */;
}

impl Encode for UrcpAck {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if MAX_DELAYED_ACKS < self.delay_deltas.len() {
            return Err(invalid_field_err!(
                "delayDeltas",
                "more than 15 delayed acknowledgements",
                in: dst
            ));
        }
        if 0x0F < self.delay_time_scale {
            return Err(invalid_field_err!("delayTimeScale", "exceeds 4 bits", in: dst));
        }
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(self.sequence_number);
        let [low0, low1, high, _] = (self.received_ts & 0x00FF_FFFF).to_le_bytes();
        dst.write_slice(&[low0, low1, high]);
        dst.write_u8(self.send_ack_time_gap_ms);
        let count: u8 = cast_length!("delayDeltas", self.delay_deltas.len())?;
        dst.write_u8(count | (self.delay_time_scale << 4));
        dst.write_slice(&self.delay_deltas);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "UrcpAck"
    }

    fn size(&self) -> usize {
        Self::FIXED_SIZE + self.delay_deltas.len()
    }
}

impl<'de> Decode<'de> for UrcpAck {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::FIXED_SIZE);
        let sequence_number = src.read_u16();
        let low = u32::from(src.read_u16());
        let high = u32::from(src.read_u8());
        let send_ack_time_gap_ms = src.read_u8();
        let packed = src.read_u8();
        let count = usize::from(packed & 0x0F);
        ensure_size!(in: src, size: count);
        Ok(Self {
            sequence_number,
            received_ts: low | (high << 16),
            send_ack_time_gap_ms,
            delay_time_scale: packed >> 4,
            delay_deltas: src.read_slice(count).to_vec(),
        })
    }
}

/// A frame the FEC receiver could not decode yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecGap {
    /// Distance of the frame below the acknowledged frame ID.
    pub frame_offset: u8,
    /// Missing share of the frame's source symbols, in units of 1/64 (0..=63).
    pub missing: u8,
    /// Repair round the receiver asks for (0..=3).
    pub round: u8,
}

/// FEC acknowledgement of a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FecAckInfo {
    /// Index of this acknowledgement; bumped whenever its content changes.
    pub ack_index: u16,
    /// Low 16 bits of the highest frame ID received.
    pub frame_id: u16,
    /// Symbols received for that frame, as a percentage of its source symbol count, saturated at 255.
    pub received_percent: u8,
    /// Highest source ESI received for that frame, as a percentage of its source symbol count, saturated at 255.
    pub source_esi_percent: u8,
    /// Undecoded frames below `frame_id`; at most [`MAX_FEC_GAPS`].
    pub gaps: Vec<FecGap>,
}

/// FEC acknowledgement extension (header flag `0x400`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FecAck {
    /// The receiver had more gaps than it could list.
    pub truncated: bool,
    pub ack: Option<FecAckInfo>,
    /// Index of the peer's FEC acknowledgement that this packet acknowledges.
    pub acked_ack_index: Option<u16>,
}

impl FecAck {
    const FLAG_ACK_OF_ACK: u8 = 0x10;
    const FLAG_ACK: u8 = 0x20;
    const FLAG_TRUNCATED: u8 = 0x80;
    const KNOWN_FLAGS: u8 = 0x0F | Self::FLAG_ACK_OF_ACK | Self::FLAG_ACK | Self::FLAG_TRUNCATED;
}

impl Encode for FecAck {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let gaps = self.ack.as_ref().map_or(&[][..], |ack| ack.gaps.as_slice());
        if MAX_FEC_GAPS < gaps.len() {
            return Err(invalid_field_err!("gaps", "more than 15 gaps", in: dst));
        }
        if gaps.iter().any(|gap| 63 < gap.missing || 3 < gap.round) {
            return Err(invalid_field_err!(
                "gaps",
                "missing exceeds 6 bits or round exceeds 2 bits",
                in: dst
            ));
        }
        ensure_size!(in: dst, size: self.size());

        let mut flags: u8 = cast_length!("gaps", gaps.len())?;
        if self.ack.is_some() {
            flags |= Self::FLAG_ACK;
        }
        if self.acked_ack_index.is_some() {
            flags |= Self::FLAG_ACK_OF_ACK;
        }
        if self.truncated {
            flags |= Self::FLAG_TRUNCATED;
        }
        dst.write_u8(flags);
        if let Some(ack) = &self.ack {
            dst.write_u16(ack.ack_index);
            dst.write_u16(ack.frame_id);
            dst.write_u8(ack.received_percent);
            dst.write_u8(ack.source_esi_percent);
            for gap in &ack.gaps {
                dst.write_u8(gap.frame_offset);
                dst.write_u8(gap.missing | (gap.round << 6));
            }
        }
        if let Some(index) = self.acked_ack_index {
            dst.write_u16(index);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "FecAck"
    }

    fn size(&self) -> usize {
        1 + self.ack.as_ref().map_or(0, |ack| 6 + 2 * ack.gaps.len()) + self.acked_ack_index.map_or(0, |_| 2)
    }
}

impl<'de> Decode<'de> for FecAck {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: 1);
        let flags = src.read_u8();
        if flags & !Self::KNOWN_FLAGS != 0 {
            return Err(invalid_field_err!("fecFlags", "unknown flag", in: src));
        }
        let gap_count = usize::from(flags & 0x0F);
        let ack = if flags & Self::FLAG_ACK != 0 {
            ensure_size!(in: src, size: 6 + 2 * gap_count);
            let ack_index = src.read_u16();
            let frame_id = src.read_u16();
            let received_percent = src.read_u8();
            let source_esi_percent = src.read_u8();
            let gaps = core::iter::repeat_with(|| {
                let frame_offset = src.read_u8();
                let packed = src.read_u8();
                FecGap {
                    frame_offset,
                    missing: packed & 0x3F,
                    round: packed >> 6,
                }
            })
            .take(gap_count)
            .collect();
            Some(FecAckInfo {
                ack_index,
                frame_id,
                received_percent,
                source_esi_percent,
                gaps,
            })
        } else if gap_count != 0 {
            return Err(invalid_field_err!("fecFlags", "gaps without an acknowledgement", in: src));
        } else {
            None
        };
        let acked_ack_index = if flags & Self::FLAG_ACK_OF_ACK != 0 {
            ensure_size!(in: src, size: 2);
            Some(src.read_u16())
        } else {
            None
        };
        Ok(Self {
            truncated: flags & Self::FLAG_TRUNCATED != 0,
            ack,
            acked_ack_index,
        })
    }
}

/// A URCP packet: the header and the payload of a data packet.
///
/// INVARIANT: `ack` and `ack_vector` are not both present.
/// INVARIANT: `payload` is empty unless `data_sequence_number` is present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrcpPacket {
    /// log2 of the sender's receive window, in packets (0..=15).
    pub log_window_size: u8,
    pub ack: Option<UrcpAck>,
    /// Per-packet overhead, in bytes, of the layers below the sender's rate controller.
    pub overhead_size: Option<u8>,
    pub fec_ack: Option<FecAck>,
    pub delay_ack_info: Option<DelayAckInfoPayload>,
    /// Low 16 bits of the lowest sequence number the sender still tracks; the receiver stops waiting for lower ones.
    pub ack_of_acks: Option<u16>,
    /// Low 16 bits of the sequence number of this data packet.
    pub data_sequence_number: Option<u16>,
    pub ack_vector: Option<AckVectorPayload>,
    pub payload: Vec<u8>,
}

impl UrcpPacket {
    /// Builds a packet with no optional field and no payload.
    pub fn new(log_window_size: u8) -> Self {
        Self {
            log_window_size,
            ack: None,
            overhead_size: None,
            fec_ack: None,
            delay_ack_info: None,
            ack_of_acks: None,
            data_sequence_number: None,
            ack_vector: None,
            payload: Vec::new(),
        }
    }

    fn flags(&self) -> u16 {
        let mut flags = 0;
        for (present, flag) in [
            (self.ack.is_some(), FLAG_ACK),
            (self.overhead_size.is_some(), FLAG_OVERHEAD_SIZE),
            (self.fec_ack.is_some(), FLAG_FEC_ACK),
            (self.delay_ack_info.is_some(), FLAG_DELAY_ACK_INFO),
            (self.ack_of_acks.is_some(), FLAG_ACK_OF_ACKS),
            (self.data_sequence_number.is_some(), FLAG_DATA),
            (self.ack_vector.is_some(), FLAG_ACK_VECTOR),
        ] {
            if present {
                flags |= flag;
            }
        }
        flags
    }
}

impl Encode for UrcpPacket {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if self.ack.is_some() && self.ack_vector.is_some() {
            return Err(invalid_field_err!("flags", "ACK and ACK vector are mutually exclusive", in: dst));
        }
        if self.data_sequence_number.is_none() && !self.payload.is_empty() {
            return Err(invalid_field_err!("payload", "payload without a data sequence number", in: dst));
        }
        if 0x0F < self.log_window_size {
            return Err(invalid_field_err!("logWindowSize", "exceeds 4 bits", in: dst));
        }
        ensure_size!(in: dst, size: self.size());

        dst.write_u16(self.flags() | (u16::from(self.log_window_size) << 12));
        if let Some(ack) = &self.ack {
            ack.encode(dst)?;
        }
        if let Some(overhead_size) = self.overhead_size {
            dst.write_u8(overhead_size);
        }
        if let Some(fec_ack) = &self.fec_ack {
            fec_ack.encode(dst)?;
        }
        if let Some(info) = &self.delay_ack_info {
            info.encode(dst)?;
        }
        if let Some(ack_of_acks) = self.ack_of_acks {
            dst.write_u16(ack_of_acks);
        }
        if let Some(sequence_number) = self.data_sequence_number {
            dst.write_u16(sequence_number);
        }
        if let Some(vector) = &self.ack_vector {
            vector.encode(dst)?;
        }
        dst.write_slice(&self.payload);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "UrcpPacket"
    }

    fn size(&self) -> usize {
        2 + self.ack.as_ref().map_or(0, Encode::size)
            + self.overhead_size.map_or(0, |_| 1)
            + self.fec_ack.as_ref().map_or(0, Encode::size)
            + self.delay_ack_info.as_ref().map_or(0, Encode::size)
            + self.ack_of_acks.map_or(0, |_| 2)
            + self.data_sequence_number.map_or(0, |_| 2)
            + self.ack_vector.as_ref().map_or(0, Encode::size)
            + self.payload.len()
    }
}

impl<'de> Decode<'de> for UrcpPacket {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: 2);
        let word = src.read_u16();
        let flags = word & FLAGS_MASK;
        if flags & !KNOWN_FLAGS != 0 {
            // The payload of an unknown flag cannot be skipped.
            return Err(invalid_field_err!("flags", "unknown flag", in: src));
        }
        if flags & FLAG_ACK != 0 && flags & FLAG_ACK_VECTOR != 0 {
            return Err(invalid_field_err!("flags", "ACK and ACK vector are mutually exclusive", in: src));
        }
        let log_window_size = u8::try_from(word >> 12).unwrap_or(0x0F);

        let ack = (flags & FLAG_ACK != 0).then(|| UrcpAck::decode(src)).transpose()?;
        let overhead_size = if flags & FLAG_OVERHEAD_SIZE != 0 {
            ensure_size!(in: src, size: 1);
            Some(src.read_u8())
        } else {
            None
        };
        let fec_ack = (flags & FLAG_FEC_ACK != 0).then(|| FecAck::decode(src)).transpose()?;
        let delay_ack_info = (flags & FLAG_DELAY_ACK_INFO != 0)
            .then(|| DelayAckInfoPayload::decode(src))
            .transpose()?;
        let ack_of_acks = if flags & FLAG_ACK_OF_ACKS != 0 {
            ensure_size!(in: src, size: 2);
            Some(src.read_u16())
        } else {
            None
        };
        let data_sequence_number = if flags & FLAG_DATA != 0 {
            ensure_size!(in: src, size: 2);
            Some(src.read_u16())
        } else {
            None
        };
        let ack_vector = (flags & FLAG_ACK_VECTOR != 0)
            .then(|| AckVectorPayload::decode(src))
            .transpose()?;
        let payload = src.read_slice(src.len()).to_vec();
        if data_sequence_number.is_none() && !payload.is_empty() {
            return Err(invalid_field_err!("payload", "payload without a data sequence number", in: src));
        }

        Ok(Self {
            log_window_size,
            ack,
            overhead_size,
            fec_ack,
            delay_ack_info,
            ack_of_acks,
            data_sequence_number,
            ack_vector,
            payload,
        })
    }
}

/// Extends a 16-bit sequence number to 64 bits, choosing the value nearest to `reference`.
pub fn unwrap_sequence_number(low: u16, reference: u64) -> u64 {
    let candidate = (reference & !0xFFFF) | u64::from(low);
    let reference_low = reference & 0xFFFF;
    let low = u64::from(low);
    if reference_low + 0x8000 < low {
        candidate.saturating_sub(0x1_0000)
    } else if low + 0x8000 < reference_low {
        candidate + 0x1_0000
    } else {
        candidate
    }
}
