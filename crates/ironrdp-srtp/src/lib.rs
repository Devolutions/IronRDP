#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use aes::cipher::{KeyInit as _, KeyIvInit as _, StreamCipher as _};
use aes::{Aes128, Aes256};
use aes_gcm::aead::AeadInPlace as _;
use aes_gcm::{Aes128Gcm, Aes256Gcm, Nonce, Tag};
use hmac::{Hmac, Mac as _};
use sha1::Sha1;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes256Ctr = ctr::Ctr128BE<Aes256>;
type HmacSha1 = Hmac<Sha1>;

const CM_KEY_LEN: usize = 16;
const CM_SALT_LEN: usize = 14;
const AUTH_KEY_LEN: usize = 20;
const AUTH_TAG_LEN: usize = 10;
const GCM_128_KEY_LEN: usize = 16;
const GCM_256_KEY_LEN: usize = 32;
const GCM_SALT_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;
const FIXED_HEADER_LEN: usize = 12;
const REPLAY_WINDOW_LEN: u64 = 64;
/// Bound of the 48-bit SRTP packet index ([RFC 3711] section 3.3.1).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.3.1
pub const PACKET_INDEX_LIMIT: u64 = 1 << 48;

/// Most synchronization sources an [`SrtpReceiver`] or [`SrtcpReceiver`] tracks; packets of further sources are
/// refused with [`SrtpError::TooManyStreams`].
pub const MAX_STREAMS: usize = 16;

/// Exporter label of DTLS-SRTP ([RFC 5764] section 4.2).
///
/// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
pub const EXPORTER_LABEL: &str = "EXTRACTOR-dtls_srtp";

/// An SRTP protection profile this crate implements ([RFC 5764] section 4.1.2, [RFC 7714] section 14.2).
///
/// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.1.2
/// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-14.2
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtpProfile {
    /// `SRTP_AES128_CM_HMAC_SHA1_80` (0x0001).
    Aes128CmHmacSha1_80,
    /// `SRTP_AEAD_AES_128_GCM` (0x0007).
    AeadAes128Gcm,
    /// `SRTP_AEAD_AES_256_GCM` (0x0008).
    AeadAes256Gcm,
}

impl SrtpProfile {
    /// The profile with this IANA identifier, if implemented.
    pub fn from_id(id: u16) -> Option<Self> {
        match id {
            0x0001 => Some(Self::Aes128CmHmacSha1_80),
            // UNTESTED: against a Windows App or session host peer, whose media stack was only seen asking for
            // AES128_CM_HMAC_SHA1_80 and AEAD_AES_256_GCM; the RFC 7714 and libsrtp vectors check this profile.
            0x0007 => Some(Self::AeadAes128Gcm),
            0x0008 => Some(Self::AeadAes256Gcm),
            _ => None,
        }
    }

    /// The IANA identifier.
    pub const fn id(self) -> u16 {
        match self {
            Self::Aes128CmHmacSha1_80 => 0x0001,
            Self::AeadAes128Gcm => 0x0007,
            Self::AeadAes256Gcm => 0x0008,
        }
    }

    /// Length of the master key.
    pub const fn master_key_len(self) -> usize {
        match self {
            Self::Aes128CmHmacSha1_80 => CM_KEY_LEN,
            Self::AeadAes128Gcm => GCM_128_KEY_LEN,
            Self::AeadAes256Gcm => GCM_256_KEY_LEN,
        }
    }

    /// Length of the master salt.
    pub const fn master_salt_len(self) -> usize {
        match self {
            Self::Aes128CmHmacSha1_80 => CM_SALT_LEN,
            Self::AeadAes128Gcm | Self::AeadAes256Gcm => GCM_SALT_LEN,
        }
    }

    /// Length of the DTLS-SRTP keying material: two master keys and two master salts ([RFC 5764] section 4.2).
    ///
    /// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
    pub const fn keying_material_len(self) -> usize {
        2 * (self.master_key_len() + self.master_salt_len())
    }
}

