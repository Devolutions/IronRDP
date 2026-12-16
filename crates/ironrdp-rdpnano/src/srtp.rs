//! SRTP protection of RTP packets ([RFC 3711], with AES-GCM from [RFC 7714]).
//!
//! The Nano SRTP filter derives its session keys from master keys handed to it by the stack description, encrypts
//! with AES counter mode (authenticated with HMAC-SHA1) or AES-GCM, and does not support the F8 mode.
//! See [`PROTOCOL.md`] for what was recovered and what was not.
//!
//! [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711
//! [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-rdpnano/PROTOCOL.md#srtp

use alloc::vec::Vec;
use core::fmt;

use aes::Aes128;
use aes::cipher::{KeyIvInit as _, StreamCipher as _};
use aes_gcm::aead::{AeadInPlace as _, KeyInit as _};
use hmac::{Hmac, Mac as _};
use sha1::Sha1;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

/// Size of an AES-128 key.
pub const KEY_SIZE: usize = 16;
/// Size of the master salt in counter mode.
pub const COUNTER_MODE_SALT_SIZE: usize = 14;
/// Size of the master salt in GCM mode.
pub const GCM_SALT_SIZE: usize = 12;
/// Size of the HMAC-SHA1 authentication key.
pub const AUTH_KEY_SIZE: usize = 20;
/// Size of the AES-GCM tag.
pub const GCM_TAG_SIZE: usize = 16;

const LABEL_ENCRYPTION: u8 = 0;
const LABEL_AUTHENTICATION: u8 = 1;
const LABEL_SALT: u8 = 2;
const RTP_FIXED_HEADER_SIZE: usize = 12;
const REPLAY_WINDOW_SIZE: u64 = 64;

/// Keystream mode, named `CounterMode` and `GaloisGounterMode` in the `SRTP.KeystreamMode` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeystreamMode {
    /// AES counter mode, authenticated with HMAC-SHA1.
    CounterMode,
    /// AES-GCM; the tag authenticates the packet.
    GaloisCounterMode,
}

impl KeystreamMode {
    fn salt_size(self) -> usize {
        match self {
            Self::CounterMode => COUNTER_MODE_SALT_SIZE,
            Self::GaloisCounterMode => GCM_SALT_SIZE,
        }
    }
}

/// Master key and salt of one direction.
#[derive(Clone, PartialEq, Eq)]
pub struct SrtpMasterKeys {
    pub key: [u8; KEY_SIZE],
    /// 14 bytes in counter mode, 12 bytes in GCM mode.
    pub salt: Vec<u8>,
}

impl fmt::Debug for SrtpMasterKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpMasterKeys").finish_non_exhaustive()
    }
}

/// Error of the SRTP context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpError {
    /// The master salt does not have the size the keystream mode needs.
    InvalidSaltSize,
    /// Counter mode was asked for without an authentication tag, which would leave packets unauthenticated.
    MissingAuthTag,
    /// The packet is too short to hold an RTP header, or the authentication tag.
    PacketTooShort,
    /// The authentication tag does not match.
    AuthenticationFailed,
    /// The packet was already received, or is older than the replay window.
    Replayed,
}

impl fmt::Display for SrtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidSaltSize => "master salt size does not match the keystream mode",
            Self::MissingAuthTag => "counter mode needs an authentication tag",
            Self::PacketTooShort => "packet too short",
            Self::AuthenticationFailed => "packet signature mismatch",
            Self::Replayed => "duplicate packet detected",
        };
        f.write_str(text)
    }
}

impl core::error::Error for SrtpError {}

/// Runs the RFC 3711 key derivation (section 4.3, key derivation rate 0) for one label.
pub fn derive_session_key(master: &SrtpMasterKeys, label: u8, out: &mut [u8]) {
    // The master salt occupies the first 14 bytes of the AES-CM input block; GCM's 12-byte salt is padded with zeros.
    let mut iv = [0u8; 16];
    let salt_len = master.salt.len().min(COUNTER_MODE_SALT_SIZE);
    iv[..salt_len].copy_from_slice(&master.salt[..salt_len]);
    iv[7] ^= label;
    out.fill(0);
    let mut cipher = Aes128Ctr::new(&master.key.into(), &iv.into());
    cipher.apply_keystream(out);
}

