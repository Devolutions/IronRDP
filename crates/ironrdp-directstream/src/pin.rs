//! DTLS peer certificate pinning.
//!
//! When pinning is in effect, each side learns the other's DTLS certificate through orchestration:
//! the client sends its own as `clientCertificate` and receives the session host's as `serverCertificate`.
//! The DTLS handshake then succeeds only if the peer presents exactly that certificate; there is no PKI validation.
//!
//! [`Fingerprint`] formats the same certificate as the SHA-256 fingerprint carried by the SDP `fingerprint` attribute
//! (see [RFC 8122] section 5, "Fingerprint Attribute").
//!
//! [RFC 8122]: https://www.rfc-editor.org/rfc/rfc8122#section-5

use core::fmt;
use core::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest as _, Sha256};

/// Error raised while building or checking a [`CertificatePin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinError {
    /// The pinned certificate is empty.
    Empty,
    /// The pinned certificate is not valid Base64.
    InvalidBase64,
    /// The peer presented a certificate other than the pinned one.
    Mismatch,
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "pinned certificate is empty",
            Self::InvalidBase64 => "pinned certificate is not valid Base64",
            Self::Mismatch => "peer certificate does not match the pinned certificate",
        })
    }
}

impl core::error::Error for PinError {}

/// The exact DER certificate a DTLS peer must present.
#[derive(Clone, PartialEq, Eq)]
pub struct CertificatePin {
    /// INVARIANT: not empty.
    der: Vec<u8>,
}

impl fmt::Debug for CertificatePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CertificatePin").field(&self.fingerprint()).finish()
    }
}

impl CertificatePin {
    /// Pins a DER certificate.
    pub fn from_der(der: Vec<u8>) -> Result<Self, PinError> {
        if der.is_empty() {
            return Err(PinError::Empty);
        }
        Ok(Self { der })
    }

    /// Pins a certificate given as standard padded Base64 of its DER encoding, as `serverCertificate` carries it.
    pub fn from_base64(encoded: &str) -> Result<Self, PinError> {
        let der = STANDARD.decode(encoded).map_err(|_| PinError::InvalidBase64)?;
        Self::from_der(der)
    }

    /// The pinned DER certificate.
    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// Accepts `presented` only if it is byte-for-byte the pinned certificate.
    // UNTESTED: that the Windows App check also compares whole DER certificates rather than, say, public keys;
    // the expected certificate is handed to the stack as DER, but the comparison itself runs inside the stack.
    pub fn verify(&self, presented: &[u8]) -> Result<(), PinError> {
        if presented == self.der.as_slice() {
            Ok(())
        } else {
            Err(PinError::Mismatch)
        }
    }

    /// SHA-256 fingerprint of the pinned certificate.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_certificate(&self.der)
    }
}

/// Encodes a DER certificate the way `clientCertificate` carries it: standard padded Base64.
pub fn encode_certificate(der: &[u8]) -> String {
    STANDARD.encode(der)
}

/// SHA-256 certificate fingerprint.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sdp_value())
    }
}

impl Fingerprint {
    /// Hash function token of the SDP `fingerprint` attribute for this fingerprint.
    pub const HASH_FUNCTION: &'static str = "sha-256";

    /// Fingerprint of a DER certificate.
    pub fn of_certificate(der: &[u8]) -> Self {
        Self(Sha256::digest(der).into())
    }

    /// Wraps a raw SHA-256 digest.
    pub fn from_bytes(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// The raw SHA-256 digest.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Formats the SDP `fingerprint` attribute value: `sha-256` and the digest as colon-separated uppercase hex pairs.
    pub fn to_sdp_value(&self) -> String {
        let mut out = String::with_capacity(Self::HASH_FUNCTION.len() + 1 + 3 * self.0.len());
        out.push_str(Self::HASH_FUNCTION);
        out.push(' ');
        for (index, byte) in self.0.iter().enumerate() {
            if index != 0 {
                out.push(':');
            }
            let _ = write!(out, "{byte:02X}");
        }
        out
    }

    /// Parses an SDP `fingerprint` attribute value; the hash function token and hex digits are case-insensitive.
    ///
    /// Returns `None` for another hash function or a malformed digest.
    pub fn from_sdp_value(value: &str) -> Option<Self> {
        let (hash_function, digest) = value.trim().split_once(' ')?;
        if !hash_function.eq_ignore_ascii_case(Self::HASH_FUNCTION) {
            return None;
        }
        let mut out = [0u8; 32];
        let mut pairs = digest.trim().split(':');
        for byte in &mut out {
            let pair = pairs.next()?;
            if !(pair.len() == 2 && pair.bytes().all(|c| c.is_ascii_hexdigit())) {
                return None;
            }
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        if pairs.next().is_some() {
            return None;
        }
        Some(Self(out))
    }
}
