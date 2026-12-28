#![allow(unused_crate_dependencies)]

use core::convert::Infallible;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures_util::StreamExt as _;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ironrdp_mstsgu::GwConnectTarget;
use ironrdp_mstsgu::test_support::GatewayTransport;
use ironrdp_tls::{CertificateValidation, CertificateValidationCallback};
use tokio::sync::oneshot;
use tokio_native_tls::TlsAcceptor;
use tokio_native_tls::native_tls::{Identity, TlsAcceptor as NativeTlsAcceptor};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

type TestBody = BoxBody<Bytes, Infallible>;

const SERVER_CERT: &str = include_str!("../../ironrdp-tls/tests/certs/server-cert.pem");
/// Another certificate for the key of [`SERVER_CERT`]; the channel binding depends only on the certificate.
const IN_CERT: &str = include_str!("certs/gateway-in-rsa.pem");
/// [`SERVER_CERT`] with an extension that encodes `critical = FALSE`, which parsing and encoding it again leaves out.
#[cfg(not(target_os = "macos"))]
const EXPLICIT_DEFAULT_CERT: &str = include_str!("../../ironrdp-tls/tests/certs/explicit-default-cert.pem");

#[tokio::test]
async fn callback_validates_websocket_gateway_tls() {
    let (listener, acceptor) = tls_listener().await;
    let target = gateway_target(listener.local_addr().expect("gateway listener address"));
    let (upgrade_tx, upgrade_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WebSocket TLS client");
        let stream = acceptor.accept(stream).await.expect("accept WebSocket TLS client");
        let upgrade_tx = Arc::new(std::sync::Mutex::new(Some(upgrade_tx)));
        let service = service_fn(move |mut request: Request<hyper::body::Incoming>| {
            let upgrade = hyper::upgrade::on(&mut request);
            let upgrade_tx = Arc::clone(&upgrade_tx);
            async move {
                assert_eq!(request.method(), "RDG_OUT_DATA");
                upgrade_tx
                    .lock()
                    .expect("upgrade sender lock")
                    .take()
                    .expect("one WebSocket request")
                    .send(upgrade)
                    .expect("send WebSocket upgrade");

                let mut response = Response::new(Full::new(Bytes::new()).boxed());
                *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                response
                    .headers_mut()
                    .insert("connection", "Upgrade".parse().expect("connection header"));
                response
                    .headers_mut()
                    .insert("upgrade", "websocket".parse().expect("upgrade header"));
                Ok::<_, Infallible>(response)
            }
        });
        http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await
            .expect("serve WebSocket");
    });

    let callback_hits = Arc::new(AtomicUsize::new(0));
    let callback: CertificateValidationCallback = {
        let callback_hits = Arc::clone(&callback_hits);
        let expected_endpoint = target.gw_endpoint.clone();
        Arc::new(move |_, server_name, _| {
            assert_eq!(server_name, expected_endpoint);
            callback_hits.fetch_add(1, Ordering::SeqCst);
            true
        })
    };
    let mut transport = GatewayTransport::connect_tls(&target, CertificateValidation::Strict, Some(callback))
        .await
        .expect("callback accepts WebSocket gateway certificate");
    let upgraded = upgrade_rx
        .await
        .expect("receive WebSocket upgrade")
        .await
        .expect("upgrade");
    let mut websocket = WebSocketStream::<TokioIo<hyper::upgrade::Upgraded>>::from_raw_socket(
        TokioIo::new(upgraded),
        Role::Server,
        None,
    )
    .await;

    transport.close().await.expect("close WebSocket transport");
    assert!(matches!(
        websocket
            .next()
            .await
            .expect("WebSocket close message")
            .expect("WebSocket close result"),
        Message::Close(_)
    ));
    assert_eq!(callback_hits.load(Ordering::SeqCst), 1);
    server.await.expect("WebSocket server task");
}