#[derive(Clone)]
struct SessionKeys {
    encryption: [u8; KEY_SIZE],
    salt: [u8; COUNTER_MODE_SALT_SIZE],
    authentication: [u8; AUTH_KEY_SIZE],
}

impl SessionKeys {
    fn derive(master: &SrtpMasterKeys, mode: KeystreamMode) -> Self {
        let mut encryption = [0; KEY_SIZE];
        derive_session_key(master, LABEL_ENCRYPTION, &mut encryption);
        let mut salt = [0; COUNTER_MODE_SALT_SIZE];
        derive_session_key(master, LABEL_SALT, &mut salt[..mode.salt_size()]);
        let mut authentication = [0; AUTH_KEY_SIZE];
        derive_session_key(master, LABEL_AUTHENTICATION, &mut authentication);
        Self {
            encryption,
            salt,
            authentication,
        }
    }
}

/// Builds the AES-CM IV: the session salt XOR the SSRC at bit 64 XOR the packet index at bit 16 (RFC 3711 4.1.1).
pub fn counter_mode_iv(salt: &[u8; COUNTER_MODE_SALT_SIZE], ssrc: u32, index: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..COUNTER_MODE_SALT_SIZE].copy_from_slice(salt);
    for (dst, src) in iv[4..8].iter_mut().zip(ssrc.to_be_bytes()) {
        *dst ^= src;
    }
    for (dst, src) in iv[6..14].iter_mut().zip(index.to_be_bytes()) {
        *dst ^= src;
    }
    iv
}

/// Builds the AES-GCM IV: the session salt XOR `00 00 || SSRC || ROC || SEQ` (RFC 7714 8.1).
pub fn gcm_iv(salt: &[u8], ssrc: u32, index: u64) -> [u8; GCM_SALT_SIZE] {
    let mut iv = [0u8; GCM_SALT_SIZE];
    iv.copy_from_slice(&salt[..GCM_SALT_SIZE]);
    for (dst, src) in iv[2..6].iter_mut().zip(ssrc.to_be_bytes()) {
        *dst ^= src;
    }
    for (dst, src) in iv[4..12].iter_mut().zip(index.to_be_bytes()) {
        *dst ^= src;
    }
    iv
}

fn rtp_header_len(packet: &[u8]) -> Result<usize, SrtpError> {
    let first = *packet.first().ok_or(SrtpError::PacketTooShort)?;
    let csrc_count = usize::from(first & 0x0F);
    let mut len = RTP_FIXED_HEADER_SIZE + 4 * csrc_count;
    if first & 0x10 != 0 {
        let words = packet.get(len + 2..len + 4).ok_or(SrtpError::PacketTooShort)?;
        len += 4 + 4 * usize::from(u16::from_be_bytes([words[0], words[1]]));
    }
    if packet.len() < len {
        return Err(SrtpError::PacketTooShort);
    }
    Ok(len)
}

fn sequence_and_ssrc(packet: &[u8]) -> (u16, u32) {
    let sequence = u16::from_be_bytes([packet[2], packet[3]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    (sequence, ssrc)
}

/// SRTP context of one direction of one SSRC.
pub struct SrtpContext {
    mode: KeystreamMode,
    keys: SessionKeys,
    auth_tag_len: usize,
    rollover_counter: u32,
    highest_sequence: Option<u16>,
    replay_window: u64,
}

impl fmt::Debug for SrtpContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpContext")
            .field("mode", &self.mode)
            .field("auth_tag_len", &self.auth_tag_len)
            .field("rollover_counter", &self.rollover_counter)
            .finish_non_exhaustive()
    }
}

