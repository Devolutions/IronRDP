//! SRTP for the media channels ([RFC 3711], [RFC 7714]) keyed by DTLS-SRTP ([RFC 5764]).
//!
//! The media stack asks its DTLS layer for profile `SRTP_AES128_CM_HMAC_SHA1_80` or `SRTP_AEAD_AES_256_GCM`; both are
//! implemented.
//!
//! [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711
//! [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
//! [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714

use core::fmt;

use aes::cipher::{KeyInit as _, KeyIvInit as _, StreamCipher as _};
use aes::{Aes128, Aes256};
use aes_gcm::aead::AeadInPlace as _;
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use hmac::{Hmac, Mac};
use sha1::Sha1;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes256Ctr = ctr::Ctr128BE<Aes256>;

const CM_KEY_LEN: usize = 16;
const CM_SALT_LEN: usize = 14;
const AUTH_KEY_LEN: usize = 20;
const AUTH_TAG_LEN: usize = 10;
const GCM_KEY_LEN: usize = 32;
const GCM_SALT_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;
const FIXED_HEADER_LEN: usize = 12;

/// Length of the keying material exported for `SRTP_AES128_CM_HMAC_SHA1_80`: two master keys and two master salts.
pub const KEYING_MATERIAL_LEN: usize = SrtpProfile::Aes128CmHmacSha1_80.keying_material_len();

/// Most synchronization sources an [`SrtpReceiver`] or [`SrtcpReceiver`] tracks; packets of further sources are
/// refused with [`SrtpError::TooManyStreams`].
pub const MAX_STREAMS: usize = 16;

/// Exporter label of DTLS-SRTP ([RFC 5764] section 4.2).
///
/// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
pub const EXPORTER_LABEL: &str = "EXTRACTOR-dtls_srtp";

/// A DTLS-SRTP protection profile this module implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpProfile {
    /// `SRTP_AES128_CM_HMAC_SHA1_80` (0x0001).
    Aes128CmHmacSha1_80,
    /// `SRTP_AEAD_AES_256_GCM` (0x0008).
    AeadAes256Gcm,
}

impl SrtpProfile {
    /// The profile with this IANA identifier, if implemented.
    pub fn from_id(id: u16) -> Option<Self> {
        match id {
            0x0001 => Some(Self::Aes128CmHmacSha1_80),
            0x0008 => Some(Self::AeadAes256Gcm),
            _ => None,
        }
    }

    /// The IANA identifier.
    pub const fn id(self) -> u16 {
        match self {
            Self::Aes128CmHmacSha1_80 => 0x0001,
            Self::AeadAes256Gcm => 0x0008,
        }
    }

    /// Length of the exported keying material: two master keys and two master salts.
    pub const fn keying_material_len(self) -> usize {
        let (key, salt) = self.master_lengths();
        2 * (key + salt)
    }

    const fn master_lengths(self) -> (usize, usize) {
        match self {
            Self::Aes128CmHmacSha1_80 => (CM_KEY_LEN, CM_SALT_LEN),
            Self::AeadAes256Gcm => (GCM_KEY_LEN, GCM_SALT_LEN),
        }
    }
}

/// Error raised while protecting or unprotecting an SRTP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpError {
    /// The keying material has the wrong length.
    KeyingMaterialLength,
    /// The packet is shorter than an RTP header and an authentication tag.
    Truncated,
    /// The packet is not RTP version 2.
    NotRtp,
    /// The authentication tag does not match.
    Authentication,
    /// The packet was already received.
    Replay,
    /// The packet comes from a new source while [`MAX_STREAMS`] sources are tracked.
    TooManyStreams,
}

impl fmt::Display for SrtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::KeyingMaterialLength => "DTLS-SRTP keying material has the wrong length",
            Self::Truncated => "SRTP packet is truncated",
            Self::NotRtp => "SRTP packet is not RTP version 2",
            Self::Authentication => "SRTP authentication tag mismatch",
            Self::Replay => "SRTP packet replayed",
            Self::TooManyStreams => "SRTP packet from one source too many",
        })
    }
}

impl core::error::Error for SrtpError {}

/// Which end of the DTLS handshake this endpoint was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsSide {
    Client,
    Server,
}

impl DtlsSide {
    fn peer(self) -> Self {
        match self {
            Self::Client => Self::Server,
            Self::Server => Self::Client,
        }
    }
}

