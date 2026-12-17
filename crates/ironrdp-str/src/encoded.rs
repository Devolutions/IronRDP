//! Unframed text and opaque credentials whose encoding is selected by the packet.
//! In the [Info Packet], INFO_UNICODE selects UTF-16LE and otherwise CodePage selects the ANSI mapping.
//!
//! [Info Packet]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
//!
//! Field lengths and terminators belong to the enclosing protocol.

#[cfg(not(feature = "std"))]
use alloc::string::String;
#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use core::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// The encoding selected by the enclosing packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// UTF-16 little endian.
    Unicode,
    /// Windows code page number, including zero for an unspecified page.
    Ansi(u32),
}

/// Conversion failed without substituting characters or exposing the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// A mapping was unavailable or the input was not representable.
    InvalidEncoding,
    /// An embedded null would truncate the text.
    EmbeddedNul,
}

impl fmt::Display for ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidEncoding => "invalid text or unavailable code page",
            Self::EmbeddedNul => "embedded null in text",
        })
    }
}

impl core::error::Error for ConversionError {}

/// Wire bytes with their original encoding.
/// No validation occurs until text access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedString {
    encoding: Encoding,
    bytes: Vec<u8>,
}

impl EncodedString {
    /// Retains the payload verbatim, excluding protocol framing.
    /// For Client Info supply exactly the declared bytes without the mandatory terminator.
    #[must_use]
    pub fn from_wire(encoding: Encoding, bytes: Vec<u8>) -> Self {
        Self { encoding, bytes }
    }

    /// Encodes Unicode or explicit UTF-8 (65001).
    /// Other pages require a mapping.
    pub fn from_native(encoding: Encoding, text: &str) -> Result<Self, ConversionError> {
        Self::from_native_with(encoding, text, |_, _| None)
    }

    /// Supplies a strict encoder for other code pages.
    /// Return None for unmappable input.
    pub fn from_native_with(
        encoding: Encoding,
        text: &str,
        encode: impl FnOnce(u32, &str) -> Option<Vec<u8>>,
    ) -> Result<Self, ConversionError> {
        let mut encode = Some(encode);
        Self::encode_text(encoding, text, &mut |page, input| encode.take()?(page, input))
    }

    // Keep conversion code shared across callback types.
    fn encode_text(
        encoding: Encoding,
        text: &str,
        encode: &mut dyn FnMut(u32, &str) -> Option<Vec<u8>>,
    ) -> Result<Self, ConversionError> {
        if text.contains('\0') {
            return Err(ConversionError::EmbeddedNul);
        }
        let bytes = match encoding {
            Encoding::Unicode => {
                let mut bytes = Vec::with_capacity(crate::utf16_byte_len(text));
                bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                bytes
            }
            Encoding::Ansi(65001) => text.as_bytes().to_vec(),
            Encoding::Ansi(page) => {
                let mut bytes = encode(page, text).ok_or(ConversionError::InvalidEncoding)?;
                if bytes.contains(&0) {
                    bytes.zeroize();
                    return Err(ConversionError::EmbeddedNul);
                }
                bytes
            }
        };
        Ok(Self { encoding, bytes })
    }

    /// Returns the encoding to check against the packet before writing.
    #[must_use]
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Returns the original payload without conversion.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Decodes Unicode or explicit UTF-8 (65001).
    /// Other pages require a mapping.
    pub fn to_native(&self) -> Result<String, ConversionError> {
        self.to_native_with(|_, _| None)
    }

    /// Supplies a strict decoder for other pages.
    /// Return None for unsupported or invalid input.
    pub fn to_native_with(&self, decode: impl FnOnce(u32, &[u8]) -> Option<String>) -> Result<String, ConversionError> {
        let mut decode = Some(decode);
        self.decode_text(&mut |page, input| decode.take()?(page, input))
    }

