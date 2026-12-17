//! Legacy RC4 connections follow [MS-RDPBCGR] section 5.3, "Standard RDP Security".
//! Use TLS or CredSSP instead whenever possible.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use std::sync::{Arc, Mutex};

use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::rdp::server_license::ServerCertificate;
use ironrdp_pdu::rdp::server_license::cert::CertificateType;
use md5::{Digest as _, Md5};
use rc4::{KeyInit as _, Rc4, StreamCipher as _};
use sha1::{Digest as _, Sha1};
use subtle::ConstantTimeEq as _;

mod framing;

const PAD1: [u8; 40] = [0x36; 40];
const PAD2: [u8; 48] = [0x5c; 48];
const SALT_40: [u8; 3] = [0xd1, 0x26, 0x9e];

fn rc4(key: &[u8]) -> Rc4 {
    Rc4::new_from_slice(key).expect("RDP uses 8-byte or 16-byte RC4 keys")
}

fn md5(data: &[u8]) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(data);
    h.finalize().into()
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize().into()
}

struct RdpSecurity {
    level: EncryptionLevel,
    key_len: usize,
    sign_key: Vec<u8>,
    encrypt_key: Vec<u8>,
    decrypt_key: Vec<u8>,
    enc_update_key: Vec<u8>,
    dec_update_key: Vec<u8>,
    salt_len: usize,

    enc_rc4: Rc4,
    dec_rc4: Rc4,
    enc_use: u32,
    dec_use: u32,
    // Salted MAC counts persist across key updates in each direction.
    dec_total: u32,
    enc_total: u32,
    secure_checksum: bool,
    failed: bool,
}

impl core::fmt::Debug for RdpSecurity {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RdpSecurity")
            .field("level", &self.level)
            .field("key_len", &self.key_len)
            .field("enc_use", &self.enc_use)
            .field("dec_use", &self.dec_use)
            .field("dec_total", &self.dec_total)
            .field("enc_total", &self.enc_total)
            .field("secure_checksum", &self.secure_checksum)
            .finish_non_exhaustive()
    }
}

impl RdpSecurity {
    fn new(
        client_random: &[u8; 32],
        server_random: &[u8; 32],
        method: EncryptionMethod,
        level: EncryptionLevel,
    ) -> Result<Self, SecurityError> {
        let salt_len = match (level, method) {
            (EncryptionLevel::Low | EncryptionLevel::ClientCompatible, EncryptionMethod::BIT_40) => 3,
            (EncryptionLevel::Low | EncryptionLevel::ClientCompatible, EncryptionMethod::BIT_56) => 1,
            (
                EncryptionLevel::Low | EncryptionLevel::ClientCompatible | EncryptionLevel::High,
                EncryptionMethod::BIT_128,
            ) => 0,
            _ => return Err(SecurityError::UnsupportedMethod),
        };
        let pre = [&client_random[..24], &server_random[..24]].concat();

        let salted_hash = |master: &[u8], tag: &[u8]| -> [u8; 16] {
            md5(&[master, &sha1(&[tag, master, client_random, server_random].concat())[..]].concat())
        };

        let master = [
            salted_hash(&pre, b"A"),
            salted_hash(&pre, b"BB"),
            salted_hash(&pre, b"CCC"),
        ]
        .concat();
        let key_len = if salt_len == 0 { 16 } else { 8 };
        let reduce = |mut key: [u8; 16]| {
            key[..salt_len].copy_from_slice(&SALT_40[..salt_len]);
            key[..key_len].to_vec()
        };
        let final_hash = |tag| md5(&[&salted_hash(&master, tag)[..], client_random, server_random].concat());
        let sign_key = reduce(salted_hash(&master, b"X"));
        let decrypt_key = reduce(final_hash(b"YY"));
        let encrypt_key = reduce(final_hash(b"ZZZ"));

        Ok(Self {
            level,
            key_len,
            sign_key,
            salt_len,
            enc_update_key: encrypt_key.clone(),
            enc_rc4: rc4(&encrypt_key),
            encrypt_key,
            dec_update_key: decrypt_key.clone(),
            dec_rc4: rc4(&decrypt_key),
            decrypt_key,
            enc_use: 0,
            dec_use: 0,
            dec_total: 0,
            enc_total: 0,
            secure_checksum: false,
            failed: false,
        })
    }