#[tokio::test]
async fn callback_validates_both_dual_http_gateway_tls_connections() {
    let (listener, acceptor) = tls_listener().await;
    let target = gateway_target(listener.local_addr().expect("gateway listener address"));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept OUT TLS client");
        let stream = acceptor.accept(stream).await.expect("accept OUT TLS client");
        let out_server = tokio::spawn(async move {
            let service = service_fn(|request: Request<hyper::body::Incoming>| async move {
                assert_eq!(request.method(), "RDG_OUT_DATA");
                Ok::<_, Infallible>(response(StatusCode::OK, Bytes::from_static(b"0123456789")))
            });
            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .expect("serve OUT");
        });

        let (stream, _) = listener.accept().await.expect("accept IN TLS client");
        let stream = acceptor.accept(stream).await.expect("accept IN TLS client");
        let in_server = tokio::spawn(async move {
            let request_count = Arc::new(AtomicUsize::new(0));
            let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                let request_count = Arc::clone(&request_count);
                async move {
                    assert_eq!(request.method(), "RDG_IN_DATA");
                    match request_count.fetch_add(1, Ordering::SeqCst) {
                        0 => Ok::<_, Infallible>(response(StatusCode::OK, Bytes::new())),
                        1 => {
                            request.into_body().collect().await.expect("drain IN request");
                            Ok(response(StatusCode::OK, Bytes::new()))
                        }
                        _ => panic!("unexpected IN request"),
                    }
                }
            });
            http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
                .expect("serve IN");
        });

        out_server.await.expect("OUT server task");
        in_server.await.expect("IN server task");
    });

    let callback_hits = Arc::new(AtomicUsize::new(0));
    let callback: CertificateValidationCallback = {
        let callback_hits = Arc::clone(&callback_hits);
        let expected_endpoint = target.gw_endpoint.clone();
        Arc::new(move |_, server_name, _| {
            assert_eq!(server_name, expected_endpoint);
            callback_hits.fetch_add(1, Ordering::SeqCst);
            true
        })
    };
    let mut transport = GatewayTransport::connect_tls(&target, CertificateValidation::Strict, Some(callback))
        .await
        .expect("callback accepts dual-HTTP gateway certificates");

    assert_eq!(callback_hits.load(Ordering::SeqCst), 2);
    transport.close().await.expect("close dual-HTTP transport");
    server.await.expect("dual-HTTP server task");
}

/// The gateway's half of an NTLM sign-in on one connection that checks the channel binding.
///
/// It refuses an AUTHENTICATE message that carries the binding of another certificate than its own.
struct ProtectedGateway {
    ntlm: sspi::Ntlm,
    credentials: Option<sspi::AuthIdentityBuffers>,
    binding_hash: [u8; 16],
    /// Whether the gateway also refuses an AUTHENTICATE message without a binding.
    requires_binding: bool,
    signed_in: bool,
}

impl ProtectedGateway {
    fn new(certificate: &str) -> Self {
        use sha2::Digest as _;
        use sspi::Sspi as _;

        let body: String = certificate.lines().filter(|line| !line.starts_with("-----")).collect();
        let der = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, body).expect("fixture is base64");
        let application = [b"tls-server-end-point:".as_slice(), &sha2::Sha256::digest(&der)].concat();
        // MsvAvChannelBindings is the MD5 hash of a gss_channel_bindings_struct, here with empty initiator and acceptor
        // addresses.
        let mut bindings = Vec::new();
        for field in [
            0u32,                                             // initiator_addrtype
            0,                                                // initiator_address length
            0,                                                // acceptor_addrtype
            0,                                                // acceptor_address length
            u32::try_from(application.len()).expect("short"), // application_data length
        ] {
            bindings.extend_from_slice(&field.to_le_bytes());
        }
        bindings.extend_from_slice(&application);
        let binding_hash = <md5::Md5 as md5::Digest>::digest(&bindings).into();

        let mut ntlm = sspi::Ntlm::new();
        let identity = sspi::AuthIdentity {
            username: sspi::Username::parse("user").expect("username"),
            password: "pass".to_owned().into(),
        };
        let credentials = ntlm
            .acquire_credentials_handle()
            .with_credential_use(sspi::CredentialUse::Inbound)
            .with_auth_data(&identity)
            .execute(&mut ntlm)
            .expect("gateway credentials")
            .credentials_handle;
        Self {
            ntlm,
            credentials,
            binding_hash,
            requires_binding: true,
            signed_in: false,
        }
    }

    /// The response that continues or refuses the sign-in, or `None` once this connection is signed in.
    fn sign_in(&mut self, request: &Request<hyper::body::Incoming>) -> Option<Response<TestBody>> {
        use sspi::{Sspi as _, SspiImpl as _};

        if self.signed_in {
            return None;
        }
        let authorization = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        let Some(token) = authorization.and_then(|value| value.strip_prefix("NTLM ")) else {
            return Some(challenge("NTLM".to_owned()));
        };
        let token = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, token).expect("base64 token");
        if token.get(8) == Some(&3) {
            self.signed_in = match channel_binding_hash(&token) {
                Some(hash) => hash == self.binding_hash,
                None => !self.requires_binding,
            };
            return (!self.signed_in).then(|| response(StatusCode::FORBIDDEN, Bytes::new()));
        }

        let mut input = [sspi::SecurityBuffer::new(token, sspi::BufferType::Token)];
        let mut output = [sspi::SecurityBuffer::new(Vec::new(), sspi::BufferType::Token)];
        let builder = self
            .ntlm
            .accept_security_context()
            .with_credentials_handle(&mut self.credentials)
            .with_context_requirements(sspi::ServerRequestFlags::ALLOCATE_MEMORY)
            .with_target_data_representation(sspi::DataRepresentation::Native)
            .with_input(&mut input)
            .with_output(&mut output);
        self.ntlm
            .accept_security_context_impl(builder)
            .expect("accept NEGOTIATE")
            .resolve_to_result()
            .expect("accept NEGOTIATE");
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &output[0].buffer);
        Some(challenge(format!("NTLM {encoded}")))
    }
}

