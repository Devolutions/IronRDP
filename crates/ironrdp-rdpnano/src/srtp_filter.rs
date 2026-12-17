//! SRTP filter of the Nano stack, which takes the RTP filter's place when the stack description carries SRTP master
//! keys.
//!
//! Each direction has its own context, and the client always turns on resequencing: the sender numbers its packets
//! with a 48-bit counter of its own, puts the counter's low 16 bits in the RTP sequence number, and carries the
//! original sequence number in 2 encrypted bytes after the payload.
//! The HMAC-SHA1 tag authenticates a roll-over counter that is one less than RFC 3711's whenever the low 16 bits of the
//! index are 0.
//! The receiver also takes SRTCP in the layouts of RFC 3711 and RFC 7714, as the client does; the client's sender has no
//! SRTCP path.
//! See [SRTP packet layout] for the layout.
//!
//! [SRTP packet layout]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#srtp-packet-layout

use alloc::vec::Vec;
use core::fmt;

use ironrdp_srtp::{SrtcpReceiver, SrtpError, SrtpPacketCipher, SrtpProfile};

use crate::rtp;

// UNTESTED: interoperation with the Windows App client or a session host; no packet either protected was captured, so
// the tests pin the reading of `rdpnanoTransport.dll` 3.2611.21002 in PROTOCOL.md, and a misread offset, byte order or
// counter rule there would pass them.

/// The filter encrypts from this byte whatever the RTP header carries.
const ENCRYPT_FROM: usize = 12;
/// Length of the original RTP sequence number appended after the payload.
const TRAILER_LEN: usize = 2;
const INDEX_LIMIT: u64 = 1 << 48;
const REPLAY_WINDOW_LEN: u64 = 64;

/// `SRTP.KeystreamMode` of a stack description.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeystreamMode {
    /// No encryption, which the client refuses.
    Null,
    /// AES counter mode, the default.
    CounterMode,
    /// AES f8 mode, which the client refuses.
    F8,
    /// AES-GCM, spelled `GaloisGounterMode` by the client.
    GaloisCounterMode,
}

impl KeystreamMode {
    /// The mode with this property value.
    pub fn from_value(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Null),
            1 => Some(Self::CounterMode),
            2 => Some(Self::F8),
            3 => Some(Self::GaloisCounterMode),
            _ => None,
        }
    }
}

/// `SRTP.AuthenticationMode` of a stack description.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthenticationMode {
    /// No authentication tag besides the AEAD tag of GCM.
    None,
    /// An HMAC-SHA1 tag truncated to 10 bytes.
    HmacSha1,
}

impl AuthenticationMode {
    /// The mode with this property value.
    pub fn from_value(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::HmacSha1),
            _ => None,
        }
    }
}

/// The SRTP profile of a filter with these modes and a master key of `master_key_len` bytes.
///
/// Counter mode with HMAC-SHA1 and a 16-byte key is `AES128_CM_HMAC_SHA1_80`, and GCM without HMAC-SHA1 is
/// `AEAD_AES_128_GCM` or `AEAD_AES_256_GCM` by key length.
///
/// # Errors
///
/// Fails with [`SrtpFilterError::UnsupportedMode`] for any other combination.
/// The client itself refuses the null and f8 keystreams and counter mode without authentication.
/// It accepts GCM with an HMAC-SHA1 tag after the AEAD tag, and counter mode with other key lengths, which this filter
/// does not implement.
pub fn profile_for_modes(
    keystream: KeystreamMode,
    authentication: AuthenticationMode,
    master_key_len: usize,
) -> Result<SrtpProfile, SrtpFilterError> {
    let profile = match (keystream, authentication) {
        (KeystreamMode::CounterMode, AuthenticationMode::HmacSha1) => SrtpProfile::Aes128CmHmacSha1_80,
        // UNTESTED: that the client derives GCM session keys from its 12-byte master salt as libsrtp does, padded with
        // zeros; the note records the derivation labels, not the padding.
        (KeystreamMode::GaloisCounterMode, AuthenticationMode::None) if master_key_len == 32 => {
            SrtpProfile::AeadAes256Gcm
        }
        (KeystreamMode::GaloisCounterMode, AuthenticationMode::None) => SrtpProfile::AeadAes128Gcm,
        _ => return Err(SrtpFilterError::UnsupportedMode),
    };
    if profile.master_key_len() != master_key_len {
        return Err(SrtpFilterError::UnsupportedMode);
    }
    Ok(profile)
}

/// Error of the SRTP filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SrtpFilterError {
    /// Keying, truncation, authentication or replay error.
    Srtp(SrtpError),
    /// The datagram is RTCP: the sender has no SRTCP path, as in the client, and the receiver takes RTCP only through
    /// [`SrtpFilterReceiver::unprotect_rtcp`].
    Rtcp,
    /// The datagram given to [`SrtpFilterReceiver::unprotect_rtcp`] is not RTCP.
    NotRtcp,
    /// The keystream and authentication modes have no implemented profile.
    UnsupportedMode,
    /// The 48-bit send counter is used up; sending more would reuse keystream.
    IndexExhausted,
}

