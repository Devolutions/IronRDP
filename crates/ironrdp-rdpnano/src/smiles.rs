//! Header of the SMILES V3 link aggregator.
//!
//! Once the side transport is up, the Windows App client sends the RDP byte stream through one shared stack (the raw
//! UDP filter, then the URCP rate controller host) whose packets the aggregator spreads over its links: the rendezvous
//! WebSocket, the ICE pairs and the direct UDP link to the listener.
//! Each packet on a link starts with this header.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#smiles-v3-header

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

/// Header flag set on every packet the client sends.
pub const FLAG_DATA: u8 = 0x01;
/// Header flag: the extension carries the switch information block when the sender has switch contexts pending.
pub const FLAG_INFORM_SWITCH_INFO: u8 = 0x02;
/// Header flag: no data from the layer above follows the header; the receiver delivers nothing.
pub const FLAG_NO_DATA: u8 = 0x04;
/// Header flag: synchronization.
pub const FLAG_SYNC: u8 = 0x08;
/// Header flag: informs the peer of the primary link.
pub const FLAG_INFORM_PRIMARY: u8 = 0x10;
/// Header flag: an extension follows.
pub const FLAG_EXTENSION: u8 = 0x80;

const EXT_SYNC: u16 = 0x01;
const EXT_CLOCK_OFFSET: u16 = 0x02;
const EXT_SWITCH_INFO: u16 = 0x04;
const EXT_OPERATION: u16 = 0x08;
const EXT_PRIMARY_LINK_ID: u16 = 0x10;
const EXT_PRIMARY_EPOCH: u16 = 0x20;

/// `SYNC_EX` extension block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncInfo {
    pub sends_in_last_interval: u16,
    pub delay: u16,
    pub peer_link_id: u16,
}

/// `INFORM_PEER_SWITCHINFO_EX` extension block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchInfo {
    pub reason: u8,
    pub contexts: Vec<u16>,
}

/// `INFORM_PEER_OPERATION_EX` extension block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationInfo {
    pub mode: u8,
    pub id: u16,
}

/// Extension of a [`SmilesHeader`]; blocks appear on the wire in the order of the fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmilesExtension {
    pub clock_offset_ms: Option<u16>,
    pub sync: Option<SyncInfo>,
    pub switch_info: Option<SwitchInfo>,
    pub operation: Option<OperationInfo>,
    pub primary_link_id: Option<u16>,
    pub primary_epoch: Option<u8>,
    /// Bits of the extension flags without a known block; their blocks are skipped with the trailing bytes.
    pub unknown_flags: u16,
    /// Bytes after the known blocks, up to the extension length.
    pub trailing: Vec<u8>,
}

impl SmilesExtension {
    fn flags(&self) -> u16 {
        let mut flags = self.unknown_flags;
        for (present, flag) in [
            (self.clock_offset_ms.is_some(), EXT_CLOCK_OFFSET),
            (self.sync.is_some(), EXT_SYNC),
            (self.switch_info.is_some(), EXT_SWITCH_INFO),
            (self.operation.is_some(), EXT_OPERATION),
            (self.primary_link_id.is_some(), EXT_PRIMARY_LINK_ID),
            (self.primary_epoch.is_some(), EXT_PRIMARY_EPOCH),
        ] {
            if present {
                flags |= flag;
            }
        }
        flags
    }

    fn blocks_size(&self) -> usize {
        self.clock_offset_ms.map_or(0, |_| 2)
            + self.sync.map_or(0, |_| 6)
            + self.switch_info.as_ref().map_or(0, |info| 2 + 2 * info.contexts.len())
            + self.operation.map_or(0, |_| 3)
            + self.primary_link_id.map_or(0, |_| 2)
            + self.primary_epoch.map_or(0, |_| 1)
            + self.trailing.len()
    }
}

/// SMILES V3 packet header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmilesHeader {
    /// Header flags; [`FLAG_EXTENSION`] is derived from `extension`.
    pub flags: u8,
    /// Packet counter shared by every link.
    pub counter: u16,
    /// Milliseconds since the aggregator started, truncated to 16 bits.
    pub coded_send_time: u16,
    pub extension: Option<SmilesExtension>,
}

impl SmilesHeader {
    const FIXED_SIZE: usize = 1 /* flags */ + 2 /* counter */ + 2 /* codedSendTime */;
}

