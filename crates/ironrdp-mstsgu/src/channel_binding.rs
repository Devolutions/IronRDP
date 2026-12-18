//! TLS channel binding for RD Gateway HTTP authentication.
//!
//! A gateway that enforces Extended Protection for Authentication rejects an NTLM or Negotiate token unless it carries
//! the [`tls-server-end-point`] binding of the TLS connection it was sent on.
//! Windows' own client always sends it.
//!
//! [`tls-server-end-point`]: https://www.rfc-editor.org/rfc/rfc5929#section-4

use sha2::{Digest as _, Sha256, Sha384, Sha512};
use x509_cert::der::oid::db::rfc5912::{
    ECDSA_WITH_SHA_384, ECDSA_WITH_SHA_512, SHA_384_WITH_RSA_ENCRYPTION, SHA_512_WITH_RSA_ENCRYPTION,
};

/// The [`tls-server-end-point`] channel binding of the gateway's `certificate`, received as `certificate_der`.
///
/// [`tls-server-end-point`]: https://www.rfc-editor.org/rfc/rfc5929#section-4.1
pub(crate) fn tls_server_end_point(certificate_der: &[u8], certificate: &x509_cert::Certificate) -> Vec<u8> {
    // Windows hashes with SHA-256 unless an RSA PKCS #1 or ECDSA signature algorithm names SHA-384 or SHA-512, and the
    // gateway compares its own hash with this one.
    // For MD5, SHA-1, SHA-256, SHA-384 and SHA-512 in those two families, RFC 5929 section 4.1 assigns the same hash.
    // It differs for RSASSA-PSS, where Windows uses SHA-256 even when the parameters name SHA-384 or SHA-512.
    let hash = match certificate.signature_algorithm().oid {
        SHA_384_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_384 => Sha384::digest(certificate_der).to_vec(),
        SHA_512_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_512 => Sha512::digest(certificate_der).to_vec(),
        _ => Sha256::digest(certificate_der).to_vec(),
    };

    [b"tls-server-end-point:".as_slice(), &hash].concat()
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use rstest::rstest;
    use x509_cert::der::{Decode as _, Encode as _};

    use super::*;

    const RSA_SHA256: &str = include_str!("../../ironrdp-tls/tests/certs/server-cert.pem");
    const ECDSA_SHA384: &str = include_str!("../tests/certs/gateway-ecdsa-p384.pem");
    const RSASSA_PSS_SHA384: &str = include_str!("../tests/certs/gateway-pss-sha384.pem");
    /// [`RSA_SHA256`] with an extension that encodes `critical = FALSE`, the default value that DER leaves out.
    const EXPLICIT_DEFAULT: &str = include_str!("../../ironrdp-tls/tests/certs/explicit-default-cert.pem");

    /// DER of the `sha256WithRSAEncryption` object identifier, 1.2.840.113549.1.1.11.
    const SHA256_RSA_DER: &[u8] = &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
    /// DER of the `ecdsa-with-SHA384` object identifier, 1.2.840.10045.4.3.3.
    const SHA384_ECDSA_DER: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];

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

    /// The fixture `pem`, signed with `algorithm`, relabelled as signed with the algorithm whose last arc is `last`.
    ///
    /// The arc keeps its length, so the DER stays valid.
    /// The signature does not enter the binding.
    fn relabelled(pem: &str, algorithm: &[u8], last: u8) -> Vec<u8> {
        let mut der = der(pem);
        let mut replaced = 0;
        let mut i = 0;
        while i + algorithm.len() <= der.len() {
            if der[i..].starts_with(algorithm) {
                der[i + algorithm.len() - 1] = last;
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
    // oracle: reference the endpoint binding Windows 11 Schannel returns for this certificate
    // oracle: reference `openssl x509 -outform der | sha256sum` of the fixture
    #[case::rsassa_pss_with_sha384(RSASSA_PSS_SHA384, &[
        0x10, 0xdd, 0xc6, 0xa0, 0x79, 0xe4, 0xd5, 0x06, 0x45, 0x97, 0xcd, 0x98, 0x80, 0xdc, 0x55, 0x7b, 0x94, 0x33,
        0x17, 0x2e, 0x38, 0x01, 0xb2, 0xea, 0xa8, 0xad, 0x28, 0xa8, 0x4a, 0x2d, 0xa0, 0x1a,
    ])]
    fn binds_with_the_certificate_hash(#[case] pem: &str, #[case] hash: &[u8]) {
        let der = der(pem);

        assert_eq!(tls_server_end_point(&der, &certificate(&der)), binding(hash));
    }

    // oracle: spec RFC 5929 §4.1
    #[test]
    fn binds_the_received_bytes_of_a_certificate_that_is_not_der() {
        let received = der(EXPLICIT_DEFAULT);
        let certificate = certificate(&received);
        assert_ne!(
            certificate.to_der().expect("encode the certificate"),
            received,
            "encoding the fixture again must change it"
        );

        assert_eq!(
            tls_server_end_point(&received, &certificate),
            binding(&Sha256::digest(&received))
        );
    }

    // oracle: spec RFC 5929 §4.1
    #[rstest]
    #[case::md5_with_rsa(RSA_SHA256, SHA256_RSA_DER, 0x04, |der: &[u8]| Sha256::digest(der).to_vec())]
    #[case::sha1_with_rsa(RSA_SHA256, SHA256_RSA_DER, 0x05, |der: &[u8]| Sha256::digest(der).to_vec())]
    #[case::sha384_with_rsa(RSA_SHA256, SHA256_RSA_DER, 0x0c, |der: &[u8]| Sha384::digest(der).to_vec())]
    #[case::sha512_with_rsa(RSA_SHA256, SHA256_RSA_DER, 0x0d, |der: &[u8]| Sha512::digest(der).to_vec())]
    #[case::ecdsa_with_sha512(ECDSA_SHA384, SHA384_ECDSA_DER, 0x04, |der: &[u8]| Sha512::digest(der).to_vec())]
    fn binds_with_the_hash_rfc_5929_assigns(
        #[case] pem: &str,
        #[case] algorithm: &[u8],
        #[case] last_arc: u8,
        #[case] hash: fn(&[u8]) -> Vec<u8>,
    ) {
        let der = relabelled(pem, algorithm, last_arc);

        assert_eq!(tls_server_end_point(&der, &certificate(&der)), binding(&hash(&der)));
    }
}