/// Key derivation labels ([RFC 3711] section 4.3.2).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.3.2
#[derive(Clone, Copy)]
struct Labels {
    cipher: u8,
    auth: u8,
    salt: u8,
}

const SRTP_LABELS: Labels = Labels {
    cipher: 0,
    auth: 1,
    salt: 2,
};

const SRTCP_LABELS: Labels = Labels {
    cipher: 3,
    auth: 4,
    salt: 5,
};

/// Length of the SRTCP header left in the clear: the first RTCP header and the sender SSRC.
const SRTCP_HEADER_LEN: usize = 8;
/// Length of the `E` flag and SRTCP index.
const SRTCP_INDEX_LEN: usize = 4;
const SRTCP_ENCRYPTED: u32 = 0x8000_0000;
const SRTCP_INDEX_MASK: u32 = 0x7FFF_FFFF;

/// Session keys of one SRTP or SRTCP direction.
enum SessionKeys {
    Cm {
        cipher_key: [u8; CM_KEY_LEN],
        salt: [u8; CM_SALT_LEN],
        auth_key: [u8; AUTH_KEY_LEN],
    },
    Gcm {
        cipher: Box<Aes256Gcm>,
        salt: [u8; GCM_SALT_LEN],
    },
}

impl SessionKeys {
    /// Derives the session keys of `profile` from the write keys of `writer` in the keying material.
    ///
    /// The material is `client_key | server_key | client_salt | server_salt` ([RFC 5764] section 4.2).
    ///
    /// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
    fn from_keying_material(profile: SrtpProfile, material: &[u8], writer: DtlsSide) -> Result<Self, SrtpError> {
        Self::derive(profile, material, writer, SRTP_LABELS)
    }

    /// Derives the session keys with the key derivation labels of SRTP or SRTCP.
    fn derive(profile: SrtpProfile, material: &[u8], writer: DtlsSide, labels: Labels) -> Result<Self, SrtpError> {
        if material.len() != profile.keying_material_len() {
            return Err(SrtpError::KeyingMaterialLength);
        }
        let (key_len, salt_len) = profile.master_lengths();
        let (keys, salts) = material.split_at(2 * key_len);
        let (client_key, server_key) = keys.split_at(key_len);
        let (client_salt, server_salt) = salts.split_at(salt_len);
        let (key, salt) = match writer {
            DtlsSide::Client => (client_key, client_salt),
            DtlsSide::Server => (server_key, server_salt),
        };
        Ok(match profile {
            SrtpProfile::Aes128CmHmacSha1_80 => {
                let key: &[u8; CM_KEY_LEN] = key.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?;
                let salt: &[u8; CM_SALT_LEN] = salt.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?;
                let mut cipher_key = [0; CM_KEY_LEN];
                let mut auth_key = [0; AUTH_KEY_LEN];
                let mut session_salt = [0; CM_SALT_LEN];
                prf(key, salt, labels.cipher, &mut cipher_key)?;
                prf(key, salt, labels.auth, &mut auth_key)?;
                prf(key, salt, labels.salt, &mut session_salt)?;
                let salt = session_salt;
                Self::Cm {
                    cipher_key,
                    salt,
                    auth_key,
                }
            }
            SrtpProfile::AeadAes256Gcm => {
                // The SRTP key derivation takes a 112-bit salt; the 96-bit AEAD master salt fills its first octets
                // and the rest stays zero, as in the reference SRTP implementation.
                // UNTESTED: against the Windows App media stack.
                let mut padded_salt = [0; CM_SALT_LEN];
                padded_salt[..GCM_SALT_LEN].copy_from_slice(salt);
                let mut session_key = [0; GCM_KEY_LEN];
                let mut session_salt = [0; GCM_SALT_LEN];
                prf(key, &padded_salt, labels.cipher, &mut session_key)?;
                prf(key, &padded_salt, labels.salt, &mut session_salt)?;
                Self::gcm(&session_key, session_salt)
            }
        })
    }

    fn gcm(session_key: &[u8; GCM_KEY_LEN], salt: [u8; GCM_SALT_LEN]) -> Self {
        Self::Gcm {
            cipher: Box::new(Aes256Gcm::new(session_key.into())),
            salt,
        }
    }

