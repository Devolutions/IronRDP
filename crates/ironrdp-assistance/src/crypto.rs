//! Cryptographic primitives behind Remote Assistance invitations ([MS-RAI] 6).
//!
//! [MS-RAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rai/

use alloc::vec::Vec;

use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeDecrypt as _, KeyIvInit as _};
use md5::Digest as _;

const SHA1_DIGEST_SIZE: usize = 20;
const AES_128_KEY_SIZE: usize = 16;
const AES_BLOCK_SIZE: usize = 16;
const CRYPT_DERIVE_KEY_PAD_SIZE: usize = 64;

/// Applies RC4 with a 16-byte key, as the PassStub encryption does.
pub(crate) fn rc4(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    use rc4::{KeyInit as _, StreamCipher as _};

    let mut output = data.to_vec();
    rc4::Rc4::new_from_slice(key)
        .expect("RC4 accepts keys of 1 to 256 bytes")
        .apply_keystream(&mut output);
    output
}

/// UTF-16LE bytes of `value`, without a terminator, as Windows hashes and encrypts strings.
pub(crate) fn utf16le_bytes(value: &str) -> Vec<u8> {
    value.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    let mut digest = [0u8; 16];
    digest.copy_from_slice(md5::Md5::digest(data).as_slice());
    digest
}

fn sha1(data: &[u8]) -> [u8; SHA1_DIGEST_SIZE] {
    use sha1::Digest as _;

    let mut digest = [0u8; SHA1_DIGEST_SIZE];
    digest.copy_from_slice(sha1::Sha1::digest(data).as_slice());
    digest
}

/// Derives an AES-128 key from a SHA-1 hash as `CryptDeriveKey` does for a non-SHA-2 hash.
///
/// The key is the start of `SHA1(0x36-pad ^ hash) || SHA1(0x5C-pad ^ hash)`; 16 bytes come from the first digest alone.
fn crypt_derive_key_sha1(hash: &[u8; SHA1_DIGEST_SIZE]) -> [u8; AES_128_KEY_SIZE] {
    let mut pad = [0x36u8; CRYPT_DERIVE_KEY_PAD_SIZE];
    for (byte, hash_byte) in pad.iter_mut().zip(hash) {
        *byte ^= hash_byte;
    }
    let digest = sha1(&pad);
    let mut key = [0u8; AES_128_KEY_SIZE];
    key.copy_from_slice(&digest[..AES_128_KEY_SIZE]);
    key
}

/// Decrypts AES-128-CBC data with a zero IV and PKCS#7 padding under a key derived from `SHA1(UTF-16LE(password))`.
///
/// Returns `None` when the data is not a whole number of blocks or the padding is wrong, which a wrong password usually causes.
pub(crate) fn aes_decrypt_with_password(password: &str, encrypted: &[u8]) -> Option<Vec<u8>> {
    let key = crypt_derive_key_sha1(&sha1(&utf16le_bytes(password)));
    let iv = [0u8; AES_BLOCK_SIZE];
    let decryptor = cbc::Decryptor::<aes::Aes128>::new_from_slices(&key, &iv).ok()?;
    decryptor.decrypt_padded_vec::<Pkcs7>(encrypted).ok()
}