impl fmt::Display for SrtpFilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Srtp(error) => write!(f, "{error}"),
            Self::Rtcp => f.write_str("RTCP datagram on the SRTP path"),
            Self::NotRtcp => f.write_str("not an SRTCP datagram"),
            Self::UnsupportedMode => f.write_str("unsupported SRTP keystream and authentication modes"),
            Self::IndexExhausted => f.write_str("SRTP send counter exhausted"),
        }
    }
}

impl core::error::Error for SrtpFilterError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Srtp(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SrtpError> for SrtpFilterError {
    fn from(error: SrtpError) -> Self {
        Self::Srtp(error)
    }
}

/// The roll-over counter the HMAC-SHA1 tag authenticates after the packet.
///
/// It is the index shifted right by 16, minus 1 when the low 16 bits of the index are 0, where RFC 3711 subtracts
/// nothing; the first packet, at index 0, authenticates `0xFFFF_FFFF`.
pub fn authenticated_roc(index: u64) -> u32 {
    let [_, _, r0, r1, r2, r3, s0, s1] = index.to_be_bytes();
    let roc = u32::from_be_bytes([r0, r1, r2, r3]);
    if u16::from_be_bytes([s0, s1]) == 0 {
        roc.wrapping_sub(1)
    } else {
        roc
    }
}

/// Send context of the SRTP filter, keyed with this endpoint's master key.
pub struct SrtpFilterSender {
    cipher: SrtpPacketCipher,
    next_index: u64,
    connection_id: Option<u16>,
}

impl fmt::Debug for SrtpFilterSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpFilterSender")
            .field("next_index", &self.next_index)
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

impl SrtpFilterSender {
    /// Builds the context of `profile` from the outgoing master key and master salt, with a send counter at 0 as in
    /// the client.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn new(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpFilterError> {
        Ok(Self {
            cipher: SrtpPacketCipher::with_master_key(profile, master_key, master_salt)?,
            next_index: 0,
            connection_id: None,
        })
    }

    /// Writes `connection_id` into the high 16 bits of the SSRC of every packet, as the client does with the stack
    /// description's `ServerConnectionId`.
    #[must_use]
    pub fn with_connection_id(mut self, connection_id: u16) -> Self {
        self.connection_id = Some(connection_id);
        self
    }

    /// Starts the send counter at `index` instead of 0, to resume a context.
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpFilterError::IndexExhausted`] when `index` does not fit in 48 bits.
    pub fn starting_at(mut self, index: u64) -> Result<Self, SrtpFilterError> {
        if INDEX_LIMIT <= index {
            return Err(SrtpFilterError::IndexExhausted);
        }
        self.next_index = index;
        Ok(self)
    }

    /// Protects one RTP datagram: the original sequence number is appended after the payload, the header carries the
    /// low 16 bits of the send counter, everything from byte 12 is encrypted, and the tag follows.
    ///
    /// # Errors
    ///
    /// Fails on a datagram shorter than the RTP fixed header, on RTCP, and once the send counter is used up.
    pub fn protect(&mut self, datagram: &[u8]) -> Result<Vec<u8>, SrtpFilterError> {
        if datagram.len() < ENCRYPT_FROM {
            return Err(SrtpError::Truncated.into());
        }
        // The receiving filter would take such a datagram for SRTCP.
        if rtp::is_rtcp(datagram) {
            return Err(SrtpFilterError::Rtcp);
        }
        let index = self.next_index;
        if INDEX_LIMIT <= index {
            return Err(SrtpFilterError::IndexExhausted);
        }

        let mut packet = Vec::with_capacity(datagram.len() + TRAILER_LEN + self.cipher.tag_len());
        packet.extend_from_slice(datagram);
        if let Some(connection_id) = self.connection_id {
            packet[8..10].copy_from_slice(&connection_id.to_be_bytes());
        }
        let original = u16::from_be_bytes([packet[2], packet[3]]);
        packet.extend_from_slice(&original.to_le_bytes());
        let [.., s0, s1] = index.to_be_bytes();
        packet[2..4].copy_from_slice(&[s0, s1]);
        // UNTESTED: the client builds the IV's SSRC from the connection and channel IDs of the packet's descriptor,
        // which this reading assumes are the ones its header carries; no captured packet confirms it.
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);

        let protected = self
            .cipher
            .protect(&packet, ENCRYPT_FROM, ssrc, index, authenticated_roc(index))?;
        self.next_index = index + 1;
        Ok(protected)
    }
}

/// Receive context of the SRTP filter, keyed with the peer's master key.
///
/// It estimates each packet's index from the sequence number as RFC 3711 does and keeps a 64-packet replay window.
/// Only a packet that authenticates moves the highest index or the window; the client moves its estimate before the
/// tag check.
pub struct SrtpFilterReceiver {
    cipher: SrtpPacketCipher,
    highest: u64,
    /// Bit `n` is set when the packet `n` behind the highest index was received.
    window: u64,
    rtcp: SrtcpReceiver,
}

impl fmt::Debug for SrtpFilterReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpFilterReceiver")
            .field("highest", &self.highest)
            .finish_non_exhaustive()
    }
}

impl SrtpFilterReceiver {
    /// Builds the context of `profile` from the incoming master key and master salt, expecting the peer's counter to
    /// start at 0 as in the client.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn new(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpFilterError> {
        Ok(Self {
            cipher: SrtpPacketCipher::with_master_key(profile, master_key, master_salt)?,
            highest: 0,
            window: 0,
            rtcp: SrtcpReceiver::with_master_key(profile, master_key, master_salt)?,
        })
    }

    /// Expects the peer's counter to start at `index` instead of 0, to resume a context.
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpFilterError::IndexExhausted`] when `index` does not fit in 48 bits.
    pub fn starting_at(mut self, index: u64) -> Result<Self, SrtpFilterError> {
        if INDEX_LIMIT <= index {
            return Err(SrtpFilterError::IndexExhausted);
        }
        self.highest = index;
        self.window = 0;
        Ok(self)
    }

    /// Authenticates, replay-checks and decrypts one datagram, returning the RTP datagram with its original sequence
    /// number and without the trailer.
    ///
    /// # Errors
    ///
    /// Fails on RTCP, a datagram too short for the header, trailer and tag, a replay, or a tag mismatch.
    pub fn unprotect(&mut self, datagram: &[u8]) -> Result<Vec<u8>, SrtpFilterError> {
        if rtp::is_rtcp(datagram) {
            return Err(SrtpFilterError::Rtcp);
        }
        if datagram.len() < ENCRYPT_FROM + TRAILER_LEN + self.cipher.tag_len() {
            return Err(SrtpError::Truncated.into());
        }

        let seq = u16::from_be_bytes([datagram[2], datagram[3]]);
        let ssrc = u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
        let index = self.estimate_index(seq);
        if index <= self.highest {
            let behind = self.highest - index;
            if REPLAY_WINDOW_LEN <= behind || self.window & (1 << behind) != 0 {
                return Err(SrtpError::Replay.into());
            }
        }

        let mut packet = self
            .cipher
            .unprotect(datagram, ENCRYPT_FROM, ssrc, index, authenticated_roc(index))?;

        if self.highest < index {
            let shift = index - self.highest;
            self.window = if REPLAY_WINDOW_LEN <= shift {
                1
            } else {
                (self.window << shift) | 1
            };
            self.highest = index;
        } else {
            self.window |= 1 << (self.highest - index);
        }

        let trailer_at = packet.len() - TRAILER_LEN;
        let original = u16::from_le_bytes([packet[trailer_at], packet[trailer_at + 1]]);
        packet.truncate(trailer_at);
        packet[2..4].copy_from_slice(&original.to_be_bytes());
        Ok(packet)
    }

    /// Authenticates, replay-checks and decrypts one SRTCP datagram, returning the RTCP compound packet.
    ///
    /// The session keys come from the SRTCP labels 3, 4 and 5.
    /// In counter mode the packet is followed by the `E` flag and 31-bit SRTCP index, then the 10-byte tag ([RFC 3711]
    /// section 3.4); in GCM the packet and its AEAD tag are followed by the `E` flag and index ([RFC 7714] section 9).
    /// The replay window is kept per sender SSRC, where the client keeps one for all of them.
    ///
    /// [`NanoConnection`](crate::NanoConnection) drops RTCP, protected or not, before checking its tag, since none of its
    /// layers reads RTCP, and it does not give out its receiver.
    /// Reading SRTCP next to a protected connection therefore takes a receiver of its own, built from the same master
    /// keys, whose SRTCP replay windows are its own.
    ///
    /// # Errors
    ///
    /// Fails on a datagram that is not RTCP, is too short, does not authenticate or is a replay, and on a new sender
    /// SSRC once [`MAX_STREAMS`](ironrdp_srtp::MAX_STREAMS) are tracked.
    /// GCM without the `E` flag fails as well, where the client accepts it without checking the tag.
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.4
    /// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-9
    pub fn unprotect_rtcp(&mut self, datagram: &[u8]) -> Result<Vec<u8>, SrtpFilterError> {
        if !rtp::is_rtcp(datagram) {
            return Err(SrtpFilterError::NotRtcp);
        }
        Ok(self.rtcp.unprotect(datagram)?)
    }

    /// Estimates the index of a packet from its sequence number and the highest index ([RFC 3711] appendix A).
    ///
    /// INVARIANT: the returned roll-over counter is at most `u32::MAX`.
    /// At 0, a sequence number more than half the space ahead is ahead, not behind.
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#appendix-A
    fn estimate_index(&self, seq: u16) -> u64 {
        let roc = self.highest >> 16;
        let s_l = self.highest & 0xFFFF;
        let seq = u64::from(seq);
        let roc = if s_l < 0x8000 {
            if s_l + 0x8000 < seq { roc.saturating_sub(1) } else { roc }
        } else if seq < s_l - 0x8000 {
            (roc + 1).min(u64::from(u32::MAX))
        } else {
            roc
        };
        (roc << 16) | seq
    }
}