/// Error raised while keying a context, or while protecting or unprotecting a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SrtpError {
    /// The keying material, a key or a salt has the wrong length for the profile.
    KeyingMaterialLength,
    /// The packet is shorter than its header and authentication tag.
    Truncated,
    /// The packet is not RTP version 2.
    NotRtp,
    /// The authentication tag does not match.
    Authentication,
    /// The packet was already received, or is older than the replay window.
    Replay,
    /// The packet comes from a new source while [`MAX_STREAMS`] sources are tracked.
    TooManyStreams,
    /// The packet index does not fit in the 48 bits of an SRTP index.
    IndexOutOfRange,
}

impl fmt::Display for SrtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::KeyingMaterialLength => "SRTP keying material has the wrong length",
            Self::Truncated => "SRTP packet is truncated",
            Self::NotRtp => "SRTP packet is not RTP version 2",
            Self::Authentication => "SRTP authentication tag mismatch",
            Self::Replay => "SRTP packet replayed",
            Self::TooManyStreams => "SRTP packet from one source too many",
            Self::IndexOutOfRange => "SRTP packet index exceeds 48 bits",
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

/// Runs the AES-CM key derivation of [RFC 3711] section 4.3.3 with a key derivation rate of zero, writing the session
/// key of `label` to `out`.
///
/// The master key is 16 bytes (AES-128) or 32 bytes (AES-256, [RFC 6188] section 7).
/// The master salt is 14 bytes, or the 12 bytes of an AEAD profile, which fill the first bytes of the 14-byte salt the
/// derivation takes ([RFC 7714] section 11).
/// The labels are 0, 1 and 2 for the SRTP cipher key, authentication key and salt, and 3, 4 and 5 for SRTCP
/// ([RFC 3711] section 4.3.2).
///
/// # Errors
///
/// Fails with [`SrtpError::KeyingMaterialLength`] when the master key or master salt has another length.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.3
/// [RFC 6188]: https://www.rfc-editor.org/rfc/rfc6188#section-7
/// [RFC 7714]: https://www.rfc-editor.org/rfc/rfc7714#section-11
pub fn derive_session_key(master_key: &[u8], master_salt: &[u8], label: u8, out: &mut [u8]) -> Result<(), SrtpError> {
    if !(master_salt.len() == CM_SALT_LEN || master_salt.len() == GCM_SALT_LEN) {
        return Err(SrtpError::KeyingMaterialLength);
    }
    let mut iv = [0u8; 16];
    // A 12-byte salt is padded with zeros, as libsrtp does.
    // UNTESTED: that padding against the Windows App media stack; a libsrtp vector checks it for AEAD_AES_128_GCM.
    iv[..master_salt.len()].copy_from_slice(master_salt);
    // key_id = label || r with r = 0 is right-aligned under the 112-bit salt, so the label lands in byte 7.
    iv[7] ^= label;
    out.fill(0);
    match master_key.len() {
        CM_KEY_LEN => Aes128Ctr::new_from_slices(master_key, &iv)
            .map_err(|_| SrtpError::KeyingMaterialLength)?
            .apply_keystream(out),
        GCM_256_KEY_LEN => Aes256Ctr::new_from_slices(master_key, &iv)
            .map_err(|_| SrtpError::KeyingMaterialLength)?
            .apply_keystream(out),
        _ => return Err(SrtpError::KeyingMaterialLength),
    }
    Ok(())
}

/// The AES-GCM cipher of an AEAD profile, boxed because its key schedule is large.
enum GcmCipher {
    Aes128(Box<Aes128Gcm>),
    Aes256(Box<Aes256Gcm>),
}

impl GcmCipher {
    fn new(profile: SrtpProfile, key: &[u8]) -> Result<Self, SrtpError> {
        Ok(match profile {
            SrtpProfile::AeadAes128Gcm => Self::Aes128(Box::new(
                Aes128Gcm::new_from_slice(key).map_err(|_| SrtpError::KeyingMaterialLength)?,
            )),
            SrtpProfile::AeadAes256Gcm => Self::Aes256(Box::new(
                Aes256Gcm::new_from_slice(key).map_err(|_| SrtpError::KeyingMaterialLength)?,
            )),
            SrtpProfile::Aes128CmHmacSha1_80 => return Err(SrtpError::KeyingMaterialLength),
        })
    }