    fn tag_len(&self) -> usize {
        match self {
            Self::Cm { .. } => AUTH_TAG_LEN,
            Self::Gcm { .. } => GCM_TAG_LEN,
        }
    }

    /// Encrypts the payload after `header_len` and appends the tag.
    fn protect(&self, packet: &mut Vec<u8>, header_len: usize, ssrc: u32, roc: u32, seq: u16) -> Result<(), SrtpError> {
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                cm_keystream(cipher_key, salt, ssrc, roc, seq, &mut packet[header_len..]);
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(auth_key).map_err(|_| SrtpError::Authentication)?;
                mac.update(packet);
                mac.update(&roc.to_be_bytes());
                let tag = mac.finalize().into_bytes();
                packet.extend_from_slice(&tag[..AUTH_TAG_LEN]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_iv(salt, ssrc, roc, seq);
                let (header, payload) = packet.split_at_mut(header_len);
                let tag = cipher
                    .encrypt_in_place_detached(Nonce::from_slice(&nonce), header, payload)
                    .map_err(|_| SrtpError::Truncated)?;
                packet.extend_from_slice(&tag);
            }
        }
        Ok(())
    }

    /// Checks the tag and decrypts the payload; `packet` is the RTP packet followed by the tag.
    fn unprotect(&self, packet: &[u8], header_len: usize, ssrc: u32, roc: u32, seq: u16) -> Result<Vec<u8>, SrtpError> {
        let (protected, tag) = packet.split_at(packet.len() - self.tag_len());
        let mut out = protected.to_vec();
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(auth_key).map_err(|_| SrtpError::Authentication)?;
                mac.update(protected);
                mac.update(&roc.to_be_bytes());
                mac.verify_truncated_left(tag).map_err(|_| SrtpError::Authentication)?;
                cm_keystream(cipher_key, salt, ssrc, roc, seq, &mut out[header_len..]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_iv(salt, ssrc, roc, seq);
                let (header, payload) = out.split_at_mut(header_len);
                cipher
                    .decrypt_in_place_detached(Nonce::from_slice(&nonce), header, payload, Tag::from_slice(tag))
                    .map_err(|_| SrtpError::Authentication)?;
            }
        }
        Ok(out)
    }

    /// Protects an RTCP compound packet with SRTCP index `index` ([RFC 3711] section 3.4, [RFC 7714] section 9).
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.4
    /// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-9
    fn protect_rtcp(&self, packet: &[u8], index: u32) -> Result<Vec<u8>, SrtpError> {
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let e_index = (SRTCP_ENCRYPTED | (index & SRTCP_INDEX_MASK)).to_be_bytes();
        let mut out = packet.to_vec();
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                let (high, low) = split_index(index);
                cm_keystream(cipher_key, salt, ssrc, high, low, &mut out[SRTCP_HEADER_LEN..]);
                out.extend_from_slice(&e_index);
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(auth_key).map_err(|_| SrtpError::Authentication)?;
                mac.update(&out);
                let tag = mac.finalize().into_bytes();
                out.extend_from_slice(&tag[..AUTH_TAG_LEN]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_rtcp_iv(salt, ssrc, index);
                let aad = rtcp_aad(&packet[..SRTCP_HEADER_LEN], &e_index);
                let tag = cipher
                    .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut out[SRTCP_HEADER_LEN..])
                    .map_err(|_| SrtpError::Truncated)?;
                out.extend_from_slice(&tag);
                out.extend_from_slice(&e_index);
            }
        }
        Ok(out)
    }

    /// Checks and decrypts an SRTCP packet, returning the RTCP compound packet and the SRTCP index.
    fn unprotect_rtcp(&self, packet: &[u8]) -> Result<(Vec<u8>, u32), SrtpError> {
        if packet.len() < SRTCP_HEADER_LEN + SRTCP_INDEX_LEN + self.tag_len() {
            return Err(SrtpError::Truncated);
        }
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                let (authenticated, tag) = packet.split_at(packet.len() - AUTH_TAG_LEN);
                let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(auth_key).map_err(|_| SrtpError::Authentication)?;
                mac.update(authenticated);
                mac.verify_truncated_left(tag).map_err(|_| SrtpError::Authentication)?;
                let (body, e_index) = authenticated.split_at(authenticated.len() - SRTCP_INDEX_LEN);
                let e_index = u32::from_be_bytes([e_index[0], e_index[1], e_index[2], e_index[3]]);
                let index = e_index & SRTCP_INDEX_MASK;
                let mut out = body.to_vec();
                if e_index & SRTCP_ENCRYPTED != 0 {
                    let (high, low) = split_index(index);
                    cm_keystream(cipher_key, salt, ssrc, high, low, &mut out[SRTCP_HEADER_LEN..]);
                }
                Ok((out, index))
            }
            Self::Gcm { cipher, salt } => {
                let (sealed, e_index) = packet.split_at(packet.len() - SRTCP_INDEX_LEN);
                let (body, tag) = sealed.split_at(sealed.len() - GCM_TAG_LEN);
                let e_index_value = u32::from_be_bytes([e_index[0], e_index[1], e_index[2], e_index[3]]);
                if e_index_value & SRTCP_ENCRYPTED == 0 {
                    // Authentication-only SRTCP is never sent by this module and is refused.
                    return Err(SrtpError::Authentication);
                }
                let index = e_index_value & SRTCP_INDEX_MASK;
                let nonce = gcm_rtcp_iv(salt, ssrc, index);
                let aad = rtcp_aad(&body[..SRTCP_HEADER_LEN], e_index);
                let mut out = body.to_vec();
                cipher
                    .decrypt_in_place_detached(
                        Nonce::from_slice(&nonce),
                        &aad,
                        &mut out[SRTCP_HEADER_LEN..],
                        Tag::from_slice(tag),
                    )
                    .map_err(|_| SrtpError::Authentication)?;
                Ok((out, index))
            }
        }
    }
}

