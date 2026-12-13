//! Regression coverage for the server's `NEGOTIATION_TIMEOUT`, which bounds
//! everything before `accept_finalize`.

use core::time::Duration;

use ironrdp_server::{ConnectionPolicy, ConnectionSource, IncomingConnection, RdpServer, TransportTls};
use ironrdp_tokio::TokioFramed;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::activation::start_client_connection_request;

/// The server's private `NEGOTIATION_TIMEOUT`; change both together. The tests
/// assert that the connection is dropped within one second after this, so any
/// change to either value fails them instead of passing silently.
const BUDGET: Duration = Duration::from_secs(60);

/// Comfortably longer than [`BUDGET`]. Under paused time this costs no
/// wall-clock time; it only turns "the server never times out" into a clean
/// failure instead of a hung test.
const TEST_DEADLINE: Duration = Duration::from_secs(300);

fn server() -> RdpServer {
    RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .build()
}

fn assert_dropped_at(budget: Duration, elapsed: Duration) {
    assert!(
        budget <= elapsed && elapsed < budget + Duration::from_secs(1),
        "expected the connection to be dropped once the {budget:?} budget ran out, it took {elapsed:?}"
    );
}

/// Serves a client that connects and sends nothing, and returns how long the server held it.
async fn silent_client_drop_time(mut server: RdpServer) -> Duration {
    // The client half stays open, and silent, for the whole test.
    let (_client, server_side) = tokio::io::duplex(4096);

    // `RdpServer`'s future is !Send, hence the LocalSet rather than a plain spawn.
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let start = Instant::now();
            let serving = tokio::task::spawn_local(async move {
                server.run_connection_with(server_side, TransportTls::AlreadyDone).await
            });

            let outcome = tokio::time::timeout(TEST_DEADLINE, serving).await;
            let joined = outcome
                .expect("server never gave up on a client that sent nothing; the connection is held indefinitely");
            let result = joined.expect("serving task panicked");
            result.expect_err("a silent client must surface as an error, not a clean disconnect");
            start.elapsed()
        })
        .await
}

/// A client that connects and sends nothing must be dropped once the budget
/// runs out, and not before.
// oracle: mutant removing the timeout around negotiation (the server parks on the read, and the test deadline fires)
// oracle: mutant shortening or lengthening the budget (the drop lands outside the asserted window)
#[tokio::test(start_paused = true)]
async fn silent_client_is_dropped_after_the_negotiation_budget() {
    assert_dropped_at(BUDGET, silent_client_drop_time(server()).await);
}

/// The same bound applies to the split `run_connection_handshake` API, the default or the builder's.
// oracle: mutant removing the timeout around negotiation (the server parks on the read, and the test deadline fires)
// oracle: mutant shortening or lengthening the budget (the drop lands outside the asserted window)
// oracle: mutant ignoring the builder's timeout on the split API (the drop lands at the default 60 s)
#[rstest]
#[case::default(None, BUDGET)]
#[case::builders(Some(Duration::from_secs(30)), Duration::from_secs(30))]
#[tokio::test(start_paused = true)]
async fn silent_client_is_dropped_by_run_connection_handshake(
    #[case] timeout: Option<Duration>,
    #[case] budget: Duration,
) {
    let mut server = match timeout {
        Some(timeout) => RdpServer::builder()
            .with_addr(([127, 0, 0, 1], 0))
            .with_no_security()
            .with_no_input()
            .with_no_display()
            .with_negotiation_timeout(timeout)
            .build(),
        None => server(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    // The client stays connected, and silent, for the whole test.
    let _client = TcpStream::connect(addr).await.expect("connect");
    let (server_side, _) = listener.accept().await.expect("accept");

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let start = Instant::now();
            let handshake =
                tokio::task::spawn_local(async move { server.run_connection_handshake(server_side).await.map(|_| ()) });

            let outcome = tokio::time::timeout(TEST_DEADLINE, handshake).await;
            let joined = outcome.expect("run_connection_handshake never gave up on a client that sent nothing");
            let result = joined.expect("handshake task panicked");
            result.expect_err("a silent client must surface as an error");
            assert_dropped_at(budget, start.elapsed());
        })
        .await;
}