    /// Encrypts `data` in place and returns the tag.
    fn seal(&self, nonce: &[u8; GCM_SALT_LEN], aad: &[u8], data: &mut [u8]) -> Result<[u8; GCM_TAG_LEN], SrtpError> {
        let nonce = Nonce::from_slice(nonce);
        let tag = match self {
            Self::Aes128(cipher) => cipher.encrypt_in_place_detached(nonce, aad, data),
            Self::Aes256(cipher) => cipher.encrypt_in_place_detached(nonce, aad, data),
        }
        .map_err(|_| SrtpError::Truncated)?;
        Ok(tag.into())
    }

    /// Checks the tag and decrypts `data` in place.
    fn open(&self, nonce: &[u8; GCM_SALT_LEN], aad: &[u8], data: &mut [u8], tag: &[u8]) -> Result<(), SrtpError> {
        if tag.len() != GCM_TAG_LEN {
            return Err(SrtpError::Truncated);
        }
        let nonce = Nonce::from_slice(nonce);
        let tag = Tag::from_slice(tag);
        match self {
            Self::Aes128(cipher) => cipher.decrypt_in_place_detached(nonce, aad, data, tag),
            Self::Aes256(cipher) => cipher.decrypt_in_place_detached(nonce, aad, data, tag),
        }
        .map_err(|_| SrtpError::Authentication)
    }
}

/// Session keys of one SRTP or SRTCP direction.
enum SessionKeys {
    Cm {
        cipher_key: [u8; CM_KEY_LEN],
        salt: [u8; CM_SALT_LEN],
        auth_key: [u8; AUTH_KEY_LEN],
    },
    Gcm {
        cipher: GcmCipher,
        salt: [u8; GCM_SALT_LEN],
    },
}

impl SessionKeys {
    /// Derives the session keys from the write keys of `writer` in the DTLS-SRTP keying material.
    ///
    /// The material is `client_key | server_key | client_salt | server_salt` ([RFC 5764] section 4.2).
    ///
    /// [RFC 5764]: https://www.rfc-editor.org/rfc/rfc5764#section-4.2
    fn from_keying_material(
        profile: SrtpProfile,
        material: &[u8],
        writer: DtlsSide,
        labels: Labels,
    ) -> Result<Self, SrtpError> {
        if material.len() != profile.keying_material_len() {
            return Err(SrtpError::KeyingMaterialLength);
        }
        let key_len = profile.master_key_len();
        let salt_len = profile.master_salt_len();
        let (keys, salts) = material.split_at(2 * key_len);
        let (client_key, server_key) = keys.split_at(key_len);
        let (client_salt, server_salt) = salts.split_at(salt_len);
        match writer {
            DtlsSide::Client => Self::from_master_key(profile, client_key, client_salt, labels),
            DtlsSide::Server => Self::from_master_key(profile, server_key, server_salt, labels),
        }
    }

