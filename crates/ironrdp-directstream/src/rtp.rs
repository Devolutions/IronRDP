//! RTP depacketization of the application sharing video.
//!
//! The media stack's answer offers `H264/90000` and `X-H264UC/90000` (`packetization-mode=1`) for video.
//! [`H264Depacketizer`] implements the non-interleaved mode of [RFC 6184]: single NAL unit packets, STAP-A and FU-A.
//! It drops the scalable-extension NAL units (types 14 and 20) that the `X-H264UC` format may carry, keeping the
//! AVC base layer a standard decoder accepts.
//!
//! [RFC 6184]: https://www.rfc-editor.org/rfc/rfc6184#section-5.7

use tracing::debug;

/// Annex B start code put before each NAL unit of an access unit.
const START_CODE: [u8; 4] = [0, 0, 0, 1];

const NAL_TYPE_MASK: u8 = 0x1F;
const STAP_A: u8 = 24;
const FU_A: u8 = 28;
/// Prefix NAL unit of scalable video coding.
const PREFIX_NAL: u8 = 14;
/// Coded slice extension of scalable video coding.
const SLICE_EXTENSION: u8 = 20;
const IDR_SLICE: u8 = 5;

const FIXED_HEADER_LEN: usize = 12;

/// Most bytes an [`H264Depacketizer`] holds for one access unit, its pending FU-A fragment included.
///
/// A larger access unit is discarded up to its end, so a peer that never marks the end of one cannot grow the buffers
/// without limit.
pub const MAX_ACCESS_UNIT: usize = 8 * 1024 * 1024;

/// RTP fixed header fields ([RFC 3550] section 5.1).
///
/// [RFC 3550]: https://www.rfc-editor.org/rfc/rfc3550#section-5.1
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// An RTP packet borrowing its payload, with the CSRC list, header extension and padding removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub header: RtpHeader,
    pub payload: &'a [u8],
}

impl<'a> RtpPacket<'a> {
    /// Parses a packet; returns `None` for anything but a well-formed RTP version 2 packet.
    pub fn parse(packet: &'a [u8]) -> Option<Self> {
        let fixed = packet.get(..FIXED_HEADER_LEN)?;
        if fixed[0] >> 6 != 2 {
            return None;
        }
        let csrc_count = usize::from(fixed[0] & 0x0F);
        let mut offset = FIXED_HEADER_LEN + 4 * csrc_count;
        if fixed[0] & 0x10 != 0 {
            let length = packet.get(offset + 2..offset + 4)?;
            offset += 4 + 4 * usize::from(u16::from_be_bytes([length[0], length[1]]));
        }
        let mut end = packet.len();
        if fixed[0] & 0x20 != 0 {
            let padding = usize::from(*packet.last()?);
            end = end.checked_sub(padding)?;
        }
        Some(Self {
            header: RtpHeader {
                marker: fixed[1] & 0x80 != 0,
                payload_type: fixed[1] & 0x7F,
                sequence_number: u16::from_be_bytes([fixed[2], fixed[3]]),
                timestamp: u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]),
                ssrc: u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]),
            },
            payload: packet.get(offset..end)?,
        })
    }
}

/// One complete H.264 access unit in Annex B format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    /// RTP timestamp, 90 kHz.
    pub timestamp: u32,
    /// NAL units, each preceded by a four-byte start code.
    pub data: Vec<u8>,
    /// Whether the access unit holds an IDR slice.
    pub is_keyframe: bool,
    /// RTP synchronization source of the packets that carried it ([RFC 3550] section 3).
    ///
    /// [RFC 3550]: https://www.rfc-editor.org/rfc/rfc3550#section-3
    pub ssrc: u32,
}

/// Reassembles H.264 access units from RTP packets of one stream.
///
/// Packets must arrive in sequence order. A lost packet drops the access unit it belonged to; later access units are
/// still delivered, and the decoder recovers at the next IDR picture.
/// An access unit of more than [`MAX_ACCESS_UNIT`] bytes is dropped the same way.
#[derive(Debug, Default)]
pub struct H264Depacketizer {
    /// Annex B NAL units of the access unit in progress.
    ///
    /// INVARIANT: `self.buffered_len() <= MAX_ACCESS_UNIT`, counting `current` and `fragment`
    current: Vec<u8>,
    timestamp: Option<u32>,
    keyframe: bool,
    fragment: Option<Vec<u8>>,
    expected_seq: Option<u16>,
    corrupt: bool,
    ssrc: u32,
}

