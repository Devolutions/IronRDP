//! Monitor configuration PDUs.
//!
//! No Microsoft Open Specification documents this channel.
//! The layouts follow the Windows App 2.0.1747.0 client, which reads every field little-endian after a common header;
//! [`PROTOCOL.md`] describes each layout and rule.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#monitor-configuration

use alloc::vec::Vec;

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};
use ironrdp_dvc::DvcEncode;

/// Size of the common header: a 32-bit length that counts the whole PDU and a 32-bit command identifier.
const HEADER_SIZE: usize = 4 /* PduLength */ + 4 /* CmdId */;

const CMDID_CAPS_ADVERTISE: u32 = 1;
const CMDID_CAPS_CONFIRM: u32 = 2;
const CMDID_SET_MONITOR_CONFIGURATION: u32 = 3;
const CMDID_NOTIFY_MONITOR_CONFIGURATION: u32 = 4;
const CMDID_REQUEST_MONITOR_CONFIGURATION: u32 = 5;

/// Smallest `pduLength` Windows App accepts for a notify monitor configuration PDU.
const NOTIFY_MIN_PDU_LENGTH: usize = 32;

/// Smallest `pduLength` Windows App accepts for a request monitor configuration PDU.
const REQUEST_MIN_PDU_LENGTH: usize = 12;

const SET_MONITOR_CONFIGURATION_FIXED_SIZE: usize = 4 /* SequenceNumber */ + 4 /* Incremental */;

/// `"CAPS"` read as a little-endian 32-bit value: the signature of every capability set.
const CAPABILITY_SET_SIGNATURE: u32 = 0x5350_4143;

const CAPABILITY_SET_HEADER_SIZE: usize = 4 /* Signature */ + 4 /* Version */ + 4 /* Length */;

const MONITOR_RECORD_HEADER_SIZE: usize = 4 /* Size */ + 4 /* Kind */ + MonitorKey::SIZE;

const MONITOR_PROPERTY_HEADER_SIZE: usize = 4 /* Size */ + 4 /* Kind */;

/// Capability set version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapsVersion(pub u32);

impl CapsVersion {
    /// The base version: full updates only.
    pub const V1: Self = Self(0x0000_0001);

    /// The extended version, under which Windows App also sends incremental updates, EDID blobs, and HDR
    /// properties, each when the matching client option is on.
    pub const V1_1: Self = Self(0x0001_0100);
}

/// Capability set: a signature, a version, a length that counts the whole set, and version-specific data.
///
/// The sets Windows App advertises carry no data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySet {
    pub version: CapsVersion,
    pub data: Vec<u8>,
}

impl CapabilitySet {
    /// Creates a capability set without data, as Windows App advertises.
    pub fn new(version: CapsVersion) -> Self {
        Self {
            version,
            data: Vec::new(),
        }
    }

    fn size(&self) -> usize {
        CAPABILITY_SET_HEADER_SIZE + self.data.len()
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(CAPABILITY_SET_SIGNATURE);
        dst.write_u32(self.version.0);
        dst.write_u32(cast_length!("capabilitySetLength", self.size())?);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: CAPABILITY_SET_HEADER_SIZE);
        if src.read_u32() != CAPABILITY_SET_SIGNATURE {
            return Err(invalid_field_err!("signature", "capability set signature is not CAPS", in: src));
        }
        let version = CapsVersion(src.read_u32());
        let length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        if !(CAPABILITY_SET_HEADER_SIZE <= length && length - CAPABILITY_SET_HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                "capabilitySetLength",
                "capability set length does not fit its payload",
                in: src
            ));
        }

        Ok(Self {
            version,
            data: src.read_slice(length - CAPABILITY_SET_HEADER_SIZE).to_vec(),
        })
    }
}

/// Monitor identity: the target adapter LUID and the target and source identifiers of a Windows display path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonitorKey {
    pub adapter_id_low: u32,
    pub adapter_id_high: i32,
    pub target_id: u32,
    pub source_id: u32,
}

impl MonitorKey {
    const SIZE: usize = 4 /* AdapterIdLowPart */ + 4 /* AdapterIdHighPart */ + 4 /* TargetId */ + 4 /* SourceId */;

    fn encode(&self, dst: &mut WriteCursor<'_>) {
        dst.write_u32(self.adapter_id_low);
        dst.write_i32(self.adapter_id_high);
        dst.write_u32(self.target_id);
        dst.write_u32(self.source_id);
    }

    fn decode(src: &mut ReadCursor<'_>) -> Self {
        Self {
            adapter_id_low: src.read_u32(),
            adapter_id_high: src.read_i32(),
            target_id: src.read_u32(),
            source_id: src.read_u32(),
        }
    }
}

/// What a monitor record reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonitorRecordKind(pub u32);

impl MonitorRecordKind {
    /// A present monitor with all its properties: every record of a full update, and new monitors in an
    /// incremental update.
    pub const ADDED: Self = Self(1);

    /// An incremental update for a monitor whose properties changed; the record carries only those properties.
    pub const CHANGED: Self = Self(2);