    /// Derives the session keys with the key derivation labels of SRTP or SRTCP.
    fn from_master_key(
        profile: SrtpProfile,
        master_key: &[u8],
        master_salt: &[u8],
        labels: Labels,
    ) -> Result<Self, SrtpError> {
        if master_key.len() != profile.master_key_len() || master_salt.len() != profile.master_salt_len() {
            return Err(SrtpError::KeyingMaterialLength);
        }
        match profile {
            SrtpProfile::Aes128CmHmacSha1_80 => {
                let mut cipher_key = [0; CM_KEY_LEN];
                let mut auth_key = [0; AUTH_KEY_LEN];
                let mut salt = [0; CM_SALT_LEN];
                derive_session_key(master_key, master_salt, labels.cipher, &mut cipher_key)?;
                derive_session_key(master_key, master_salt, labels.auth, &mut auth_key)?;
                derive_session_key(master_key, master_salt, labels.salt, &mut salt)?;
                Ok(Self::Cm {
                    cipher_key,
                    salt,
                    auth_key,
                })
            }
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                let mut session_key = [0; GCM_256_KEY_LEN];
                let session_key = &mut session_key[..profile.master_key_len()];
                let mut salt = [0; GCM_SALT_LEN];
                derive_session_key(master_key, master_salt, labels.cipher, session_key)?;
                derive_session_key(master_key, master_salt, labels.salt, &mut salt)?;
                Ok(Self::Gcm {
                    cipher: GcmCipher::new(profile, session_key)?,
                    salt,
                })
            }
        }
    }

    /// Takes session keys as they are, without the key derivation; `auth_key` is empty for an AEAD profile.
    fn from_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        match profile {
            SrtpProfile::Aes128CmHmacSha1_80 => Ok(Self::Cm {
                cipher_key: cipher_key.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?,
                salt: salt.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?,
                auth_key: auth_key.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?,
            }),
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                if !(cipher_key.len() == profile.master_key_len() && auth_key.is_empty()) {
                    return Err(SrtpError::KeyingMaterialLength);
                }
                Ok(Self::Gcm {
                    cipher: GcmCipher::new(profile, cipher_key)?,
                    salt: salt.try_into().map_err(|_| SrtpError::KeyingMaterialLength)?,
                })
            }
        }
    }

    fn tag_len(&self) -> usize {
        match self {
            Self::Cm { .. } => AUTH_TAG_LEN,
            Self::Gcm { .. } => GCM_TAG_LEN,
        }
    }

    /// Encrypts the payload after `header_len` with the keystream of packet index `roc || seq` and appends the tag.
    ///
    /// The HMAC-SHA1 tag of AES-CM authenticates the packet followed by `auth_roc`, which [RFC 3711] sets to `roc`.
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.2
    fn protect(
        &self,
        packet: &mut Vec<u8>,
        header_len: usize,
        ssrc: u32,
        (roc, seq): (u32, u16),
        auth_roc: u32,
    ) -> Result<(), SrtpError> {
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                cm_keystream(cipher_key, salt, ssrc, roc, seq, &mut packet[header_len..]);
                let mut mac = new_hmac_sha1(auth_key)?;
                mac.update(packet);
                mac.update(&auth_roc.to_be_bytes());
                let tag = mac.finalize().into_bytes();
                packet.extend_from_slice(&tag[..AUTH_TAG_LEN]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_iv(salt, ssrc, roc, seq);
                let (header, payload) = packet.split_at_mut(header_len);
                let tag = cipher.seal(&nonce, header, payload)?;
                packet.extend_from_slice(&tag);
            }
        }
        Ok(())
    }

    /// Checks the tag and decrypts the payload; `packet` is the RTP packet followed by the tag.
    ///
    /// The arguments are those of [`SessionKeys::protect`].
    fn unprotect(
        &self,
        packet: &[u8],
        header_len: usize,
        ssrc: u32,
        (roc, seq): (u32, u16),
        auth_roc: u32,
    ) -> Result<Vec<u8>, SrtpError> {
        let (protected, tag) = packet.split_at(packet.len() - self.tag_len());
        let mut out = protected.to_vec();
        match self {
            Self::Cm {
                cipher_key,
                salt,
                auth_key,
            } => {
                let mut mac = new_hmac_sha1(auth_key)?;
                mac.update(protected);
                mac.update(&auth_roc.to_be_bytes());
                mac.verify_truncated_left(tag).map_err(|_| SrtpError::Authentication)?;
                cm_keystream(cipher_key, salt, ssrc, roc, seq, &mut out[header_len..]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_iv(salt, ssrc, roc, seq);
                let (header, payload) = out.split_at_mut(header_len);
                cipher.open(&nonce, header, payload, tag)?;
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
                let mut mac = new_hmac_sha1(auth_key)?;
                mac.update(&out);
                let tag = mac.finalize().into_bytes();
                out.extend_from_slice(&tag[..AUTH_TAG_LEN]);
            }
            Self::Gcm { cipher, salt } => {
                let nonce = gcm_rtcp_iv(salt, ssrc, index);
                let aad = rtcp_aad(&packet[..SRTCP_HEADER_LEN], &e_index);
                let tag = cipher.seal(&nonce, &aad, &mut out[SRTCP_HEADER_LEN..])?;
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
                let mut mac = new_hmac_sha1(auth_key)?;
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
                    // Authentication-only SRTCP is never sent by this crate and is refused.
                    return Err(SrtpError::Authentication);
                }
                let index = e_index_value & SRTCP_INDEX_MASK;
                let nonce = gcm_rtcp_iv(salt, ssrc, index);
                let aad = rtcp_aad(&body[..SRTCP_HEADER_LEN], e_index);
                let mut out = body.to_vec();
                cipher.open(&nonce, &aad, &mut out[SRTCP_HEADER_LEN..], tag)?;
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

/// Keys the HMAC-SHA1 authentication of the AES-CM profile ([RFC 3711] section 4.2.1).
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.2.1
fn new_hmac_sha1(auth_key: &[u8]) -> Result<HmacSha1, SrtpError> {
    <HmacSha1 as hmac::KeyInit>::new_from_slice(auth_key).map_err(|_| SrtpError::Authentication)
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

/// Rollover counter and replay state of one synchronization source.
#[derive(Debug, Clone, Copy)]
struct StreamState {
    ssrc: u32,
    replay: ReplayWindow,
}

impl StreamState {
    /// The state of a source whose first packet has sequence number `seq`: that packet is the reference ([RFC 3711]
    /// section 3.3.1), with a rollover counter of 0 and nothing received yet.
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.3.1
    fn first(ssrc: u32, seq: u16) -> Self {
        Self {
            ssrc,
            replay: ReplayWindow::fresh(u64::from(seq)),
        }
    }
}

/// The highest index a receiver accepted from one source, and the 64-packet replay window behind it ([RFC 3711] section
/// 3.3.2).
///
/// The SRTP and SRTCP contexts of this crate keep one per source; a transport that numbers its packets another way,
/// such as the Nano transport's SRTP filter, keeps one of its own.
/// Only a packet that authenticates should be [accepted](Self::accept), so a forged packet leaves the window as it was.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.3.2
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayWindow {
    highest: u64,
    /// Bit `n` is set when the packet `n` behind the highest index was received.
    window: u64,
}

impl ReplayWindow {
    /// A window whose highest index is `index` and in which nothing was received yet, so that `index` and the 63
    /// indexes before it are each accepted once.
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpError::IndexOutOfRange`] when `index` does not fit in 48 bits.
    pub fn starting_at(index: u64) -> Result<Self, SrtpError> {
        if PACKET_INDEX_LIMIT <= index {
            return Err(SrtpError::IndexOutOfRange);
        }
        Ok(Self::fresh(index))
    }

    const fn fresh(index: u64) -> Self {
        Self {
            highest: index,
            window: 0,
        }
    }

    /// The highest index accepted, or the starting index while none above it was.
    pub fn highest(&self) -> u64 {
        self.highest
    }

    /// Estimates the 48-bit index of a packet from its sequence number and the highest index ([RFC 3711] appendix A).
    ///
    /// INVARIANT: the returned index is below [`PACKET_INDEX_LIMIT`].
    /// The rollover counter cannot go below 0 or past `u32::MAX`: at a rollover counter of 0, a sequence number more
    /// than half the space ahead is ahead, not behind.
    ///
    /// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#appendix-A
    pub fn estimate_index(&self, seq: u16) -> u64 {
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

    /// Checks that the packet at `index` was not received yet and is not 64 or more behind the highest index.
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpError::Replay`] when the window refuses the packet.
    pub fn check(&self, index: u64) -> Result<(), SrtpError> {
        if index <= self.highest {
            let behind = self.highest - index;
            if REPLAY_WINDOW_LEN <= behind || self.window & (1 << behind) != 0 {
                return Err(SrtpError::Replay);
            }
        }
        Ok(())
    }

    /// Records the packet at `index` as received, moving the highest index to it when it is ahead.
    ///
    /// A packet [`check`](Self::check) refuses changes nothing.
    pub fn accept(&mut self, index: u64) {
        if self.highest < index {
            let shift = index - self.highest;
            self.window = if REPLAY_WINDOW_LEN <= shift {
                1
            } else {
                (self.window << shift) | 1
            };
            self.highest = index;
        } else {
            let behind = self.highest - index;
            if behind < REPLAY_WINDOW_LEN {
                self.window |= 1 << behind;
            }
        }
    }
}

/// Length of the RTP header, CSRC list and header extension.
fn rtp_header_len(packet: &[u8]) -> Option<usize> {
    let first = *packet.first()?;
    let csrc_count = usize::from(first & 0x0F);
    let mut len = FIXED_HEADER_LEN + 4 * csrc_count;
    if first & 0x10 != 0 {
        let words = packet.get(len + 2..len + 4)?;
        len += 4 + 4 * usize::from(u16::from_be_bytes([words[0], words[1]]));
    }
    (len <= packet.len()).then_some(len)
}

/// Receive-side SRTP context ([RFC 3711] section 3.3), keyed with the peer's write keys.
///
/// It tracks the rollover counter and a 64-packet replay window per SSRC, for at most [`MAX_STREAMS`] SSRCs.
/// Only an authenticated packet admits a new SSRC or moves the state of a known one.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-3.3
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

impl SrtpReceiver {
    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with the peer's write keys.
    ///
    /// # Errors
    ///
    /// Fails when the material does not have [`SrtpProfile::keying_material_len`] bytes.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        SessionKeys::from_keying_material(profile, material, local.peer(), SRTP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from the peer's master key and master salt.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn with_master_key(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpError> {
        SessionKeys::from_master_key(profile, master_key, master_salt, SRTP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from session keys, skipping the key derivation; `auth_key` is empty for an AEAD
    /// profile.
    ///
    /// # Errors
    ///
    /// Fails when a key or the salt does not have the length of the profile.
    pub fn with_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        SessionKeys::from_session_keys(profile, cipher_key, salt, auth_key).map(Self::new)
    }

    fn new(keys: SessionKeys) -> Self {
        Self {
            keys,
            streams: Vec::new(),
        }
    }

    /// Authenticates, replay-checks and decrypts one SRTP packet, returning the RTP packet.
    ///
    /// # Errors
    ///
    /// Fails on a truncated or non-RTP packet, a tag mismatch, a replay, or a new source past [`MAX_STREAMS`].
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
        // The state stays provisional until the packet authenticates (RFC 3711 section 3.3, steps 5 and 7).
        let mut state = known.map_or_else(|| StreamState::first(ssrc, seq), |position| self.streams[position]);
        let index = state.replay.estimate_index(seq);
        state.replay.check(index)?;
        let (roc, seq) = split_packet_index(index)?;

        let out = self.keys.unprotect(packet, header_len, ssrc, (roc, seq), roc)?;

        state.replay.accept(index);
        match known {
            Some(position) => self.streams[position] = state,
            None => self.streams.push(state),
        }
        Ok(out)
    }
}

/// Send-side SRTP context, keyed with this endpoint's write keys.
///
/// It keeps a rollover counter per SSRC and estimates the index of each packet as its receiver does, so a sequence
/// number below the highest one sent is sent again with the rollover counter of its own cycle rather than counted as
/// a wrap.
pub struct SrtpSender {
    keys: SessionKeys,
    streams: Vec<StreamState>,
}

impl fmt::Debug for SrtpSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpSender")
            .field("streams", &self.streams.len())
            .finish_non_exhaustive()
    }
}