/// A server built with a negotiation timeout drops a silent client once that timeout, not the default, runs out.
// oracle: mutant ignoring the builder's timeout (the drop lands at the default 60 s)
// oracle: mutant clamping the builder's timeout to the default from either side (one case lands at 60 s)
#[rstest]
#[case::shorter_than_the_default(Duration::from_secs(30))]
#[case::longer_than_the_default(Duration::from_secs(90))]
#[tokio::test(start_paused = true)]
async fn silent_client_is_dropped_after_the_builders_negotiation_timeout(#[case] timeout: Duration) {
    let server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .with_negotiation_timeout(timeout)
        .build();

    assert_dropped_at(timeout, silent_client_drop_time(server).await);
}

/// The server's private `CANDIDATE_NEGOTIATION_TIMEOUT`, which bounds a connection negotiating while a session is live;
/// change both together. The test asserts that the candidate is dropped within one second after this, so any change to
/// either value fails it instead of passing silently.
const CANDIDATE_BUDGET: Duration = Duration::from_secs(10);

/// Hands [`RdpServer::serve`] the streams sent to it.
struct QueuedConnections(mpsc::UnboundedReceiver<DuplexStream>);

#[async_trait::async_trait]
impl ConnectionSource for QueuedConnections {
    type Stream = DuplexStream;

    async fn accept(&mut self) -> std::io::Result<Option<IncomingConnection<DuplexStream>>> {
        let stream = self.0.recv().await;
        Ok(stream.map(|stream| IncomingConnection::new(stream, TransportTls::AlreadyDone, None)))
    }
}

/// A connection negotiating while a session is live keeps its own bound, whatever the builder's timeout is, and its
/// drop leaves the live session untouched.
// oracle: mutant applying the builder's timeout to a candidate (the drop lands at that timeout)
// oracle: mutant ending the live session with the dropped candidate (`serve` returns, or its stream closes)
#[rstest]
#[case::shorter_than_the_candidate_budget(Duration::from_secs(5))]
#[case::longer_than_the_candidate_budget(Duration::from_secs(90))]
#[tokio::test(start_paused = true)]
async fn silent_candidate_is_dropped_after_its_own_budget(#[case] timeout: Duration) {
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .with_connection_policy(ConnectionPolicy::Preempt)
        .with_negotiation_timeout(timeout)
        .build();
    let (connections, receiver) = mpsc::unbounded_channel();
    let mut source = QueuedConnections(receiver);

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let serving = tokio::task::spawn_local(async move { server.serve(&mut source).await });

            // The live session is past negotiation, so the builder's timeout no longer applies to it.
            // It stays connected for the whole test.
            let (session, server_side) = tokio::io::duplex(4096);
            connections.send(server_side).expect("queue the session");
            let mut session = TokioFramed::new(session);
            start_client_connection_request(&mut session).await;

            // The candidate stays open, and silent.
            let (mut candidate, server_side) = tokio::io::duplex(4096);
            let start = Instant::now();
            connections.send(server_side).expect("queue the candidate");

            let mut buf = [0u8; 8];
            let read = tokio::time::timeout(TEST_DEADLINE, candidate.read(&mut buf))
                .await
                .expect("server never gave up on a candidate that sent nothing")
                .expect("read on the dropped candidate");
            assert_eq!(read, 0, "a silent candidate is closed without an answer");
            assert_dropped_at(CANDIDATE_BUDGET, start.elapsed());

            // Longer than the server's 750 ms handoff and eviction graces, so a session the drop ended is gone by now.
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!serving.is_finished(), "serve returned when the candidate was dropped");
            let mut probe = [0u8; 1];
            let read = tokio::time::timeout(Duration::ZERO, session.get_inner_mut().0.read(&mut probe)).await;
            assert!(read.is_err(), "the live session's stream closed or answered: {read:?}");

            serving.abort();
        })
        .await;
}