/// Splits a 31-bit SRTCP index into the high and low parts of the AES-CM packet index.
fn split_index(index: u32) -> (u32, u16) {
    (index >> 16, u16::try_from(index & 0xFFFF).unwrap_or_default())
}

/// The AES-GCM additional data of an SRTCP packet ([RFC 7714] section 9.1): the first eight octets, then `E` and the
/// index.
///
/// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-9.1
fn rtcp_aad(header: &[u8], e_index: &[u8]) -> [u8; SRTCP_HEADER_LEN + SRTCP_INDEX_LEN] {
    let mut aad = [0; SRTCP_HEADER_LEN + SRTCP_INDEX_LEN];
    aad[..SRTCP_HEADER_LEN].copy_from_slice(header);
    aad[SRTCP_HEADER_LEN..].copy_from_slice(e_index);
    aad
}

/// The AES-GCM IV of one SRTCP packet ([RFC 7714] section 9.1): `00 00 | SSRC | 00 00 | 0 | index`, XORed with the
/// salt.
///
/// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-9.1
fn gcm_rtcp_iv(salt: &[u8; GCM_SALT_LEN], ssrc: u32, index: u32) -> [u8; GCM_SALT_LEN] {
    let mut iv = [0u8; GCM_SALT_LEN];
    iv[2..6].copy_from_slice(&ssrc.to_be_bytes());
    iv[8..12].copy_from_slice(&(index & SRTCP_INDEX_MASK).to_be_bytes());
    for (byte, salt_byte) in iv.iter_mut().zip(salt) {
        *byte ^= salt_byte;
    }
    iv
}

/// SRTP session keys derived from a master key and salt: cipher key, authentication key and salt.
pub type DerivedKeys = ([u8; CM_KEY_LEN], [u8; AUTH_KEY_LEN], [u8; CM_SALT_LEN]);

/// Derives the `SRTP_AES128_CM_HMAC_SHA1_80` session keys with a key derivation rate of zero ([RFC 3711] section 4.3).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.3
pub fn derive_session_keys(master_key: &[u8; CM_KEY_LEN], master_salt: &[u8; CM_SALT_LEN]) -> DerivedKeys {
    let mut cipher_key = [0; CM_KEY_LEN];
    let mut auth_key = [0; AUTH_KEY_LEN];
    let mut salt = [0; CM_SALT_LEN];
    for (label, out) in [(0, &mut cipher_key[..]), (1, &mut auth_key[..]), (2, &mut salt[..])] {
        // A 16-byte key cannot fail.
        let _ = prf(master_key, master_salt, label, out);
    }
    (cipher_key, auth_key, salt)
}