/// The value of the `MsvAvChannelBindings` AV_PAIR in an AUTHENTICATE message (MS-NLMP §2.2.1.3, §2.2.2.1, §2.2.2.7 and §2.2.2.8).
///
/// MS-NLMP treats an all-zero hash as a missing one.
fn channel_binding_hash(authenticate: &[u8]) -> Option<&[u8]> {
    const NT_CHALLENGE_RESPONSE_OFFSET: usize = 8 /* Signature */ + 4 /* MessageType */ + 8 /* LmChallengeResponseFields */
        + 2 /* NtChallengeResponseLen */ + 2 /* NtChallengeResponseMaxLen */;
    const AV_PAIRS_OFFSET: usize = 16 /* Response */ + 1 /* RespType */ + 1 /* HiRespType */ + 2 /* Reserved1 */
        + 4 /* Reserved2 */ + 8 /* TimeStamp */ + 8 /* ChallengeFromClient */ + 4 /* Reserved3 */;
    const MSV_AV_EOL: u16 = 0x0000;
    const MSV_AV_CHANNEL_BINDINGS: u16 = 0x000a;

    let (_, offset) = authenticate.split_at(NT_CHALLENGE_RESPONSE_OFFSET);
    let offset = u32::from_le_bytes(*offset.first_chunk().expect("NtChallengeResponseBufferOffset"));
    let (_, mut av_pairs) = authenticate.split_at(usize::try_from(offset).expect("offset") + AV_PAIRS_OFFSET);
    loop {
        let (id, rest) = av_pairs.split_first_chunk().expect("AvId");
        let (length, rest) = rest.split_first_chunk().expect("AvLen");
        let (value, rest) = rest.split_at(usize::from(u16::from_le_bytes(*length)));
        match u16::from_le_bytes(*id) {
            MSV_AV_EOL => return None,
            MSV_AV_CHANNEL_BINDINGS => return value.iter().any(|byte| *byte != 0).then_some(value),
            _ => av_pairs = rest,
        }
    }
}

fn challenge(value: String) -> Response<TestBody> {
    let mut response = response(StatusCode::UNAUTHORIZED, Bytes::new());
    response
        .headers_mut()
        .insert("www-authenticate", value.parse().expect("challenge header"));
    response
}

fn upgraded() -> Response<TestBody> {
    let mut response = response(StatusCode::SWITCHING_PROTOCOLS, Bytes::new());
    response
        .headers_mut()
        .insert("connection", "Upgrade".parse().expect("connection header"));
    response
        .headers_mut()
        .insert("upgrade", "websocket".parse().expect("upgrade header"));
    response
}

/// Presents `certificate` on this connection and signs the client in with `gateway`, then answers its requests with
/// `respond`.
async fn serve_protected<F, Fut>(
    stream: tokio::net::TcpStream,
    certificate: &str,
    gateway: ProtectedGateway,
    respond: F,
) where
    F: Fn(Request<hyper::body::Incoming>) -> Fut + Clone,
    Fut: Future<Output = Response<TestBody>>,
{
    let stream = tls_acceptor(certificate)
        .accept(stream)
        .await
        .expect("accept TLS client");
    let gateway = Arc::new(std::sync::Mutex::new(gateway));
    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
        let refusal = gateway.lock().expect("gateway lock").sign_in(&request);
        let respond = respond.clone();
        async move {
            match refusal {
                Some(refusal) => Ok::<_, Infallible>(refusal),
                None => Ok(respond(request).await),
            }
        }
    });
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

// oracle: spec MS-NLMP §2.2.2.1
// oracle: spec RFC 5929 §4.1
// oracle: spec RFC 2744 §3.11
#[rstest::rstest]
#[case::der(SERVER_CERT)]
// Security.framework, which the test gateway uses on macOS, might not accept a certificate that is not DER.
#[cfg_attr(not(target_os = "macos"), case::not_der(EXPLICIT_DEFAULT_CERT))]
#[tokio::test]
async fn ntlm_binds_the_websocket_connection(#[case] certificate: &'static str) {
    let listener = tcp_listener().await;
    let target = gateway_target(listener.local_addr().expect("gateway listener address"));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WebSocket client");
        serve_protected(stream, certificate, ProtectedGateway::new(certificate), |_| async {
            upgraded()
        })
        .await;
    });

    let accept_any: CertificateValidationCallback = Arc::new(|_, _, _| true);
    let transport = GatewayTransport::connect_tls(&target, CertificateValidation::Strict, Some(accept_any)).await;

    assert!(
        transport.is_ok(),
        "the gateway refused the sign-in: {:?}",
        transport.err().map(|error| error.to_string())
    );
    server.abort();
}