impl H264Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes held for the access unit in progress, its pending FU-A fragment included; at most [`MAX_ACCESS_UNIT`].
    pub fn buffered_len(&self) -> usize {
        self.current.len() + self.fragment.as_ref().map_or(0, Vec::len)
    }

    /// Feeds one RTP packet; returns the access units it completes.
    ///
    /// An access unit completes on the marker bit or when a packet with a new timestamp arrives.
    pub fn push(&mut self, packet: &RtpPacket<'_>) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        let header = packet.header;

        // Lost packets may end the open access unit or start the next one, so a gap spoils both.
        let gap = self
            .expected_seq
            .is_some_and(|expected| expected != header.sequence_number);
        if gap {
            self.corrupt = true;
            self.fragment = None;
        }
        if self.timestamp.is_some_and(|timestamp| timestamp != header.timestamp) {
            out.extend(self.finish());
            self.corrupt = gap;
        }
        self.expected_seq = Some(header.sequence_number.wrapping_add(1));
        self.timestamp = Some(header.timestamp);
        self.ssrc = header.ssrc;

        self.payload(packet.payload);

        if header.marker {
            out.extend(self.finish());
        }
        out
    }

    fn payload(&mut self, payload: &[u8]) {
        // A corrupt access unit is dropped at its end, so nothing more of it is kept.
        if self.corrupt {
            return;
        }
        let Some(&indicator) = payload.first() else {
            return;
        };
        match indicator & NAL_TYPE_MASK {
            1..=23 => self.nal(payload),
            STAP_A => {
                let mut rest = &payload[1..];
                while let [high, low, tail @ ..] = rest {
                    let size = usize::from(u16::from_be_bytes([*high, *low]));
                    if tail.len() < size {
                        self.corrupt = true;
                        return;
                    }
                    let (nal, next) = tail.split_at(size);
                    self.nal(nal);
                    rest = next;
                }
            }
            FU_A => {
                let [_, fu_header, data @ ..] = payload else {
                    self.corrupt = true;
                    return;
                };
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                if start {
                    // A start fragment replaces a pending one, whose bytes then no longer count.
                    self.fragment = None;
                    if !self.reserve(1 + data.len()) {
                        return;
                    }
                    let mut nal = Vec::with_capacity(1 + data.len());
                    nal.push((indicator & 0xE0) | (fu_header & NAL_TYPE_MASK));
                    nal.extend_from_slice(data);
                    self.fragment = Some(nal);
                } else if self.fragment.is_some() {
                    if !self.reserve(data.len()) {
                        return;
                    }
                    if let Some(fragment) = &mut self.fragment {
                        fragment.extend_from_slice(data);
                    }
                } else {
                    // A middle or end fragment without its start belongs to a lost packet's NAL unit.
                    self.corrupt = true;
                    return;
                }
                if end && let Some(nal) = self.fragment.take() {
                    self.nal(&nal);
                }
            }
            // STAP-B, MTAP and FU-B belong to the interleaved mode, which packetization-mode=1 excludes.
            _ => self.corrupt = true,
        }
    }

    fn nal(&mut self, nal: &[u8]) {
        let Some(&first) = nal.first() else {
            return;
        };
        let nal_type = first & NAL_TYPE_MASK;
        if nal_type == PREFIX_NAL || nal_type == SLICE_EXTENSION {
            return;
        }
        if self.corrupt || !self.reserve(START_CODE.len() + nal.len()) {
            return;
        }
        if nal_type == IDR_SLICE {
            self.keyframe = true;
        }
        self.current.extend_from_slice(&START_CODE);
        self.current.extend_from_slice(nal);
    }

    /// Whether `additional` more bytes fit the access unit's budget; when they do not, the access unit is dropped.
    fn reserve(&mut self, additional: usize) -> bool {
        if self.buffered_len().saturating_add(additional) <= MAX_ACCESS_UNIT {
            return true;
        }
        debug!(
            buffered = self.buffered_len(),
            additional, "Dropping an H.264 access unit larger than the budget"
        );
        self.current = Vec::new();
        self.fragment = None;
        self.corrupt = true;
        false
    }

    fn finish(&mut self) -> Option<AccessUnit> {
        let data = core::mem::take(&mut self.current);
        let keyframe = core::mem::take(&mut self.keyframe);
        let corrupt = core::mem::take(&mut self.corrupt);
        let timestamp = self.timestamp.take()?;
        self.fragment = None;
        (!corrupt && !data.is_empty()).then_some(AccessUnit {
            timestamp,
            data,
            is_keyframe: keyframe,
            ssrc: self.ssrc,
        })
    }
}