/// The AES-CM PRF of [RFC 3711] section 4.3.3, also used with AES-256 ([RFC 6188] section 7).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.3.3
/// [RFC 6188]: https://www.rfc-editor.org/rfc/rfc6188#section-7
fn prf(master_key: &[u8], master_salt: &[u8; CM_SALT_LEN], label: u8, out: &mut [u8]) -> Result<(), SrtpError> {
    let mut iv = [0u8; 16];
    iv[..CM_SALT_LEN].copy_from_slice(master_salt);
    // key_id = label || r with r = 0 is right-aligned under the 112-bit salt, so the label lands in byte 7.
    iv[7] ^= label;
    out.fill(0);
    match master_key.len() {
        CM_KEY_LEN => Aes128Ctr::new_from_slices(master_key, &iv)
            .map_err(|_| SrtpError::KeyingMaterialLength)?
            .apply_keystream(out),
        GCM_KEY_LEN => Aes256Ctr::new_from_slices(master_key, &iv)
            .map_err(|_| SrtpError::KeyingMaterialLength)?
            .apply_keystream(out),
        _ => return Err(SrtpError::KeyingMaterialLength),
    }
    Ok(())
}

/// Applies the AES-CM keystream of one packet ([RFC 3711] section 4.1.1).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.1.1
fn cm_keystream(key: &[u8; CM_KEY_LEN], salt: &[u8; CM_SALT_LEN], ssrc: u32, roc: u32, seq: u16, data: &mut [u8]) {
    let index = (u64::from(roc) << 16) | u64::from(seq);
    let mut iv = [0u8; 16];
    iv[..CM_SALT_LEN].copy_from_slice(salt);
    for (byte, ssrc_byte) in iv[4..8].iter_mut().zip(ssrc.to_be_bytes()) {
        *byte ^= ssrc_byte;
    }
    for (byte, index_byte) in iv[8..14].iter_mut().zip(&index.to_be_bytes()[2..]) {
        *byte ^= index_byte;
    }
    Aes128Ctr::new(key.into(), (&iv).into()).apply_keystream(data);
}

/// The AES-GCM IV of one packet ([RFC 7714] section 8.1): `00 00 | SSRC | ROC | SEQ`, XORed with the salt.
///
/// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-8.1
fn gcm_iv(salt: &[u8; GCM_SALT_LEN], ssrc: u32, roc: u32, seq: u16) -> [u8; GCM_SALT_LEN] {
    let mut iv = [0u8; GCM_SALT_LEN];
    iv[2..6].copy_from_slice(&ssrc.to_be_bytes());
    iv[6..10].copy_from_slice(&roc.to_be_bytes());
    iv[10..12].copy_from_slice(&seq.to_be_bytes());
    for (byte, salt_byte) in iv.iter_mut().zip(salt) {
        *byte ^= salt_byte;
    }
    iv
}

/// Receive-side SRTP context for one DTLS association.
///
/// It tracks the rollover counter and a 64-packet replay window per SSRC, for at most [`MAX_STREAMS`] SSRCs.
/// Only an authenticated packet admits a new SSRC or moves the state of a known one.
pub struct SrtpReceiver {
    keys: SessionKeys,
    streams: Vec<StreamState>,
}