    // Share the conversion loop across all caller-provided code-page mappings.
    fn decode_text(&self, decode: &mut dyn FnMut(u32, &[u8]) -> Option<String>) -> Result<String, ConversionError> {
        let mut text = match self.encoding {
            Encoding::Unicode => {
                let pairs = self.bytes.chunks_exact(2);
                if !pairs.remainder().is_empty() {
                    return Err(ConversionError::InvalidEncoding);
                }
                // INVARIANT: Each BMP unit needs at most three UTF-8 bytes, and a pair needs four.
                // UNTESTED: Reallocation or early return could leave partial passwords in freed memory.
                // Preserve the three-byte upper bound per unit and wipe the buffer on every error.
                let mut out = Zeroizing::new(String::with_capacity(pairs.len().saturating_mul(3)));
                for ch in char::decode_utf16(pairs.map(|pair| u16::from_le_bytes([pair[0], pair[1]]))) {
                    out.push(ch.map_err(|_| ConversionError::InvalidEncoding)?);
                }
                core::mem::take(&mut *out)
            }
            Encoding::Ansi(65001) => {
                String::from(core::str::from_utf8(&self.bytes).map_err(|_| ConversionError::InvalidEncoding)?)
            }
            Encoding::Ansi(page) => {
                if self.bytes.contains(&0) {
                    return Err(ConversionError::EmbeddedNul);
                }
                decode(page, &self.bytes).ok_or(ConversionError::InvalidEncoding)?
            }
        };
        if text.contains('\0') {
            text.zeroize();
            return Err(ConversionError::EmbeddedNul);
        }
        Ok(text)
    }
}

/// An opaque password or cookie.
/// Only the consumer can decide whether to read it as text.
///
/// ```
/// use ironrdp_str::encoded::{Encoding, SecretString};
/// use zeroize::{Zeroize, ZeroizeOnDrop};
///
/// fn wiped_on_drop<T: ZeroizeOnDrop>() {}
/// wiped_on_drop::<SecretString>();
/// let mut secret = SecretString::from_wire(Encoding::Unicode, vec![65, 0]);
/// secret.zeroize();
/// assert!(secret.as_bytes().is_empty());
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(EncodedString);

impl SecretString {
    /// Preserves a cookie or received payload, even if it happens to be valid text.
    /// Exclude the protocol terminator but keep any null bytes within the declared cookie.
    #[must_use]
    pub fn from_wire(encoding: Encoding, bytes: Vec<u8>) -> Self {
        Self(EncodedString::from_wire(encoding, bytes))
    }

    /// Encodes a password as Unicode or explicit UTF-8.
    pub fn from_native(encoding: Encoding, text: &str) -> Result<Self, ConversionError> {
        EncodedString::from_native(encoding, text).map(Self)
    }

    /// Encodes a password with a strict mapping for other pages.
    pub fn from_native_with(
        encoding: Encoding,
        text: &str,
        encode: impl FnOnce(u32, &str) -> Option<Vec<u8>>,
    ) -> Result<Self, ConversionError> {
        EncodedString::from_native_with(encoding, text, encode).map(Self)
    }

    /// Returns the encoding selected when constructing this payload.
    #[must_use]
    pub fn encoding(&self) -> Encoding {
        self.0.encoding()
    }

    /// Exposes the secret bytes for writing or cookie processing.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// Interprets the payload as a Unicode or explicit UTF-8 password.
    pub fn to_native(&self) -> Result<Zeroizing<String>, ConversionError> {
        self.0.to_native().map(Zeroizing::new)
    }

    /// Interprets the payload as a password with a strict mapping for other pages.
    pub fn to_native_with(
        &self,
        decode: impl FnOnce(u32, &[u8]) -> Option<String>,
    ) -> Result<Zeroizing<String>, ConversionError> {
        self.0.to_native_with(decode).map(Zeroizing::new)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

impl Zeroize for SecretString {
    fn zeroize(&mut self) {
        self.0.bytes.zeroize();
    }
}

impl ZeroizeOnDrop for SecretString {}

impl Drop for SecretString {
    fn drop(&mut self) {
        // UNTESTED: Freed allocations could retain passwords or cookies.
        // Check that every secret buffer is wiped on drop when changing the representation.
        self.zeroize();
    }
}