    /// An incremental update for a monitor that went away; the record carries no properties.
    pub const REMOVED: Self = Self(3);
}

/// Kind of a monitor property.
///
/// Only the kinds named here have a known payload layout; see [the property table in `PROTOCOL.md`][props].
///
/// [props]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#monitor-properties
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonitorPropertyKind(pub u32);

impl MonitorPropertyKind {
    /// One supported display mode; the payload starts with the width, height, and refresh rate numerator and
    /// denominator as 32-bit values.
    pub const SUPPORTED_MODE: Self = Self(1);

    /// The scale: the effective DPI as a percentage of 96 and the device scale factor percentage, as 32-bit
    /// values.
    pub const SCALE: Self = Self(3);

    /// The physical width and height in millimeters, as 32-bit values.
    pub const PHYSICAL_SIZE: Self = Self(4);

    /// The SDR white level in nits, as a 32-bit value.
    pub const SDR_WHITE_LEVEL: Self = Self(6);

    /// The EDID blob, after a 32-bit value Windows App sets to 1.
    pub const EDID: Self = Self(7);
}

/// One property of a monitor record: a kind and its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorProperty {
    pub kind: MonitorPropertyKind,
    pub data: Vec<u8>,
}

impl MonitorProperty {
    fn size(&self) -> usize {
        MONITOR_PROPERTY_HEADER_SIZE + self.data.len()
    }
}

/// One monitor in a set monitor configuration PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorRecord {
    pub kind: MonitorRecordKind,
    pub key: MonitorKey,
    pub properties: Vec<MonitorProperty>,
}

impl MonitorRecord {
    /// Creates the record for a monitor that went away.
    pub fn removed(key: MonitorKey) -> Self {
        Self {
            kind: MonitorRecordKind::REMOVED,
            key,
            properties: Vec::new(),
        }
    }

    fn size(&self) -> usize {
        MONITOR_RECORD_HEADER_SIZE + self.properties.iter().map(MonitorProperty::size).sum::<usize>()
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(cast_length!("monitorRecordSize", self.size())?);
        dst.write_u32(self.kind.0);
        self.key.encode(dst);
        for property in &self.properties {
            dst.write_u32(cast_length!("monitorPropertySize", property.size())?);
            dst.write_u32(property.kind.0);
            dst.write_slice(&property.data);
        }
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: MONITOR_RECORD_HEADER_SIZE);
        let size = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        if !(MONITOR_RECORD_HEADER_SIZE <= size && size - 4 /* Size */ <= src.len()) {
            return Err(invalid_field_err!(
                "monitorRecordSize",
                "monitor record size does not fit its payload",
                in: src
            ));
        }
        let mut record = ReadCursor::new(src.read_slice(size - 4 /* Size */));
        let kind = MonitorRecordKind(record.read_u32());
        let key = MonitorKey::decode(&mut record);

        let mut properties = Vec::new();
        while !record.is_empty() {
            ensure_size!(in: record, size: MONITOR_PROPERTY_HEADER_SIZE);
            let property_size = usize::try_from(record.read_u32()).unwrap_or(usize::MAX);
            if !(MONITOR_PROPERTY_HEADER_SIZE <= property_size && property_size - 4 /* Size */ <= record.len()) {
                return Err(invalid_field_err!(
                    "monitorPropertySize",
                    "monitor property size does not fit its record",
                    in: record
                ));
            }
            let kind = MonitorPropertyKind(record.read_u32());
            let data = record.read_slice(property_size - MONITOR_PROPERTY_HEADER_SIZE).to_vec();
            properties.push(MonitorProperty { kind, data });
        }

        Ok(Self { kind, key, properties })
    }
}

/// Set monitor configuration PDU: the client's monitors, in full or as changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetMonitorConfigurationPdu {
    /// Counts the set monitor configuration PDUs sent on the channel, starting at 1.
    pub sequence_number: u32,
    /// Whether the records describe changes since the previous PDU rather than every monitor.
    pub incremental: bool,
    pub records: Vec<MonitorRecord>,
}

impl SetMonitorConfigurationPdu {
    fn body_size(&self) -> usize {
        SET_MONITOR_CONFIGURATION_FIXED_SIZE + self.records.iter().map(MonitorRecord::size).sum::<usize>()
    }
}

/// Monitor configuration PDU.
///
/// Every PDU starts with a 32-bit length that counts the whole PDU, header included, and a 32-bit command
/// identifier.
/// See [the monitor configuration section of `PROTOCOL.md`][pdus].
///
/// [pdus]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdsext/PROTOCOL.md#monitor-configuration
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorConfigPdu {
    /// Client to server: the capability sets the client supports.
    CapsAdvertise { capability_sets: Vec<CapabilitySet> },
    /// Server to client: the capability set the server selected.
    CapsConfirm { capability_set: CapabilitySet },
    /// Client to server: the client's monitors.
    SetMonitorConfiguration(SetMonitorConfigurationPdu),
    /// Server to client: the server changed its monitor configuration.
    ///
    /// Windows App only logs the 32-bit values at offsets 8 and 12 of the PDU; the payload layout is not known.
    NotifyMonitorConfiguration { payload: Vec<u8> },
    /// Server to client: asks for a full set monitor configuration PDU.
    ///
    /// Windows App does not read the payload.
    RequestMonitorConfiguration { payload: Vec<u8> },
}

