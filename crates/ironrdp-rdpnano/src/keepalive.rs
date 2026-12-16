//! UDP keepalive filter (payload type 101).
//!
//! Each side sends a keepalive every interval and reports the largest payload it received from the peer, which the
//! peer uses as MTU feedback; a keepalive padded beyond its minimum size therefore also probes the path MTU.
//! See [`PROTOCOL.md`] for the layout.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#keepalive

use ironrdp_core::{
    Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err,
};

const BASE_SIZE: usize = 4 /* maxRecvSize */ + 4 /* flags */;
const TIMING_SIZE: usize = 8 /* intervalMs */ + 8 /* disconnectTimeoutMs */;
const MTU_SIZE: usize = 4 /* mtuFrequency */ + 4 /* mtuProbeFrequency */ + 8 /* mtuTimeoutMs */;

/// Flag bit announcing a [`KeepAliveTiming`] block.
pub const FLAG_TIMING: u32 = 0x1;

/// Flag bit acknowledging a keepalive that carried [`FLAG_TIMING`]; the receiver re-arms its timeout.
pub const FLAG_ACK: u32 = 0x2;

/// Flag bit announcing that the sender closes the transport.
pub const FLAG_CLOSE: u32 = 0x4;

/// Flag bit announcing a [`KeepAliveMtu`] block; honored only with [`FLAG_TIMING`].
pub const FLAG_MTU: u32 = 0x8;

/// Flag bit sent with [`FLAG_ACK`] when the acknowledged keepalive carried [`FLAG_MTU`]; it enables small keepalives.
pub const FLAG_SMALL_KEEPALIVE_ACK: u32 = 0x10;

/// Timing block present when the flags carry [`FLAG_TIMING`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepAliveTiming {
    /// The sender's keepalive interval in milliseconds.
    pub interval_ms: u64,
    /// The silence in milliseconds after which the sender closes the transport; the sender picks it from two
    /// configured timeouts, depending on whether a grace period is still running.
    pub disconnect_timeout_ms: u64,
}

/// MTU probing block present when the flags carry both [`FLAG_TIMING`] and [`FLAG_MTU`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepAliveMtu {
    /// How often, in keepalives, the sender re-probes the MTU.
    pub mtu_frequency: u32,
    /// How often, in keepalives, the sender pads a keepalive to probe a larger MTU.
    pub mtu_probe_frequency: u32,
    /// MTU probe timeout in milliseconds.
    pub mtu_timeout_ms: u64,
}

/// Keepalive PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepAlivePdu {
    /// Largest payload size received from the peer; a legacy peer closes on `0xFFFF_FFFF`.
    pub max_received_size: u32,
    /// Flags; bits other than [`FLAG_TIMING`] and [`FLAG_MTU`] are carried as received.
    pub flags: u32,
    /// INVARIANT: present exactly when `flags` carries [`FLAG_TIMING`].
    pub timing: Option<KeepAliveTiming>,
    /// INVARIANT: present exactly when `flags` carries both [`FLAG_TIMING`] and [`FLAG_MTU`].
    pub mtu: Option<KeepAliveMtu>,
    /// Total size including the trailing zero padding; never smaller than the minimum the flags require.
    pub padded_size: usize,
}

impl KeepAlivePdu {
    /// Builds a keepalive with no optional block and no padding.
    pub fn new(max_received_size: u32) -> Self {
        Self {
            max_received_size,
            flags: 0,
            timing: None,
            mtu: None,
            padded_size: BASE_SIZE,
        }
    }

    /// Minimum size the flags require: 8, 24 or 40 bytes.
    pub fn minimum_size(flags: u32) -> usize {
        if flags & FLAG_TIMING == 0 {
            BASE_SIZE
        } else if flags & FLAG_MTU == 0 {
            BASE_SIZE + TIMING_SIZE
        } else {
            BASE_SIZE + TIMING_SIZE + MTU_SIZE
        }
    }
}

impl Encode for KeepAlivePdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        let has_timing = self.flags & FLAG_TIMING != 0;
        let has_mtu = has_timing && self.flags & FLAG_MTU != 0;
        if has_timing != self.timing.is_some() {
            return Err(invalid_field_err!("timing", "does not match the flags", in: dst));
        }
        if has_mtu != self.mtu.is_some() {
            return Err(invalid_field_err!("mtu", "does not match the flags", in: dst));
        }

        ensure_size!(in: dst, size: self.size());
        dst.write_u32(self.max_received_size);
        dst.write_u32(self.flags);
        if let Some(timing) = &self.timing {
            dst.write_u64(timing.interval_ms);
            dst.write_u64(timing.disconnect_timeout_ms);
        }
        if let Some(mtu) = &self.mtu {
            dst.write_u32(mtu.mtu_frequency);
            dst.write_u32(mtu.mtu_probe_frequency);
            dst.write_u64(mtu.mtu_timeout_ms);
        }
        for _ in Self::minimum_size(self.flags)..self.size() {
            dst.write_u8(0);
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "KeepAlivePdu"
    }

    fn size(&self) -> usize {
        self.padded_size.max(Self::minimum_size(self.flags))
    }
}

impl<'de> Decode<'de> for KeepAlivePdu {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let padded_size = src.len();
        ensure_size!(in: src, size: BASE_SIZE);
        let max_received_size = src.read_u32();
        let flags = src.read_u32();

        ensure_size!(in: src, size: Self::minimum_size(flags) - BASE_SIZE);
        let timing = (flags & FLAG_TIMING != 0).then(|| KeepAliveTiming {
            interval_ms: src.read_u64(),
            disconnect_timeout_ms: src.read_u64(),
        });
        let mtu = (timing.is_some() && flags & FLAG_MTU != 0).then(|| KeepAliveMtu {
            mtu_frequency: src.read_u32(),
            mtu_probe_frequency: src.read_u32(),
            mtu_timeout_ms: src.read_u64(),
        });

        // The padding is not inspected.
        src.advance(src.len());

        Ok(Self {
            max_received_size,
            flags,
            timing,
            mtu,
            padded_size,
        })
    }
}
