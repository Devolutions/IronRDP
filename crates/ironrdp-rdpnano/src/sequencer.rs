//! Multiplexer sequencer header, sent when the orchestration enables `EnableSequencerHeader`.
//!
//! The sender numbers every packet with a 48-bit sequence number whose low 16 bits become the RTP sequence number,
//! and prepends an 8-byte header naming the packet the receiver must deliver first.
//! See [`PROTOCOL.md`] for the layout and the flag rules.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#sequencer-header

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

/// Size of the sequencer header.
pub const HEADER_SIZE: usize = 1 /* flags */ + 1 /* reserved */ + 2 /* dependencyLow */ + 4 /* dependencyHigh */;

const SEQUENCE_MASK: u64 = 0xFFFF_FFFF_FFFF;
const FLAGS_LIMIT: u8 = 7;

/// How a packet must be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryMode {
    /// May be dropped; delivered after the last fence.
    BestEffort,
    /// Delivered in order with the other guaranteed packets.
    Guaranteed,
    /// Guaranteed, and every later best-effort packet waits for it.
    GuaranteedFence,
}

/// Sequencer header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencerHeader {
    /// Delivery mode and dependency flags, 0 to 6; see [`SequencerHeader::delivery_mode`].
    pub flags: u8,
    /// 48-bit sequence number of the packet this one depends on, or 0 without a dependency.
    pub dependency: u64,
}

impl SequencerHeader {
    /// Delivery mode the flags encode.
    pub fn delivery_mode(&self) -> Option<DeliveryMode> {
        match self.flags >> 1 {
            0 => Some(DeliveryMode::BestEffort),
            1 => Some(DeliveryMode::Guaranteed),
            2 => Some(DeliveryMode::GuaranteedFence),
            _ => None,
        }
    }

    /// Whether [`SequencerHeader::dependency`] names a packet.
    pub fn has_dependency(&self) -> bool {
        self.flags & 1 != 0
    }
}

impl Encode for SequencerHeader {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        if FLAGS_LIMIT <= self.flags {
            return Err(invalid_field_err!("flags", "invalid sequencer flags", in: dst));
        }
        if SEQUENCE_MASK < self.dependency {
            return Err(invalid_field_err!("dependency", "dependency exceeds 48 bits", in: dst));
        }
        ensure_size!(in: dst, size: HEADER_SIZE);
        let [b0, b1, b2, b3, b4, b5, _, _] = self.dependency.to_le_bytes();
        dst.write_u8(self.flags);
        dst.write_u8(0);
        dst.write_u16(u16::from_le_bytes([b0, b1]));
        dst.write_u32(u32::from_le_bytes([b2, b3, b4, b5]));
        Ok(())
    }

    fn name(&self) -> &'static str {
        "SequencerHeader"
    }

    fn size(&self) -> usize {
        HEADER_SIZE
    }
}

impl<'de> Decode<'de> for SequencerHeader {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: HEADER_SIZE);
        let flags = src.read_u8();
        if FLAGS_LIMIT <= flags {
            return Err(invalid_field_err!("flags", "invalid sequencer flags", in: src));
        }
        let _reserved = src.read_u8();
        let low = u64::from(src.read_u16());
        let high = u64::from(src.read_u32());
        Ok(Self {
            flags,
            dependency: (high << 16) | low,
        })
    }
}

/// Sending half of the sequencer: numbers packets and derives their headers.
#[derive(Debug, Clone, Default)]
pub struct SequencerSender {
    next_sequence: u64,
    last_guaranteed: Option<u64>,
    last_fence: Option<u64>,
}

impl SequencerSender {
    pub fn new() -> Self {
        Self::default()
    }

    /// Numbers the next packet and returns its 48-bit sequence number and header.
    ///
    /// A best-effort packet depends on the last fence; a guaranteed packet or a fence depends on the last guaranteed
    /// packet.
    pub fn next(&mut self, mode: DeliveryMode) -> (u64, SequencerHeader) {
        let sequence = self.next_sequence;
        self.next_sequence = (self.next_sequence + 1) & SEQUENCE_MASK;

        let (base, dependency) = match mode {
            DeliveryMode::BestEffort => (0, self.last_fence),
            DeliveryMode::Guaranteed => {
                let dependency = self.last_guaranteed.replace(sequence);
                (2, dependency)
            }
            DeliveryMode::GuaranteedFence => {
                let dependency = self.last_guaranteed.replace(sequence);
                self.last_fence = Some(sequence);
                (4, dependency)
            }
        };

        let header = match dependency {
            Some(dependency) => SequencerHeader {
                flags: base | 1,
                dependency,
            },
            None => SequencerHeader {
                flags: base,
                dependency: 0,
            },
        };
        (sequence, header)
    }
}