impl SrtpContext {
    /// Creates a context; `auth_tag_len` is the HMAC-SHA1 tag size in counter mode (10 for `HMAC_SHA1_80`) and is
    /// ignored in GCM mode, whose 16-byte tag authenticates the packet.
    ///
    /// # Errors
    ///
    /// Fails when the salt does not fit the mode, or when counter mode gets a zero `auth_tag_len`.
    pub fn new(master: &SrtpMasterKeys, mode: KeystreamMode, auth_tag_len: usize) -> Result<Self, SrtpError> {
        if master.salt.len() != mode.salt_size() {
            return Err(SrtpError::InvalidSaltSize);
        }
        Self::with_keys(SessionKeys::derive(master, mode), mode, auth_tag_len)
    }

    /// Creates a context from session keys that were already derived, as the RFC 3711 and RFC 7714 test vectors give
    /// them.
    ///
    /// `salt` is the session salt: 14 bytes in counter mode, 12 in GCM mode.
    /// `authentication` is the HMAC-SHA1 key, unused in GCM mode.
    ///
    /// # Errors
    ///
    /// Fails when the salt does not fit the mode, or when counter mode gets a zero `auth_tag_len`.
    pub fn from_session_keys(
        encryption: [u8; KEY_SIZE],
        salt: &[u8],
        authentication: [u8; AUTH_KEY_SIZE],
        mode: KeystreamMode,
        auth_tag_len: usize,
    ) -> Result<Self, SrtpError> {
        if salt.len() != mode.salt_size() {
            return Err(SrtpError::InvalidSaltSize);
        }
        let mut padded_salt = [0; COUNTER_MODE_SALT_SIZE];
        padded_salt[..salt.len()].copy_from_slice(salt);
        let keys = SessionKeys {
            encryption,
            salt: padded_salt,
            authentication,
        };
        Self::with_keys(keys, mode, auth_tag_len)
    }

    fn with_keys(keys: SessionKeys, mode: KeystreamMode, auth_tag_len: usize) -> Result<Self, SrtpError> {
        if mode == KeystreamMode::CounterMode && auth_tag_len == 0 {
            return Err(SrtpError::MissingAuthTag);
        }
        Ok(Self {
            mode,
            keys,
            auth_tag_len: auth_tag_len.min(AUTH_KEY_SIZE),
            rollover_counter: 0,
            highest_sequence: None,
            replay_window: 0,
        })
    }

    /// Bytes added to each packet.
    pub fn overhead(&self) -> usize {
        match self.mode {
            KeystreamMode::CounterMode => self.auth_tag_len,
            KeystreamMode::GaloisCounterMode => GCM_TAG_SIZE,
        }
    }