impl SrtpSender {
    /// Builds the context of `profile` from the DTLS-SRTP keying material, keyed with this endpoint's write keys.
    ///
    /// # Errors
    ///
    /// Fails when the material does not have [`SrtpProfile::keying_material_len`] bytes.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        SessionKeys::from_keying_material(profile, material, local, SRTP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from this endpoint's master key and master salt.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn with_master_key(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpError> {
        SessionKeys::from_master_key(profile, master_key, master_salt, SRTP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from session keys, skipping the key derivation; `auth_key` is empty for an AEAD
    /// profile.
    ///
    /// # Errors
    ///
    /// Fails when a key or the salt does not have the length of the profile.
    pub fn with_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        SessionKeys::from_session_keys(profile, cipher_key, salt, auth_key).map(Self::new)
    }

    fn new(keys: SessionKeys) -> Self {
        Self {
            keys,
            streams: Vec::new(),
        }
    }

    /// Encrypts and authenticates one RTP packet.
    ///
    /// # Errors
    ///
    /// Fails on a truncated or non-RTP packet.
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
        let position = match self.streams.iter().position(|state| state.ssrc == ssrc) {
            Some(position) => position,
            None => {
                self.streams.push(StreamState::first(ssrc, seq));
                self.streams.len() - 1
            }
        };
        let state = &mut self.streams[position];
        let index = state.replay.estimate_index(seq);
        if state.replay.highest() < index {
            state.replay.accept(index);
        }
        let (roc, seq) = split_packet_index(index)?;
        let mut out = packet.to_vec();
        self.keys.protect(&mut out, header_len, ssrc, (roc, seq), roc)?;
        Ok(out)
    }
}