/// Receiving half of the sequencer: holds back a packet until the packet it depends on was delivered.
///
/// UNTESTED: the reader of the multiplexer sequencer header was not recovered; the receiver follows the dependency the
/// sender writes (a packet is delivered after its dependency), and a dependency older than the retained history is
/// treated as delivered.
#[derive(Debug, Clone)]
pub struct SequencerReceiver<T> {
    highest: Option<u64>,
    delivered: BTreeSet<u64>,
    waiting: BTreeMap<u64, Vec<(u64, T)>>,
    /// Sequence numbers of the packets in `waiting`.
    waiting_sequences: BTreeSet<u64>,
    history: u64,
    max_waiting: usize,
}

/// Error of [`SequencerReceiver::receive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorderError {
    /// The packet was already delivered, or already waits for its dependency.
    Duplicate,
    /// Too many packets wait for their dependency.
    Overflow,
}

impl<T> SequencerReceiver<T> {
    /// Creates a receiver that remembers the last `history` sequence numbers and holds at most `max_waiting` packets.
    pub fn new(history: u64, max_waiting: usize) -> Self {
        Self {
            highest: None,
            delivered: BTreeSet::new(),
            waiting: BTreeMap::new(),
            waiting_sequences: BTreeSet::new(),
            history: history.max(1),
            max_waiting,
        }
    }

    /// Extends the 16-bit RTP sequence number of a received packet to the 48-bit sequence number closest to the
    /// highest one seen so far.
    pub fn extend_sequence(&self, low: u16) -> u64 {
        let Some(highest) = self.highest else {
            return u64::from(low);
        };
        let base = highest & !0xFFFF;
        [base.wrapping_sub(0x1_0000), base, base + 0x1_0000]
            .into_iter()
            .map(|candidate| (candidate | u64::from(low)) & SEQUENCE_MASK)
            .min_by_key(|candidate| candidate.abs_diff(highest))
            .unwrap_or_else(|| u64::from(low))
    }

    /// Accepts a packet and returns the packets now deliverable, in delivery order.
    pub fn receive(
        &mut self,
        sequence: u64,
        header: &SequencerHeader,
        payload: T,
    ) -> Result<Vec<(u64, T)>, ReorderError> {
        if self.is_delivered(sequence) || self.waiting_sequences.contains(&sequence) {
            return Err(ReorderError::Duplicate);
        }
        if header.has_dependency() && !self.is_delivered(header.dependency) {
            if self.max_waiting <= self.waiting_sequences.len() {
                return Err(ReorderError::Overflow);
            }
            self.waiting
                .entry(header.dependency)
                .or_default()
                .push((sequence, payload));
            self.waiting_sequences.insert(sequence);
            return Ok(Vec::new());
        }

        let mut ready = Vec::new();
        let mut queue = VecDeque::from([(sequence, payload)]);
        while let Some((sequence, payload)) = queue.pop_front() {
            self.mark_delivered(sequence);
            if let Some(dependents) = self.waiting.remove(&sequence) {
                for (dependent, _) in &dependents {
                    self.waiting_sequences.remove(dependent);
                }
                queue.extend(dependents);
            }
            ready.push((sequence, payload));
        }
        Ok(ready)
    }

    /// Number of packets waiting for their dependency.
    pub fn waiting(&self) -> usize {
        self.waiting_sequences.len()
    }

    fn floor(&self) -> Option<u64> {
        self.highest.map(|highest| highest.saturating_sub(self.history))
    }

    fn is_delivered(&self, sequence: u64) -> bool {
        self.floor().is_some_and(|floor| sequence < floor) || self.delivered.contains(&sequence)
    }

    fn mark_delivered(&mut self, sequence: u64) {
        self.delivered.insert(sequence);
        if self.highest.is_none_or(|highest| highest < sequence) {
            self.highest = Some(sequence);
            if let Some(floor) = self.floor() {
                self.delivered = self.delivered.split_off(&floor);
            }
        }
    }
}