impl Encode for SmilesHeader {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        let flags = match self.extension {
            Some(_) => self.flags | FLAG_EXTENSION,
            None => self.flags & !FLAG_EXTENSION,
        };
        dst.write_u8(flags);
        dst.write_u16(self.counter);
        dst.write_u16(self.coded_send_time);
        let Some(extension) = &self.extension else {
            return Ok(());
        };
        // The extension length counts the extension flags and the blocks.
        dst.write_u8(cast_length!("extLen", 2 + extension.blocks_size(), in: dst)?);
        dst.write_u16(extension.flags());
        if let Some(offset) = extension.clock_offset_ms {
            dst.write_u16(offset);
        }
        if let Some(sync) = &extension.sync {
            dst.write_u16(sync.sends_in_last_interval);
            dst.write_u16(sync.delay);
            dst.write_u16(sync.peer_link_id);
        }
        if let Some(info) = &extension.switch_info {
            dst.write_u8(info.reason);
            dst.write_u8(cast_length!("switchInfo", info.contexts.len(), in: dst)?);
            for context in &info.contexts {
                dst.write_u16(*context);
            }
        }
        if let Some(operation) = &extension.operation {
            dst.write_u8(operation.mode);
            dst.write_u16(operation.id);
        }
        if let Some(link_id) = extension.primary_link_id {
            dst.write_u16(link_id);
        }
        if let Some(epoch) = extension.primary_epoch {
            dst.write_u8(epoch);
        }
        dst.write_slice(&extension.trailing);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "SmilesHeader"
    }

    fn size(&self) -> usize {
        Self::FIXED_SIZE
            + self
                .extension
                .as_ref()
                .map_or(0, |extension| 3 + extension.blocks_size())
    }
}

impl<'de> Decode<'de> for SmilesHeader {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: Self::FIXED_SIZE);
        let flags = src.read_u8();
        let counter = src.read_u16();
        let coded_send_time = src.read_u16();
        if flags & FLAG_EXTENSION == 0 {
            return Ok(Self {
                flags,
                counter,
                coded_send_time,
                extension: None,
            });
        }

        ensure_size!(in: src, size: 1);
        let length = usize::from(src.read_u8());
        if length < 2 {
            return Err(invalid_field_err!("extLen", "shorter than the extension flags", in: src));
        }
        ensure_size!(in: src, size: length);
        let mut block = ReadCursor::new(src.read_slice(length));
        let ext_flags = block.read_u16();
        let corrupted = || invalid_field_err!("extension", "SmilesV3 extension header corrupted", at: 0);

        let mut extension = SmilesExtension {
            unknown_flags: ext_flags
                & !(EXT_SYNC
                    | EXT_CLOCK_OFFSET
                    | EXT_SWITCH_INFO
                    | EXT_OPERATION
                    | EXT_PRIMARY_LINK_ID
                    | EXT_PRIMARY_EPOCH),
            ..SmilesExtension::default()
        };
        if ext_flags & EXT_CLOCK_OFFSET != 0 {
            if block.len() < 2 {
                return Err(corrupted());
            }
            extension.clock_offset_ms = Some(block.read_u16());
        }
        if ext_flags & EXT_SYNC != 0 {
            if block.len() < 6 {
                return Err(corrupted());
            }
            extension.sync = Some(SyncInfo {
                sends_in_last_interval: block.read_u16(),
                delay: block.read_u16(),
                peer_link_id: block.read_u16(),
            });
        }
        if ext_flags & EXT_SWITCH_INFO != 0 {
            if block.len() < 2 {
                return Err(corrupted());
            }
            let reason = block.read_u8();
            let count = usize::from(block.read_u8());
            if block.len() < 2 * count {
                return Err(corrupted());
            }
            let contexts = core::iter::repeat_with(|| block.read_u16()).take(count).collect();
            extension.switch_info = Some(SwitchInfo { reason, contexts });
        }
        if ext_flags & EXT_OPERATION != 0 {
            if block.len() < 3 {
                return Err(corrupted());
            }
            extension.operation = Some(OperationInfo {
                mode: block.read_u8(),
                id: block.read_u16(),
            });
        }
        if ext_flags & EXT_PRIMARY_LINK_ID != 0 {
            if block.len() < 2 {
                return Err(corrupted());
            }
            extension.primary_link_id = Some(block.read_u16());
        }
        if ext_flags & EXT_PRIMARY_EPOCH != 0 {
            if block.is_empty() {
                return Err(corrupted());
            }
            extension.primary_epoch = Some(block.read_u8());
        }
        extension.trailing = block.remaining().to_vec();

        Ok(Self {
            flags,
            counter,
            coded_send_time,
            extension: Some(extension),
        })
    }
}

