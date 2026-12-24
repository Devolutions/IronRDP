use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use ironrdp::acceptor::CredsspAuthIdentity;
use ironrdp::acceptor::credssp::CredsspSequence as ServerSequence;
use ironrdp_connector::Credentials;
use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence as ClientSequence, KerberosConfig, may_log};
use ironrdp_connector::sspi::Username;
use ironrdp_connector::sspi::credssp::TsRequest;
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_core::WriteBuf;
use ironrdp_daemon::logbuf::{LogBuffer, session_dispatch};
use ironrdp_pdu::nego::SecurityProtocol;
use rstest::rstest;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt as _;

const SERVER: &str = "server.example.invalid";
const USERNAME: &str = "alice";
const PASSWORD: &str = "Correct-Horse-7294";
const KDC_URL: &str = "https://kdc.example.invalid/KdcProxy?token=kdc-proxy-sentinel";

// oracle: spec MS-CSSP §2.2.1: negoTokens, authInfo and pubKeyAuth carry the login, so none of their bytes are logged
#[rstest]
#[case::default_level(None)]
#[case::trace(Some("trace"))]
#[case::trace_of_the_authentication_library(Some("trace,sspi=trace,sspi::ntlm=trace,sspi::credssp=trace"))]
fn a_login_leaves_no_login_message_in_the_session_log(
    #[case] directive: Option<&str>,
    #[values(CredsspAuth::Ntlm, negotiate())] auth: CredsspAuth,
) {
    let buffer = LogBuffer::with_capacity(usize::MAX);

    let secrets = tracing::dispatcher::with_default(&session_dispatch(Arc::clone(&buffer), directive), || login(auth));

    assert_no_login_message(&buffer.query(None).join("\n"), &secrets);
}

// oracle: spec MS-CSSP §2.2.1, for an application whose log also has the spans with their arguments
#[rstest]
fn a_login_leaves_no_login_message_in_an_application_log(#[values(CredsspAuth::Ntlm, negotiate())] auth: CredsspAuth) {
    let log = Log::default();
    let writer = log.clone();
    let layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_span_events(FmtSpan::NEW)
        .with_writer(move || writer.clone());
    let subscriber = tracing_subscriber::registry()
        .with(LevelFilter::TRACE)
        .with(filter_fn(may_log))
        .with(layer);

    let secrets = tracing::subscriber::with_default(subscriber, || login(auth));

    assert_no_login_message(&log.text(), &secrets);
}

fn negotiate() -> CredsspAuth {
    let config = KerberosConfig::new_with_kdc_url(Some(KDC_URL.to_owned()), "client".to_owned()).unwrap();
    CredsspAuth::Negotiate(Some(config))
}

/// Logs on over CredSSP, where the server accepts only NTLM, and returns every secret of the login.
fn login(auth: CredsspAuth) -> Vec<Vec<u8>> {
    let public_key = vec![0x42; 32];
    let identity = CredsspAuthIdentity {
        username: Username::parse(USERNAME).unwrap(),
        password: PASSWORD.to_owned().into(),
    };
    let mut server = ServerSequence::init(&identity, "server".into(), public_key.clone(), None).unwrap();
    let (mut client, mut request) = ClientSequence::init(
        Credentials::UsernamePassword {
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
        },
        None,
        SecurityProtocol::HYBRID,
        SERVER.into(),
        public_key,
        auth,
    )
    .unwrap();

    let mut secrets = vec![
        PASSWORD.as_bytes().to_vec(),
        PASSWORD.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        b"kdc-proxy-sentinel".to_vec(),
    ];
    loop {
        let state = completed(client.process_ts_request(request).start()).unwrap();
        let mut wire = WriteBuf::new();
        client.handle_process_result(state, &mut wire).unwrap();
        record(&mut secrets, wire.filled());

        let request_from_client = server.decode_client_message(wire.filled()).unwrap().unwrap();
        let result = completed(server.process_ts_request(request_from_client).start());
        let mut wire = WriteBuf::new();
        let (_, identity) = server.handle_process_result(result, &mut wire).unwrap();
        if identity.is_some() {
            return secrets;
        }
        record(&mut secrets, wire.filled());

        request = client.decode_server_message(wire.filled()).unwrap().unwrap();
    }
}

/// The result of an SSPI call, which never asks for the network here: the login ends with NTLM.
fn completed<Y, R>(state: GeneratorState<Y, R>) -> R {
    let result = match state {
        GeneratorState::Completed(result) => Some(result),
        GeneratorState::Suspended(_) => None,
    };
    result.expect("NTLM needs no network")
}

fn record(secrets: &mut Vec<Vec<u8>>, wire: &[u8]) {
    let message = TsRequest::from_buffer(wire).unwrap();
    secrets.extend(
        [message.nego_tokens, message.auth_info, message.pub_key_auth]
            .into_iter()
            .flatten(),
    );
}

#[track_caller]
fn assert_no_login_message(log: &str, secrets: &[Vec<u8>]) {
    for (index, secret) in secrets.iter().enumerate() {
        for chunk in secret.chunks_exact(16).filter(|chunk| is_distinctive(chunk)) {
            // A token names the server in plain text, and so may the log.
            for rendering in renderings(chunk).iter().filter(|text| !SERVER.contains(*text)) {
                assert!(!log.contains(rendering), "secret {index} is in the log as {rendering}");
            }
        }
    }
    // The kind of each message stays, to diagnose a failed login with.
    for kind in ["NTLM negotiate", "NTLM challenge", "NTLM authenticate"] {
        assert!(log.contains(kind), "no {kind} message in the log:\n{log}");
    }
}

/// Zeros and other repeated bytes occur in unrelated log text.
fn is_distinctive(chunk: &[u8]) -> bool {
    let mut bytes = chunk.to_vec();
    bytes.sort_unstable();
    bytes.dedup();
    8 <= bytes.len()
}

fn renderings(chunk: &[u8]) -> [String; 4] {
    let join =
        |separator: &str, format: fn(&u8) -> String| chunk.iter().map(format).collect::<Vec<_>>().join(separator);
    [
        join(", ", u8::to_string),
        join("", |byte| format!("{byte:02x}")),
        join("", |byte| format!("{byte:02X}")),
        String::from_utf8_lossy(chunk).into_owned(),
    ]
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
