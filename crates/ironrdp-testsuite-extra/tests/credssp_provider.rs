use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use ironrdp_connector::credssp::{
    CredsspAuth, CredsspClientRequest, CredsspSecurityContext, CredsspSecurityProvider, CredsspSecurityStep,
    CredsspSequence,
};
use ironrdp_connector::{Credentials, sspi};
use ironrdp_core::WriteBuf;
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_tokio::TokioFramed;
use ironrdp_tokio::reqwest::ReqwestNetworkClient;

// oracle: the documentation of `tokio::task::spawn_blocking`, which runs the closure on the blocking thread pool,
// never on the thread of a current-thread runtime.
#[tokio::test]
async fn security_provider_runs_off_the_runtime_thread() {
    let provider = RecordingProvider::default();
    let (sequence, request) = CredsspSequence::init_with_provider(
        Credentials::UsernamePassword {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        },
        None,
        SecurityProtocol::HYBRID_EX,
        "server.example.com".to_owned().into(),
        vec![0x42; 32],
        CredsspAuth::Ntlm,
        &provider,
    )
    .unwrap();
    let (client, _) = tokio::io::duplex(4096);
    let mut framed = TokioFramed::new(client);

    ironrdp_async::perform_credssp_with_context(
        &mut framed,
        &mut ReqwestNetworkClient::new(),
        &mut WriteBuf::new(),
        sequence,
        request,
    )
    .await
    .expect_err("the provider stops the exchange");

    let thread = provider
        .initialize_thread()
        .expect("the exchange initializes the provider's context");
    assert_ne!(thread, std::thread::current().id());
}

/// A security provider that records the thread initializing its context, then stops the exchange there.
#[derive(Debug, Default)]
pub(crate) struct RecordingProvider {
    initialize_thread: Arc<Mutex<Option<ThreadId>>>,
}

impl RecordingProvider {
    /// The thread that initialized the provider's context, if an exchange started one.
    pub(crate) fn initialize_thread(&self) -> Option<ThreadId> {
        *self.initialize_thread.lock().unwrap()
    }
}

impl CredsspSecurityProvider for RecordingProvider {
    fn client_context(&self, _: &CredsspClientRequest<'_>) -> sspi::Result<Box<dyn CredsspSecurityContext>> {
        Ok(Box::new(RecordingContext {
            initialize_thread: Arc::clone(&self.initialize_thread),
        }))
    }
}

#[derive(Debug)]
struct RecordingContext {
    initialize_thread: Arc<Mutex<Option<ThreadId>>>,
}

impl CredsspSecurityContext for RecordingContext {
    fn initialize(&mut self, _: Option<&[u8]>) -> sspi::Result<CredsspSecurityStep> {
        *self.initialize_thread.lock().unwrap() = Some(std::thread::current().id());
        Err(stopped())
    }

    fn encrypt(&mut self, _: &[u8], _: u32) -> sspi::Result<Vec<u8>> {
        Err(stopped())
    }

    fn decrypt(&mut self, _: &[u8], _: u32) -> sspi::Result<Vec<u8>> {
        Err(stopped())
    }

    fn kerberos(&self) -> bool {
        false
    }
}

fn stopped() -> sspi::Error {
    sspi::Error::new(sspi::ErrorKind::InternalError, "the test provider stops the exchange")
}