/// SRTP packet transform of one direction, without the rollover counter and replay state of [`SrtpSender`] and
/// [`SrtpReceiver`].
///
/// The caller chooses the 48-bit packet index, the SSRC of the IV, where the encrypted part starts, and the rollover
/// counter the HMAC-SHA1 tag of AES-CM authenticates after the packet ([RFC 3711] section 4.2).
/// [RFC 3711] takes the packet's own SSRC, the end of the RTP header, and `index >> 16` for the authenticated
/// rollover counter; a transport that numbers its packets another way, such as the Nano transport's SRTP filter,
/// chooses each of them.
/// An AEAD profile authenticates the part before the encrypted one as additional data and ignores the authenticated
/// rollover counter.
///
/// [RFC 3711]: https://www.rfc-editor.org/rfc/rfc3711#section-4.2
pub struct SrtpPacketCipher {
    keys: SessionKeys,
}

impl fmt::Debug for SrtpPacketCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpPacketCipher")
            .field("tag_len", &self.keys.tag_len())
            .finish_non_exhaustive()
    }
}

impl SrtpPacketCipher {
    /// Builds the transform of `profile` from a master key and master salt.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn with_master_key(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpError> {
        SessionKeys::from_master_key(profile, master_key, master_salt, SRTP_LABELS).map(|keys| Self { keys })
    }

    /// Builds the transform of `profile` from session keys, skipping the key derivation; `auth_key` is empty for an
    /// AEAD profile.
    ///
    /// # Errors
    ///
    /// Fails when a key or the salt does not have the length of the profile.
    pub fn with_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        SessionKeys::from_session_keys(profile, cipher_key, salt, auth_key).map(|keys| Self { keys })
    }

    /// Length of the tag a protected packet ends with: 10 bytes for AES-CM with HMAC-SHA1-80, 16 for AES-GCM.
    pub fn tag_len(&self) -> usize {
        self.keys.tag_len()
    }

    /// Encrypts `packet` from byte `encrypt_from` with the keystream of `ssrc` and `index`, and appends the tag.
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpError::Truncated`] when the packet is shorter than `encrypt_from`, and with
    /// [`SrtpError::IndexOutOfRange`] when `index` does not fit in 48 bits.
    pub fn protect(
        &self,
        packet: &[u8],
        encrypt_from: usize,
        ssrc: u32,
        index: u64,
        auth_roc: u32,
    ) -> Result<Vec<u8>, SrtpError> {
        let index = split_packet_index(index)?;
        if packet.len() < encrypt_from {
            return Err(SrtpError::Truncated);
        }
        let mut out = packet.to_vec();
        self.keys.protect(&mut out, encrypt_from, ssrc, index, auth_roc)?;
        Ok(out)
    }

    /// Checks the tag of `packet` and decrypts it from byte `encrypt_from`, returning the packet without its tag.
    ///
    /// The arguments are those the sender passed to [`SrtpPacketCipher::protect`].
    ///
    /// # Errors
    ///
    /// Fails with [`SrtpError::Truncated`] when the packet is shorter than `encrypt_from` and the tag, with
    /// [`SrtpError::IndexOutOfRange`] when `index` does not fit in 48 bits, and with [`SrtpError::Authentication`] when
    /// the tag does not match.
    pub fn unprotect(
        &self,
        packet: &[u8],
        encrypt_from: usize,
        ssrc: u32,
        index: u64,
        auth_roc: u32,
    ) -> Result<Vec<u8>, SrtpError> {
        let index = split_packet_index(index)?;
        if packet.len() < encrypt_from || packet.len() - encrypt_from < self.keys.tag_len() {
            return Err(SrtpError::Truncated);
        }
        self.keys.unprotect(packet, encrypt_from, ssrc, index, auth_roc)
    }
}

/// Splits a 48-bit packet index into its rollover counter and sequence number.
fn split_packet_index(index: u64) -> Result<(u32, u16), SrtpError> {
    if PACKET_INDEX_LIMIT <= index {
        return Err(SrtpError::IndexOutOfRange);
    }
    let [_, _, r0, r1, r2, r3, s0, s1] = index.to_be_bytes();
    Ok((u32::from_be_bytes([r0, r1, r2, r3]), u16::from_be_bytes([s0, s1])))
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
    ///
    /// # Errors
    ///
    /// Fails when the material does not have [`SrtpProfile::keying_material_len`] bytes.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        SessionKeys::from_keying_material(profile, material, local, SRTCP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from this endpoint's master key and master salt.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn with_master_key(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpError> {
        SessionKeys::from_master_key(profile, master_key, master_salt, SRTCP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from SRTCP session keys, skipping the key derivation; `auth_key` is empty for an
    /// AEAD profile.
    ///
    /// # Errors
    ///
    /// Fails when a key or the salt does not have the length of the profile.
    pub fn with_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        SessionKeys::from_session_keys(profile, cipher_key, salt, auth_key).map(Self::new)
    }

    fn new(keys: SessionKeys) -> Self {
        Self { keys, index: 0 }
    }

    /// Encrypts and authenticates one RTCP compound packet.
    ///
    /// # Errors
    ///
    /// Fails on a truncated or non-RTCP packet.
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
    /// Sender SSRC and the replay window of its SRTCP indexes.
    streams: Vec<(u32, ReplayWindow)>,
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
    ///
    /// # Errors
    ///
    /// Fails when the material does not have [`SrtpProfile::keying_material_len`] bytes.
    pub fn with_profile(profile: SrtpProfile, material: &[u8], local: DtlsSide) -> Result<Self, SrtpError> {
        SessionKeys::from_keying_material(profile, material, local.peer(), SRTCP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from the peer's master key and master salt.
    ///
    /// # Errors
    ///
    /// Fails when the key or salt does not have the length of the profile.
    pub fn with_master_key(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> Result<Self, SrtpError> {
        SessionKeys::from_master_key(profile, master_key, master_salt, SRTCP_LABELS).map(Self::new)
    }

    /// Builds the context of `profile` from SRTCP session keys, skipping the key derivation; `auth_key` is empty for an
    /// AEAD profile.
    ///
    /// # Errors
    ///
    /// Fails when a key or the salt does not have the length of the profile.
    pub fn with_session_keys(
        profile: SrtpProfile,
        cipher_key: &[u8],
        salt: &[u8],
        auth_key: &[u8],
    ) -> Result<Self, SrtpError> {
        SessionKeys::from_session_keys(profile, cipher_key, salt, auth_key).map(Self::new)
    }

    fn new(keys: SessionKeys) -> Self {
        Self {
            keys,
            streams: Vec::new(),
        }
    }

    /// Authenticates, decrypts and replay-checks one SRTCP packet, returning the RTCP compound packet.
    ///
    /// # Errors
    ///
    /// Fails on a truncated or non-RTCP packet, a tag mismatch, a replay, or a new source past [`MAX_STREAMS`].
    pub fn unprotect(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < SRTCP_HEADER_LEN {
            return Err(SrtpError::Truncated);
        }
        if packet[0] >> 6 != 2 {
            return Err(SrtpError::NotRtp);
        }
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let (out, index) = self.keys.unprotect_rtcp(packet)?;
        let index = u64::from(index);
        match self.streams.iter_mut().find(|(stream, _)| *stream == ssrc) {
            Some((_, replay)) => {
                replay.check(index)?;
                replay.accept(index);
            }
            None => {
                if MAX_STREAMS <= self.streams.len() {
                    return Err(SrtpError::TooManyStreams);
                }
                let mut replay = ReplayWindow::fresh(index);
                replay.accept(index);
                self.streams.push((ssrc, replay));
            }
        }
        Ok(out)
    }
}
