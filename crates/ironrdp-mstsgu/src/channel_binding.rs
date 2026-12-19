//! TLS channel binding for RD Gateway HTTP authentication.
//!
//! A gateway that enforces Extended Protection for Authentication rejects an NTLM or Negotiate token unless it carries
//! the [`tls-server-end-point`] binding of the TLS connection it was sent on.
//! Windows' own client always sends it.
//!
//! [`tls-server-end-point`]: https://www.rfc-editor.org/rfc/rfc5929#section-4

use sha2::{Digest as _, Sha256, Sha384, Sha512};
use x509_cert::der::Encode as _;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::oid::db::rfc5912::{
    ECDSA_WITH_SHA_256, ECDSA_WITH_SHA_384, ECDSA_WITH_SHA_512, MD_5_WITH_RSA_ENCRYPTION, SHA_1_WITH_RSA_ENCRYPTION,
    SHA_256_WITH_RSA_ENCRYPTION, SHA_384_WITH_RSA_ENCRYPTION, SHA_512_WITH_RSA_ENCRYPTION,
};

/// `ecdsa-with-SHA1`, which the RFC 5912 database leaves out.
const ECDSA_WITH_SHA_1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.4.1");

/// The [`tls-server-end-point`] channel binding of the gateway's certificate.
///
/// Returns `None` when the signature algorithm has no hash this function knows, such as RSASSA-PSS or EdDSA.
/// The token then goes out without a binding.
///
/// [`tls-server-end-point`]: https://www.rfc-editor.org/rfc/rfc5929#section-4.1
pub(crate) fn tls_server_end_point(certificate: &x509_cert::Certificate) -> Option<Vec<u8>> {
    // UNTESTED: the hash covers the certificate as the gateway sent it, which a re-encoding matches only when the gateway
    // sent valid DER.
    // `ironrdp-tls` returns the parsed certificate alone, so a certificate that encodes a default value explicitly, such
    // as `critical = FALSE`, gets a binding the gateway does not expect.
    // When that happens, return the received bytes from `ironrdp-tls` and hash them.
    let der = certificate.to_der().ok()?;

    // RFC 5929 section 4.1 replaces MD5 and SHA-1 with SHA-256.
    let hash = match certificate.signature_algorithm().oid {
        MD_5_WITH_RSA_ENCRYPTION
        | SHA_1_WITH_RSA_ENCRYPTION
        | SHA_256_WITH_RSA_ENCRYPTION
        | ECDSA_WITH_SHA_1
        | ECDSA_WITH_SHA_256 => Sha256::digest(&der).to_vec(),
        SHA_384_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_384 => Sha384::digest(&der).to_vec(),
        SHA_512_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_512 => Sha512::digest(&der).to_vec(),
        algorithm => {
            log::debug!("No tls-server-end-point binding for signature algorithm {algorithm}");
            return None;
        }
    };

    Some([b"tls-server-end-point:".as_slice(), &hash].concat())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use rstest::rstest;
    use x509_cert::der::Decode as _;

    use super::*;

    const RSA_SHA256: &str = include_str!("../../ironrdp-tls/tests/certs/server-cert.pem");
    const ECDSA_SHA384: &str = include_str!("../tests/certs/gateway-ecdsa-p384.pem");

    /// DER of the `sha256WithRSAEncryption` object identifier, 1.2.840.113549.1.1.11.
    const SHA256_RSA_DER: [u8; 11] = [0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];

    fn der(pem: &str) -> Vec<u8> {
        let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect();
        STANDARD.decode(body).expect("fixture is base64")
    }

    fn certificate(der: &[u8]) -> x509_cert::Certificate {
        x509_cert::Certificate::from_der(der).expect("certificate")
    }

    fn binding(hash: &[u8]) -> Vec<u8> {
        [b"tls-server-end-point:".as_slice(), hash].concat()
    }

    /// The RSA fixture relabelled as signed with the `1.2.840.113549.1.1.<last>` algorithm.
    ///
    /// The arc keeps its length, so the DER stays valid.
    /// The signature does not enter the binding.
    fn signed_with_rsa_arc(last: u8) -> Vec<u8> {
        let mut der = der(RSA_SHA256);
        let mut replaced = 0;
        let mut i = 0;
        while i + SHA256_RSA_DER.len() <= der.len() {
            if der[i..i + SHA256_RSA_DER.len()] == SHA256_RSA_DER {
                der[i + SHA256_RSA_DER.len() - 1] = last;
                replaced += 1;
            }
            i += 1;
        }
        assert_eq!(
            replaced, 2,
            "the fixture names its algorithm in the TBS and the outer certificate"
        );
        der
    }

    // oracle: spec RFC 5929 §4.1
    // oracle: reference `openssl x509 -outform der | sha256sum` and `sha384sum` of the fixtures
    #[rstest]
    #[case::sha256_with_rsa(RSA_SHA256, &[
        0x8a, 0x26, 0x73, 0x87, 0x13, 0x74, 0xd5, 0xad, 0x8c, 0x80, 0xd0, 0x99, 0x2c, 0x89, 0x2a, 0x08, 0x18, 0x54,
        0xda, 0x02, 0xba, 0x77, 0x1a, 0xe8, 0x83, 0xdc, 0x90, 0x00, 0x3e, 0x05, 0x58, 0x69,
    ])]
    #[case::ecdsa_with_sha384(ECDSA_SHA384, &[
        0xa8, 0xb6, 0x1c, 0x1d, 0xeb, 0x7e, 0x0c, 0x5c, 0x3f, 0xe5, 0x15, 0x96, 0x29, 0xa6, 0xa9, 0x33, 0x3f, 0x0c,
        0x52, 0x5b, 0xf8, 0xaf, 0x52, 0xd4, 0x00, 0x4a, 0x54, 0x3b, 0x1b, 0x5e, 0x1a, 0xf3, 0xb7, 0xd1, 0x01, 0xfa,
        0x2d, 0xed, 0xb0, 0x5a, 0xa6, 0x8b, 0xb9, 0xe3, 0xe8, 0x7e, 0x51, 0x93,
    ])]
    fn binds_with_the_certificate_hash(#[case] pem: &str, #[case] hash: &[u8]) {
        assert_eq!(tls_server_end_point(&certificate(&der(pem))), Some(binding(hash)));
    }

    // oracle: spec RFC 5929 §4.1
    #[rstest]
    #[case::md5_with_rsa(0x04, |der: &[u8]| Sha256::digest(der).to_vec())]
    #[case::sha1_with_rsa(0x05, |der: &[u8]| Sha256::digest(der).to_vec())]
    #[case::sha384_with_rsa(0x0c, |der: &[u8]| Sha384::digest(der).to_vec())]
    #[case::sha512_with_rsa(0x0d, |der: &[u8]| Sha512::digest(der).to_vec())]
    fn binds_with_the_hash_rfc_5929_assigns(#[case] last_arc: u8, #[case] hash: fn(&[u8]) -> Vec<u8>) {
        let der = signed_with_rsa_arc(last_arc);

        assert_eq!(tls_server_end_point(&certificate(&der)), Some(binding(&hash(&der))));
    }
}
