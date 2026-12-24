use std::io;
use std::sync::Arc;

use ironrdp_tls::CertificateValidation;
use rstest::rstest;
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{self, SupportedProtocolVersion};

/// A self-signed certificate for `localhost` that expired on 2026-01-21, and its RSA key of 2048 bits.
fn expired_self_signed_identity() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    (
        CertificateDer::from_pem_slice(include_bytes!("certs/server-cert.pem")).expect("parse the certificate"),
        PrivateKeyDer::from_pem_slice(include_bytes!("certs/server-key.pem")).expect("parse the key"),
    )
}

/// Connects as a client that accepts any certificate to a server that shows `certificate` and signs with `key`.
async fn connect(
    version: &'static SupportedProtocolVersion,
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> io::Result<ironrdp_tls::NegotiatedTls> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = provider
        .key_provider
        .load_private_key(key)
        .expect("load the server key");
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .expect("select the protocol version")
        .with_no_client_auth()
        // `with_single_cert` refuses a key that is not the one of the certificate.
        .with_cert_resolver(Arc::new(FixedIdentity(Arc::new(CertifiedKey::new(
            vec![certificate],
            key,
        )))));

    let (client, server) = tokio::io::duplex(16 * 1024);
    let (client, _) = tokio::join!(
        async {
            ironrdp_tls::upgrade_with_certificate_validation(
                client,
                "another-name.example",
                CertificateValidation::DangerouslyAcceptInvalidCertificate,
            )
            .await
            .map(|(stream, _)| ironrdp_tls::negotiated(&stream))
        },
        tokio_rustls::TlsAcceptor::from(Arc::new(config)).accept(server),
    );
    return client;

    #[derive(Debug)]
    struct FixedIdentity(Arc<CertifiedKey>);

    impl ResolvesServerCert for FixedIdentity {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }
}

// oracle: spec RFC 5246 §7.4.3
// oracle: spec RFC 8446 §4.4.3
#[rstest]
#[case::tls_1_2(&rustls::version::TLS12)]
#[case::tls_1_3(&rustls::version::TLS13)]
#[tokio::test]
async fn accepting_any_certificate_still_requires_its_private_key(#[case] version: &'static SupportedProtocolVersion) {
    let (_, key) = expired_self_signed_identity();
    let issued = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256).expect("generate another RSA key");
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .and_then(|params| params.self_signed(&issued))
        .expect("self-sign the certificate");

    let error = connect(version, certificate.der().clone(), key)
        .await
        .expect_err("the server does not have the key of its certificate");

    let error = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<rustls::Error>())
        .expect("a rustls error");
    assert_eq!(
        *error,
        rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature)
    );
}

// oracle: mutant validating the chain, the name or the dates of the certificate under the accept-any policy
#[rstest]
#[case::tls_1_2(&rustls::version::TLS12, "TLSv1_2")]
#[case::tls_1_3(&rustls::version::TLS13, "TLSv1_3")]
#[tokio::test]
async fn an_expired_self_signed_certificate_for_another_name_is_accepted(
    #[case] version: &'static SupportedProtocolVersion,
    #[case] negotiated: &str,
) {
    let (certificate, key) = expired_self_signed_identity();

    let tls = connect(version, certificate, key)
        .await
        .expect("the server has the key");

    assert_eq!(tls.version.as_deref(), Some(negotiated));
}

// oracle: mutant offering or accepting only RSA signatures under the accept-any policy
#[rstest]
#[case::tls_1_2(&rustls::version::TLS12)]
#[case::tls_1_3(&rustls::version::TLS13)]
#[tokio::test]
async fn a_self_signed_ecdsa_certificate_is_accepted(#[case] version: &'static SupportedProtocolVersion) {
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("self-sign the certificate");
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into();

    connect(version, identity.cert.der().clone(), key)
        .await
        .expect("the server has the key");
}