impl fmt::Debug for SrtpReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpReceiver")
            .field("streams", &self.streams.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
struct StreamState {
    ssrc: u32,
    roc: u32,
    highest_seq: u16,
    /// Bit `n` is set when the packet `n` behind the highest index was received.
    window: u64,
}

impl SrtpReceiver {
    /// Builds an `SRTP_AES128_CM_HMAC_SHA1_80` context from the DTLS-SRTP keying material, keyed with the peer's write
    /// keys.
    pub fn from_keying_material(material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Self::with_profile(SrtpProfile::Aes128CmHmacSha1_80, material, local)
    }

    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with the peer's write keys.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Ok(Self::new(SessionKeys::from_keying_material(
            profile,
            material,
            local.peer(),
        )?))
    }

    /// Builds an `SRTP_AEAD_AES_256_GCM` context from session keys, skipping the key derivation.
    pub fn with_aes_256_gcm_session_keys(session_key: &[u8; GCM_KEY_LEN], session_salt: [u8; GCM_SALT_LEN]) -> Self {
        Self::new(SessionKeys::gcm(session_key, session_salt))
    }

    fn new(keys: SessionKeys) -> Self {
        Self {
            keys,
            streams: Vec::new(),
        }
    }

    /// Authenticates and decrypts one SRTP packet, returning the RTP packet.
    pub fn unprotect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < FIXED_HEADER_LEN + self.keys.tag_len() {
            return Err(SrtpError::Truncated);
        }
        if packet[0] >> 6 != 2 {
            return Err(SrtpError::NotRtp);
        }
        let header_len = rtp_header_len(packet).ok_or(SrtpError::Truncated)?;
        if packet.len() - self.keys.tag_len() < header_len {
            return Err(SrtpError::Truncated);
        }

        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let known = self.streams.iter().position(|state| state.ssrc == ssrc);
        if known.is_none() && MAX_STREAMS <= self.streams.len() {
            return Err(SrtpError::TooManyStreams);
        }
        // The first packet of a stream is its reference (RFC 3711 section 3.3.1): rollover counter 0 and highest
        // sequence number its own, with nothing received yet.
        // The state stays provisional until the packet authenticates (RFC 3711 section 3.3, steps 5 and 7).
        let mut state = known.map_or(
            StreamState {
                ssrc,
                roc: 0,
                highest_seq: seq,
                window: 0,
            },
            |position| self.streams[position],
        );
        let (roc, delta) = estimate_index(&state, seq);
        if delta <= 0 {
            let behind = delta.unsigned_abs();
            if 64 <= behind || state.window & (1 << behind) != 0 {
                return Err(SrtpError::Replay);
            }
        }

        let out = self.keys.unprotect(packet, header_len, ssrc, roc, seq)?;

        if 0 < delta {
            let shift = delta.unsigned_abs();
            state.window = if 64 <= shift { 1 } else { (state.window << shift) | 1 };
            state.highest_seq = seq;
            state.roc = roc;
        } else {
            state.window |= 1 << delta.unsigned_abs();
        }
        match known {
            Some(position) => self.streams[position] = state,
            None => self.streams.push(state),
        }
        Ok(out)
    }
}

/// Estimates the rollover counter of a packet ([RFC 3711] appendix A) and its distance from the highest index.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#appendix-A
fn estimate_index(state: &StreamState, seq: u16) -> (u32, i64) {
    let s_l = i64::from(state.highest_seq);
    let seq_i = i64::from(seq);
    let roc = i64::from(state.roc);
    let v = if s_l < 32_768 {
        if 32_768 < seq_i - s_l { roc - 1 } else { roc }
    } else if seq_i < s_l - 32_768 {
        roc + 1
    } else {
        roc
    };
    let v = v.clamp(0, i64::from(u32::MAX));
    let delta = ((v << 16) + seq_i) - ((roc << 16) + s_l);
    (u32::try_from(v).unwrap_or(0), delta)
}

/// Length of the RTP header, CSRC list and header extension.
fn rtp_header_len(packet: &[u8]) -> Option<usize> {
    let csrc_count = usize::from(packet.first()? & 0x0F);
    let mut len = FIXED_HEADER_LEN + 4 * csrc_count;
    if packet[0] & 0x10 != 0 {
        let words = packet.get(len + 2..len + 4)?;
        len += 4 + 4 * usize::from(u16::from_be_bytes([words[0], words[1]]));
    }
    (len <= packet.len()).then_some(len)
}

/// Sender side, for tests and loopback peers.
pub struct SrtpSender {
    keys: SessionKeys,
    /// SSRC, rollover counter and last sequence number of each stream.
    streams: Vec<(u32, u32, u16)>,
}

impl fmt::Debug for SrtpSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpSender").finish_non_exhaustive()
    }
}