    fn update_key(&self, key: &[u8], update_key: &[u8]) -> Vec<u8> {
        let sha = sha1(&[update_key, &PAD1, key].concat());
        let mut out = md5(&[update_key, &PAD2, &sha].concat())[..self.key_len].to_vec();
        rc4(&out).apply_keystream(&mut out);
        out[..self.salt_len].copy_from_slice(&SALT_40[..self.salt_len]);
        out
    }

    /// Salted signatures append the cumulative packet count to the SHA-1 input.
    fn mac(&self, data: &[u8], count: Option<u32>) -> [u8; 8] {
        let k = &self.sign_key;
        let len = u32::try_from(data.len()).expect("an RDP frame fits in a 32-bit length");
        let mut sha = Sha1::new();
        sha.update(k);
        sha.update(PAD1);
        sha.update(len.to_le_bytes());
        sha.update(data);
        if let Some(count) = count {
            sha.update(count.to_le_bytes());
        }
        let mut md = Md5::new();
        md.update(k);
        md.update(PAD2);
        md.update(sha.finalize());
        md.finalize()[..8].try_into().expect("MD5 produces 16 bytes")
    }

    fn encrypt(&mut self, data: &mut [u8]) {
        self.enc_rc4.apply_keystream(data);
        self.enc_use += 1;
        self.enc_total = self.enc_total.wrapping_add(1);
        if self.enc_use == 4096 {
            self.encrypt_key = self.update_key(&self.encrypt_key, &self.enc_update_key);
            self.enc_use = 0;
            self.enc_rc4 = rc4(&self.encrypt_key);
        }
    }

    fn decrypt_checked(&mut self, cipher: &[u8], wire_mac: &[u8], salted: bool) -> Result<Vec<u8>, SecurityError> {
        let mut plaintext = cipher.to_vec();
        self.dec_rc4.apply_keystream(&mut plaintext);
        let expected = self.mac(&plaintext, salted.then_some(self.dec_total));
        if !bool::from(expected.ct_eq(wire_mac)) {
            // A failed packet invalidates the stream for every holder, including reactivation.
            self.failed = true;
            return Err(SecurityError::InvalidMac);
        }
        self.dec_total = self.dec_total.wrapping_add(1);
        self.dec_use += 1;
        if self.dec_use == 4096 {
            self.decrypt_key = self.update_key(&self.decrypt_key, &self.dec_update_key);
            self.dec_use = 0;
            self.dec_rc4 = rc4(&self.decrypt_key);
        }
        Ok(plaintext)
    }
}

/// One connection's RC4 streams, shared across licensing, activation and the active session.
/// Serialize encoding and sending in the same order across all clones.
/// The lock protects cipher state, not the order in which a transport sends the resulting bytes.
#[derive(Debug, Clone)]
pub struct SharedSecurity(Arc<Mutex<RdpSecurity>>);

/// Encrypts the client random with the little-endian RSA key in a proprietary RDP certificate.
/// X.509 certificate chains are not supported.
/// See [MS-RDPBCGR] section 5.3.4.1, "Encrypting Client Random".
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
pub fn encrypt_client_random(server_cert: &[u8], client_random: &[u8; 32]) -> Result<Vec<u8>, SecurityError> {
    let mut src = ReadCursor::new(server_cert);
    let certificate = decode_cursor::<ServerCertificate>(&mut src).map_err(|_| SecurityError::InvalidCertificate)?;
    let CertificateType::Proprietary(cert) = certificate.certificate else {
        return Err(SecurityError::UnsupportedCertificate);
    };
    if !src.is_empty() {
        return Err(SecurityError::InvalidCertificate);
    }
    cert.public_key
        .encrypt_client_random(client_random)
        .map_err(|_| SecurityError::InvalidCertificate)
}

/// Errors that stop a Standard RDP Security exchange or session.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecurityError {
    UnsupportedMethod,
    InvalidCertificate,
    UnsupportedCertificate,
    InvalidMac,
    InvalidFrame,
    MissingEncryption,
    InvalidState,
}

impl core::fmt::Display for SecurityError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::UnsupportedMethod => "unsupported RDP encryption method or level",
            Self::InvalidCertificate => "invalid RDP server certificate or RSA public key",
            Self::UnsupportedCertificate => "X.509 chains are not supported for Standard RDP Security",
            Self::InvalidMac => "RDP packet MAC mismatch",
            Self::InvalidFrame => "invalid RDP security frame",
            Self::MissingEncryption => "expected an encrypted RDP packet",
            Self::InvalidState => "RDP security context is no longer usable",
        })
    }
}

impl core::error::Error for SecurityError {}