    /// Protects an RTP packet sent with this context; the sender's rollover counter advances when the sequence number
    /// wraps.
    pub fn protect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet)?;
        let (sequence, ssrc) = sequence_and_ssrc(packet);
        if let Some(highest) = self.highest_sequence
            && sequence < highest
            && 0x8000 < highest - sequence
        {
            self.rollover_counter = self.rollover_counter.wrapping_add(1);
        }
        self.highest_sequence = Some(sequence);
        let index = (u64::from(self.rollover_counter) << 16) | u64::from(sequence);

        let mut out = Vec::with_capacity(packet.len() + self.overhead());
        out.extend_from_slice(packet);
        match self.mode {
            KeystreamMode::CounterMode => {
                let iv = counter_mode_iv(&self.keys.salt, ssrc, index);
                Aes128Ctr::new(&self.keys.encryption.into(), &iv.into()).apply_keystream(&mut out[header_len..]);
                let tag = self.auth_tag(&out, self.rollover_counter);
                out.extend_from_slice(&tag[..self.auth_tag_len]);
            }
            KeystreamMode::GaloisCounterMode => {
                let iv = gcm_iv(&self.keys.salt, ssrc, index);
                let (header, payload) = out.split_at_mut(header_len);
                let tag = aes_gcm::Aes128Gcm::new(&self.keys.encryption.into())
                    .encrypt_in_place_detached(&iv.into(), header, payload)
                    .map_err(|_| SrtpError::PacketTooShort)?;
                out.extend_from_slice(&tag);
            }
        }
        Ok(out)
    }

    /// Authenticates, decrypts and replay-checks an SRTP packet received with this context.
    pub fn unprotect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet)?;
        let body_len = packet
            .len()
            .checked_sub(header_len + self.overhead())
            .ok_or(SrtpError::PacketTooShort)?;
        let (sequence, ssrc) = sequence_and_ssrc(packet);
        let guessed_roc = self.estimate_rollover_counter(sequence);
        let index = (u64::from(guessed_roc) << 16) | u64::from(sequence);
        self.check_replay(index)?;

        let (protected, tag) = packet.split_at(header_len + body_len);
        let mut out = protected.to_vec();
        match self.mode {
            KeystreamMode::CounterMode => {
                let expected = self.auth_tag(protected, guessed_roc);
                if !constant_time_eq(&expected[..self.auth_tag_len], tag) {
                    return Err(SrtpError::AuthenticationFailed);
                }
                let iv = counter_mode_iv(&self.keys.salt, ssrc, index);
                Aes128Ctr::new(&self.keys.encryption.into(), &iv.into()).apply_keystream(&mut out[header_len..]);
            }
            KeystreamMode::GaloisCounterMode => {
                let iv = gcm_iv(&self.keys.salt, ssrc, index);
                let (header, payload) = out.split_at_mut(header_len);
                aes_gcm::Aes128Gcm::new(&self.keys.encryption.into())
                    .decrypt_in_place_detached(&iv.into(), header, payload, tag.into())
                    .map_err(|_| SrtpError::AuthenticationFailed)?;
            }
        }
        self.accept(index, guessed_roc, sequence);
        Ok(out)
    }

    fn auth_tag(&self, authenticated: &[u8], rollover_counter: u32) -> [u8; AUTH_KEY_SIZE] {
        let mut mac = <Hmac<Sha1> as hmac::Mac>::new_from_slice(&self.keys.authentication)
            .expect("HMAC accepts keys of any size");
        mac.update(authenticated);
        mac.update(&rollover_counter.to_be_bytes());
        mac.finalize().into_bytes().into()
    }

    // RFC 3711 section 3.3.1.
    fn estimate_rollover_counter(&self, sequence: u16) -> u32 {
        let Some(highest) = self.highest_sequence else {
            return self.rollover_counter;
        };
        if highest < 0x8000 {
            if highest < sequence && 0x8000 < sequence - highest {
                self.rollover_counter.wrapping_sub(1)
            } else {
                self.rollover_counter
            }
        } else if sequence < highest - 0x8000 {
            self.rollover_counter.wrapping_add(1)
        } else {
            self.rollover_counter
        }
    }

    fn highest_index(&self) -> Option<u64> {
        self.highest_sequence
            .map(|sequence| (u64::from(self.rollover_counter) << 16) | u64::from(sequence))
    }

    fn check_replay(&self, index: u64) -> Result<(), SrtpError> {
        let Some(highest) = self.highest_index() else {
            return Ok(());
        };
        if highest < index {
            return Ok(());
        }
        let age = highest - index;
        if REPLAY_WINDOW_SIZE <= age || self.replay_window & (1 << age) != 0 {
            return Err(SrtpError::Replayed);
        }
        Ok(())
    }

    fn accept(&mut self, index: u64, rollover_counter: u32, sequence: u16) {
        match self.highest_index() {
            Some(highest) if index <= highest => self.replay_window |= 1 << (highest - index),
            Some(highest) => {
                let shift = index - highest;
                self.replay_window = if REPLAY_WINDOW_SIZE <= shift {
                    1
                } else {
                    (self.replay_window << shift) | 1
                };
                self.rollover_counter = rollover_counter;
                self.highest_sequence = Some(sequence);
            }
            None => {
                self.replay_window = 1;
                self.rollover_counter = rollover_counter;
                self.highest_sequence = Some(sequence);
            }
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