// oracle: spec MS-NLMP §2.2.2.1
// oracle: spec RFC 5929 §4.1
// oracle: spec RFC 2744 §3.11
#[tokio::test]
async fn ntlm_binds_each_dual_http_connection_to_its_own_certificate() {
    let listener = tcp_listener().await;
    let target = gateway_target(listener.local_addr().expect("gateway listener address"));
    let server = tokio::spawn(async move {
        // The client signs the OUT connection in before it opens the IN connection.
        let (stream, _) = listener.accept().await.expect("accept OUT client");
        let out = tokio::spawn(serve_protected(
            stream,
            SERVER_CERT,
            ProtectedGateway::new(SERVER_CERT),
            |request: Request<hyper::body::Incoming>| async move {
                assert_eq!(request.method(), "RDG_OUT_DATA");
                response(StatusCode::OK, Bytes::from_static(b"0123456789"))
            },
        ));
        let (stream, _) = listener.accept().await.expect("accept IN client");
        serve_protected(
            stream,
            IN_CERT,
            ProtectedGateway::new(IN_CERT),
            |request: Request<hyper::body::Incoming>| async move {
                assert_eq!(request.method(), "RDG_IN_DATA");
                if request.headers().contains_key("content-type") {
                    request.into_body().collect().await.expect("drain IN request");
                }
                response(StatusCode::OK, Bytes::new())
            },
        )
        .await;
        out.await.expect("serve OUT");
    });

    let accept_any: CertificateValidationCallback = Arc::new(|_, _, _| true);
    let transport = GatewayTransport::connect_tls(&target, CertificateValidation::Strict, Some(accept_any)).await;

    let mut transport = match transport {
        Ok(transport) => transport,
        Err(error) => panic!("the gateway refused the sign-in: {error}"),
    };
    transport.close().await.expect("close dual-HTTP transport");
    server.await.expect("dual-HTTP server task");
}

// oracle: spec MS-NLMP §3.2.5.1.2
#[tokio::test]
async fn ntlm_signs_in_behind_a_tls_terminating_proxy_without_a_binding() {
    const PROXY_CERT: &str = IN_CERT;

    let listener = tcp_listener().await;
    let target = GwConnectTarget {
        send_channel_binding: false,
        ..gateway_target(listener.local_addr().expect("proxy listener address"))
    };
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WebSocket client");
        let gateway = ProtectedGateway {
            requires_binding: false,
            ..ProtectedGateway::new(SERVER_CERT)
        };
        serve_protected(stream, PROXY_CERT, gateway, |_| async { upgraded() }).await;
    });

    let accept_any: CertificateValidationCallback = Arc::new(|_, _, _| true);
    let transport = GatewayTransport::connect_tls(&target, CertificateValidation::Strict, Some(accept_any)).await;

    assert!(
        transport.is_ok(),
        "the gateway refused the sign-in: {:?}",
        transport.err().map(|error| error.to_string())
    );
    server.abort();
}

fn response(status: StatusCode, body: Bytes) -> Response<TestBody> {
    let mut response = Response::new(Full::new(body).boxed());
    *response.status_mut() = status;
    response
}

async fn tls_listener() -> (tokio::net::TcpListener, TlsAcceptor) {
    (tcp_listener().await, tls_acceptor(SERVER_CERT))
}

async fn tcp_listener() -> tokio::net::TcpListener {
    tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind gateway listener")
}

fn tls_acceptor(certificate: &str) -> TlsAcceptor {
    let identity = Identity::from_pkcs8(
        certificate.as_bytes(),
        include_bytes!("../../ironrdp-tls/tests/certs/server-key.pem"),
    )
    .expect("create TLS identity");
    TlsAcceptor::from(NativeTlsAcceptor::new(identity).expect("create TLS acceptor"))
}

fn gateway_target(address: core::net::SocketAddr) -> GwConnectTarget {
    GwConnectTarget {
        gw_endpoint: format!("localhost:{}", address.port()),
        gw_user: "user".to_owned(),
        gw_pass: "pass".to_owned(),
        smart_card: None,
        paa_cookie: None,
        sspi_backend: ironrdp_mstsgu::GwSspiBackend::Sspi,
        send_channel_binding: true,
        server: "server.test".to_owned(),
    }
}