impl SrtpSender {
    /// Builds an `SRTP_AES128_CM_HMAC_SHA1_80` context from the DTLS-SRTP keying material, keyed with this endpoint's
    /// write keys.
    pub fn from_keying_material(material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Self::with_profile(SrtpProfile::Aes128CmHmacSha1_80, material, local)
    }

    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with this endpoint's write keys.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Ok(Self::new(SessionKeys::from_keying_material(profile, material, local)?))
    }

    /// Builds an `SRTP_AEAD_AES_256_GCM` context from session keys, skipping the key derivation.
    pub fn with_aes_256_gcm_session_keys(session_key: &[u8; GCM_KEY_LEN], session_salt: [u8; GCM_SALT_LEN]) -> Self {
        Self::new(SessionKeys::gcm(session_key, session_salt))
    }

    fn new(keys: SessionKeys) -> Self {
        Self {
            keys,
            streams: Vec::new(),
        }
    }

    /// Encrypts and authenticates one RTP packet; the sequence numbers of each SSRC must increase.
    pub fn protect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < FIXED_HEADER_LEN {
            return Err(SrtpError::Truncated);
        }
        // A receiver refuses anything but RTP version 2, so nothing else is protected.
        if packet[0] >> 6 != 2 {
            return Err(SrtpError::NotRtp);
        }
        let header_len = rtp_header_len(packet).ok_or(SrtpError::Truncated)?;
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let roc = match self.streams.iter_mut().find(|(stream, _, _)| *stream == ssrc) {
            Some((_, roc, last_seq)) => {
                if seq < *last_seq {
                    *roc = roc.wrapping_add(1);
                }
                *last_seq = seq;
                *roc
            }
            None => {
                self.streams.push((ssrc, 0, seq));
                0
            }
        };
        let mut out = packet.to_vec();
        self.keys.protect(&mut out, header_len, ssrc, roc, seq)?;
        Ok(out)
    }
}

/// Send-side SRTCP context ([RFC 3711] section 3.4): protects RTCP compound packets with this endpoint's write keys.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.4
pub struct SrtcpSender {
    keys: SessionKeys,
    index: u32,
}

impl fmt::Debug for SrtcpSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtcpSender")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl SrtcpSender {
    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with this endpoint's write keys.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Ok(Self {
            keys: SessionKeys::derive(profile, material, local, SRTCP_LABELS)?,
            index: 0,
        })
    }

    /// Encrypts and authenticates one RTCP compound packet.
    pub fn protect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < SRTCP_HEADER_LEN {
            return Err(SrtpError::Truncated);
        }
        if packet[0] >> 6 != 2 {
            return Err(SrtpError::NotRtp);
        }
        let out = self.keys.protect_rtcp(packet, self.index)?;
        self.index = (self.index + 1) & SRTCP_INDEX_MASK;
        Ok(out)
    }
}

/// Receive-side SRTCP context: checks and decrypts the peer's RTCP compound packets, with a 64-packet replay window
/// per sender SSRC, for at most [`MAX_STREAMS`] sender SSRCs.
pub struct SrtcpReceiver {
    keys: SessionKeys,
    /// Sender SSRC, highest SRTCP index, and the window behind it.
    streams: Vec<(u32, u32, u64)>,
}

impl fmt::Debug for SrtcpReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtcpReceiver")
            .field("streams", &self.streams.len())
            .finish_non_exhaustive()
    }
}

impl SrtcpReceiver {
    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with the peer's write keys.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        Ok(Self {
            keys: SessionKeys::derive(profile, material, local.peer(), SRTCP_LABELS)?,
            streams: Vec::new(),
        })
    }

    /// Builds an `SRTP_AEAD_AES_256_GCM` context from SRTCP session keys, skipping the key derivation.
    pub fn with_aes_256_gcm_session_keys(session_key: &[u8; GCM_KEY_LEN], session_salt: [u8; GCM_SALT_LEN]) -> Self {
        Self {
            keys: SessionKeys::gcm(session_key, session_salt),
            streams: Vec::new(),
        }
    }

    /// Authenticates and decrypts one SRTCP packet, returning the RTCP compound packet.
    pub fn unprotect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < SRTCP_HEADER_LEN {
            return Err(SrtpError::Truncated);
        }
        if packet[0] >> 6 != 2 {
            return Err(SrtpError::NotRtp);
        }
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let (out, index) = self.keys.unprotect_rtcp(packet)?;
        match self.streams.iter_mut().find(|(stream, _, _)| *stream == ssrc) {
            Some((_, highest, window)) => {
                if *highest < index {
                    let shift = index - *highest;
                    *window = if 64 <= shift { 1 } else { (*window << shift) | 1 };
                    *highest = index;
                } else {
                    let behind = *highest - index;
                    if 64 <= behind || *window & (1 << behind) != 0 {
                        return Err(SrtpError::Replay);
                    }
                    *window |= 1 << behind;
                }
            }
            None => {
                if MAX_STREAMS <= self.streams.len() {
                    return Err(SrtpError::TooManyStreams);
                }
                self.streams.push((ssrc, index, 1));
            }
        }
        Ok(out)
    }
}