/// Primary link announcement a sender adds to its packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryAnnouncement {
    /// ID of the link the peer should treat as primary.
    pub link_id: u16,
    pub epoch: u8,
}

/// Sending side of a SMILES V3 aggregator that owns a single link, which is therefore its primary out link.
///
/// The Windows App client numbers every packet from one counter shared by its links, so a packet it duplicates on
/// a secondary link keeps the primary copy's counter; with one link there are no duplicates and no sync packets.
#[derive(Debug, Clone)]
pub struct SmilesSender {
    start_ms: u64,
    counter: u16,
    primary: Option<PrimaryAnnouncement>,
}

impl SmilesSender {
    /// Creates a sender whose send times count from `start_ms`.
    pub fn new(start_ms: u64) -> Self {
        Self {
            start_ms,
            counter: 0,
            primary: None,
        }
    }

    /// Sets the primary link announcement added to the following packets, or removes it.
    pub fn announce_primary(&mut self, announcement: Option<PrimaryAnnouncement>) {
        self.primary = announcement;
    }

    /// Builds the header of the next data packet.
    ///
    /// The counter is incremented before use, so the first packet carries 1.
    pub fn next_header(&mut self, now_ms: u64) -> SmilesHeader {
        self.counter = self.counter.wrapping_add(1);
        let elapsed = now_ms.saturating_sub(self.start_ms);
        let coded_send_time = u16::try_from(elapsed & 0xFFFF).unwrap_or(u16::MAX);
        match self.primary {
            None => SmilesHeader {
                flags: FLAG_DATA,
                counter: self.counter,
                coded_send_time,
                extension: None,
            },
            Some(announcement) => SmilesHeader {
                flags: FLAG_DATA | FLAG_EXTENSION | FLAG_INFORM_PRIMARY | FLAG_INFORM_SWITCH_INFO,
                counter: self.counter,
                coded_send_time,
                extension: Some(SmilesExtension {
                    primary_link_id: Some(announcement.link_id),
                    primary_epoch: Some(announcement.epoch),
                    ..SmilesExtension::default()
                }),
            },
        }
    }

    /// Prepends the next header to `payload`.
    pub fn encode_packet(&mut self, now_ms: u64, payload: &[u8]) -> EncodeResult<Vec<u8>> {
        let header = self.next_header(now_ms);
        let mut packet = ironrdp_core::encode_vec(&header)?;
        packet.extend_from_slice(payload);
        Ok(packet)
    }
}

/// What the receiver does with the payload of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmilesDelivery {
    /// The payload goes to the layer above.
    Deliver,
    /// The header carries [`FLAG_NO_DATA`].
    NoData,
    /// A sync packet repeating the current sync counter: a copy of a packet already received on another link.
    RepeatedSync,
    /// A sync packet older than the current sync counter.
    ///
    /// The Windows App client ignores its sync information; whether it still delivers the payload was not traced.
    StaleSync,
}

/// Receiving side of a SMILES V3 aggregator: decides which packets reach the layer above.
#[derive(Debug, Clone, Default)]
pub struct SmilesReceiver {
    highest_counter: Option<u64>,
    sync_counter: Option<u64>,
}

impl SmilesReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Classifies a received packet by its header.
    ///
    /// Counters are compared after extending them to 64 bits around the highest counter seen so far; that extension
    /// is IronRDP's.
    pub fn classify(&mut self, header: &SmilesHeader) -> SmilesDelivery {
        let counter = match self.highest_counter {
            Some(highest) => crate::urcp::unwrap_sequence_number(header.counter, highest),
            None => u64::from(header.counter) + 0x1_0000,
        };
        self.highest_counter = Some(self.highest_counter.map_or(counter, |highest| highest.max(counter)));

        if header.flags & FLAG_SYNC != 0 {
            match self.sync_counter {
                Some(current) if counter == current => return SmilesDelivery::RepeatedSync,
                Some(current) if counter < current => return SmilesDelivery::StaleSync,
                _ => self.sync_counter = Some(counter),
            }
        }
        if header.flags & FLAG_NO_DATA != 0 {
            SmilesDelivery::NoData
        } else {
            SmilesDelivery::Deliver
        }
    }
}
