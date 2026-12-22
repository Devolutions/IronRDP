#[cfg(target_os = "macos")]
use base64 as _;
use ironrdp_tls::{CertificateValidation, upgrade, upgrade_with_certificate_validation};
use tokio::net::{TcpListener, TcpStream};
use tokio_native_tls::TlsAcceptor;
use tokio_native_tls::native_tls::{Identity, TlsAcceptor as NativeTlsAcceptor};
#[cfg(target_os = "macos")]
use x509_cert as _;

#[tokio::test]
async fn default_accepts_self_signed_certificates_and_strict_rejects_them() {
    let identity = Identity::from_pkcs8(
        include_bytes!("certs/server-cert.pem"),
        include_bytes!("certs/server-key.pem"),
    )
    .expect("create TLS identity");
    let acceptor = TlsAcceptor::from(NativeTlsAcceptor::new(identity).expect("create TLS acceptor"));
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind TLS test listener");
    let address = listener.local_addr().expect("TLS test listener address");

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept default TLS client");
        acceptor.accept(stream).await.expect("accept default TLS client");

        let (stream, _) = listener.accept().await.expect("accept strict TLS client");
        let _ = acceptor.accept(stream).await;

        let (stream, _) = listener.accept().await.expect("accept dangerous TLS client");
        acceptor.accept(stream).await.expect("accept dangerous TLS client");
    });

    let (tls_stream, _) = upgrade(
        TcpStream::connect(address).await.expect("connect default TLS client"),
        "localhost",
    )
    .await
    .expect("default validation accepts the self-signed test certificate");
    drop(tls_stream);

    let strict_result = upgrade_with_certificate_validation(
        TcpStream::connect(address).await.expect("connect strict TLS client"),
        "localhost",
        CertificateValidation::Strict,
    )
    .await;
    assert!(
        strict_result.is_err(),
        "strict validation must reject the self-signed test certificate"
    );

    let (tls_stream, _) = upgrade_with_certificate_validation(
        TcpStream::connect(address).await.expect("connect dangerous TLS client"),
        "localhost",
        CertificateValidation::DangerouslyAcceptInvalidCertificate,
    )
    .await
    .expect("dangerous policy accepts the self-signed test certificate");
    drop(tls_stream);

    server.await.expect("TLS test server task");
}

// oracle: spec RFC 5929 §4.1 hashes the certificate as it appears, octet for octet, in the server's Certificate message.
// Security.framework, which the server uses on macOS, might not accept a certificate that is not DER.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn peer_certificate_der_keeps_an_explicitly_encoded_default_value() {
    use base64::Engine as _;
    use x509_cert::der::Encode as _;

    let pem = include_str!("certs/explicit-default-cert.pem");
    let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect();
    let sent = base64::engine::general_purpose::STANDARD
        .decode(body)
        .expect("fixture is base64");
    let identity =
        Identity::from_pkcs8(pem.as_bytes(), include_bytes!("certs/server-key.pem")).expect("create TLS identity");
    let acceptor = TlsAcceptor::from(NativeTlsAcceptor::new(identity).expect("create TLS acceptor"));
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind TLS test listener");
    let address = listener.local_addr().expect("TLS test listener address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept TLS client");
        acceptor.accept(stream).await.expect("accept TLS client")
    });

    let (stream, certificate) = upgrade(
        TcpStream::connect(address).await.expect("connect TLS client"),
        "localhost",
    )
    .await
    .expect("upgrade to TLS");

    assert_ne!(
        certificate.to_der().expect("encode the certificate"),
        sent,
        "encoding the fixture again must change it"
    );
    assert_eq!(
        ironrdp_tls::peer_certificate_der(&stream).expect("peer certificate"),
        sent
    );
    server.await.expect("TLS test server task");
}