impl MonitorConfigPdu {
    const NAME: &'static str = "RDPCFG_PDU";

    fn command_id(&self) -> u32 {
        match self {
            Self::CapsAdvertise { .. } => CMDID_CAPS_ADVERTISE,
            Self::CapsConfirm { .. } => CMDID_CAPS_CONFIRM,
            Self::SetMonitorConfiguration(_) => CMDID_SET_MONITOR_CONFIGURATION,
            Self::NotifyMonitorConfiguration { .. } => CMDID_NOTIFY_MONITOR_CONFIGURATION,
            Self::RequestMonitorConfiguration { .. } => CMDID_REQUEST_MONITOR_CONFIGURATION,
        }
    }

    fn body_size(&self) -> usize {
        match self {
            Self::CapsAdvertise { capability_sets } => capability_sets.iter().map(CapabilitySet::size).sum(),
            Self::CapsConfirm { capability_set } => capability_set.size(),
            Self::SetMonitorConfiguration(pdu) => pdu.body_size(),
            Self::NotifyMonitorConfiguration { payload } | Self::RequestMonitorConfiguration { payload } => {
                payload.len()
            }
        }
    }
}

impl Encode for MonitorConfigPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u32(cast_length!("pduLength", self.size())?);
        dst.write_u32(self.command_id());
        match self {
            Self::CapsAdvertise { capability_sets } => {
                for set in capability_sets {
                    set.encode(dst)?;
                }
            }
            Self::CapsConfirm { capability_set } => capability_set.encode(dst)?,
            Self::SetMonitorConfiguration(pdu) => {
                dst.write_u32(pdu.sequence_number);
                dst.write_u32(u32::from(pdu.incremental));
                for record in &pdu.records {
                    record.encode(dst)?;
                }
            }
            Self::NotifyMonitorConfiguration { payload } | Self::RequestMonitorConfiguration { payload } => {
                dst.write_slice(payload);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        HEADER_SIZE + self.body_size()
    }
}

impl<'de> Decode<'de> for MonitorConfigPdu {
    /// Decodes one PDU and consumes exactly `pduLength` bytes.
    ///
    /// Like Windows App, the decoder checks the notify and request PDUs against a minimum length.
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(in: src, size: HEADER_SIZE);
        let pdu_length = usize::try_from(src.read_u32()).unwrap_or(usize::MAX);
        let command_id = src.read_u32();
        if !(HEADER_SIZE <= pdu_length && pdu_length - HEADER_SIZE <= src.len()) {
            return Err(invalid_field_err!(
                "pduLength",
                "monitor configuration PDU length does not fit its payload",
                in: src
            ));
        }
        let mut body = ReadCursor::new(src.read_slice(pdu_length - HEADER_SIZE));

        let pdu = match command_id {
            CMDID_CAPS_ADVERTISE => {
                let mut capability_sets = Vec::new();
                while !body.is_empty() {
                    capability_sets.push(CapabilitySet::decode(&mut body)?);
                }
                Self::CapsAdvertise { capability_sets }
            }
            CMDID_CAPS_CONFIRM => Self::CapsConfirm {
                capability_set: CapabilitySet::decode(&mut body)?,
            },
            CMDID_SET_MONITOR_CONFIGURATION => {
                ensure_size!(in: body, size: SET_MONITOR_CONFIGURATION_FIXED_SIZE);
                let sequence_number = body.read_u32();
                let incremental = body.read_u32() != 0;
                let mut records = Vec::new();
                while !body.is_empty() {
                    records.push(MonitorRecord::decode(&mut body)?);
                }
                Self::SetMonitorConfiguration(SetMonitorConfigurationPdu {
                    sequence_number,
                    incremental,
                    records,
                })
            }
            CMDID_NOTIFY_MONITOR_CONFIGURATION | CMDID_REQUEST_MONITOR_CONFIGURATION => {
                let (min_length, field) = if command_id == CMDID_NOTIFY_MONITOR_CONFIGURATION {
                    (NOTIFY_MIN_PDU_LENGTH, "notify monitor configuration PDU is too short")
                } else {
                    (REQUEST_MIN_PDU_LENGTH, "request monitor configuration PDU is too short")
                };
                if pdu_length < min_length {
                    return Err(invalid_field_err!("pduLength", field, in: src));
                }
                let payload = body.read_remaining().to_vec();
                if command_id == CMDID_NOTIFY_MONITOR_CONFIGURATION {
                    Self::NotifyMonitorConfiguration { payload }
                } else {
                    Self::RequestMonitorConfiguration { payload }
                }
            }
            _ => {
                return Err(invalid_field_err!(
                    "cmdId",
                    "unknown monitor configuration command",
                    in: src
                ));
            }
        };

        Ok(pdu)
    }
}

impl DvcEncode for MonitorConfigPdu {}
