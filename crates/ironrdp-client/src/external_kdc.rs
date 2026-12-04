//! Opt-in forwarding of SSPI network requests to an asynchronous host.
//!
//! Create an [`ExternalKdcClient`] and [`ExternalKdcHost`] with explicit limits.
//! Pass the client to the existing `ironrdp_tokio::NetworkClient` parameter while the host independently
//! awaits [`ExternalKdcHost::next_request`] and supplies a response with the request's ID.
//! No network I/O, URL validation, authentication policy, timeout, or retry is provided here.
//! The host must authorize destinations and enforce deadlines before performing any network I/O.
//! Limits bound live sends and internal queues, not host-retained copies or work continued after cancellation.
//! Request and response bytes are opaque: preserve SSPI framing, including length prefixes, unchanged.
//! In particular, do not treat these bytes as an unframed UDP datagram.
//!
//! # RdpClient integration
//!
//! Opt in with [`RdpClient::with_external_kdc_client`](crate::rdp::RdpClient::with_external_kdc_client).
//! Supply the returned client to that builder and retain the host to pump requests independently.
//! Without this opt-in, `RdpClient` retains its default `ReqwestNetworkClient`.
//! Forwarding covers direct and raw streams, named pipes, ordinary HTTP/RPCH gateways, RDCleanPath,
//! UDP-assisted finalization, and VMConnect with explicit credentials.
//! Redirects and reconnections reuse the same forwarding pair so request IDs do not restart.
//! TLS, certificate validation, transport restrictions, and Kerberos configuration are unchanged.
//! Closing the RDP client cancels its pending KDC send and invalidates the outstanding ID.
//! Host failure never falls back to built-in KDC networking.
//! This does not force Kerberos; no requests are produced when the authentication exchange needs none.
//!
//! Entra authentication, AVD brokering, and native current-user VMConnect reject this opt-in with
//! `io::ErrorKind::Unsupported`; they cannot route their authentication through this seam.
//! RDP connection attempts recheck this restriction after redirects.
//! The browser and blocking clients remain outside this API.
//! DNS resolution, gateway authentication, and other non-KDC network operations are not forwarded.
//!
//! Product construction sites are `ironrdp-viewer/src/main.rs`, `ironrdp-daemon/src/daemon.rs`,
//! `ironrdp-activex/src/control.rs` (all under `crates/`), and `ffi/src/high_level.rs`.
//! Each remains unchanged and uses built-in KDC networking until it calls the opt-in builder.
//! Test construction sites are `crates/ironrdp-testsuite-extra/tests/e2e.rs`,
//! `tests/client/entra.rs`, and `tests/client/remote_guard.rs` in that same crate.
//! Raw-transport test constructions are in `crates/ironrdp-client/src/raw_transport.rs`.
//! This adapter does not provide an FFI surface or managed bindings.
//! An FFI wrapper must retain each Rust request-ID token keyed by `id.get()` and respond through its owning host.
//! IDs cannot be reconstructed from integers and must not be mixed between forwarding pairs.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use ironrdp_connector::sspi::generator::NetworkRequest;
use ironrdp_connector::{ConnectorResult, custom_err};
use tokio::sync::{mpsc, oneshot};
use url::Url;

pub use ironrdp_connector::sspi::network_client::NetworkProtocol as KdcProtocol;

/// Memory and concurrency limits for one forwarding pair.
#[derive(Clone, Copy, Debug)]
pub struct ExternalKdcLimits {
    /// Maximum queued or unanswered requests, including completed responses not yet consumed.
    pub max_outstanding: usize,
    /// Maximum combined URL and request-data bytes copied into one request.
    pub max_request_bytes: usize,
    /// Maximum bytes accepted in one response.
    pub max_response_bytes: usize,
}

impl Default for ExternalKdcLimits {
    fn default() -> Self {
        Self {
            max_outstanding: 16,
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 1024 * 1024,
        }
    }
}

/// A request ID scoped to one forwarding pair, shared by all client clones.
///
/// IDs are never reused within a pair; IDs from separate pairs must not be mixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExternalKdcRequestId(u64);

impl ExternalKdcRequestId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// An owned SSPI request whose contents must not be logged as ordinary diagnostics.
pub struct ExternalKdcRequest {
    pub id: ExternalKdcRequestId,
    pub protocol: KdcProtocol,
    pub url: Url,
    pub data: Vec<u8>,
}

/// A terminal response to one request.
pub enum ExternalKdcResponse {
    Bytes(Vec<u8>),
    /// Supplies a bounded error classification without forwarding host diagnostic text.
    Error(io::ErrorKind),
    Cancelled,
}

/// The injectable `ironrdp_tokio::NetworkClient` implementation.
///
/// Clones share IDs and limits.
/// Saturation fails immediately rather than queuing an unbounded number of waiting sends.
/// Dropping a pending send removes its ID; late responses are rejected.
#[derive(Clone)]
pub struct ExternalKdcClient {
    requests: mpsc::Sender<ExternalKdcRequest>,
    state: Arc<Mutex<State>>,
    limits: ExternalKdcLimits,
}

/// The host's request receiver and response router.
///
/// Service this independently from the connection task to avoid deadlock.
/// It can be shared through an `Arc` to receive requests and supply responses concurrently.
/// Dropping it fails all outstanding sends and prevents future submissions.
/// Cancelled requests may already be held by the host; check [`Self::is_pending`] before starting work.
/// The host owns stopping any network operations it has started.
pub struct ExternalKdcHost {
    requests: tokio::sync::Mutex<mpsc::Receiver<ExternalKdcRequest>>,
    state: Arc<Mutex<State>>,
    limits: ExternalKdcLimits,
}

type ResponseSender = oneshot::Sender<io::Result<Vec<u8>>>;

struct State {
    next_id: u64,
    closed: bool,
    // INVARIANT: Entries remain until their send future finishes or is dropped, bounding buffered responses too.
    pending: HashMap<ExternalKdcRequestId, Option<ResponseSender>>,
}

struct PendingRequest {
    id: ExternalKdcRequestId,
    state: Arc<Mutex<State>>,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(&self.id);
        }
    }
}

impl ExternalKdcClient {
    /// Creates a forwarding pair without starting a task or opening a socket.
    ///
    /// Zero concurrency or byte limits and channel capacities above Tokio's maximum are rejected.
    pub fn new(limits: ExternalKdcLimits) -> io::Result<(Self, ExternalKdcHost)> {
        if limits.max_outstanding == 0
            || tokio::sync::Semaphore::MAX_PERMITS < limits.max_outstanding
            || limits.max_request_bytes == 0
            || limits.max_response_bytes == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid external KDC limits",
            ));
        }
        let (sender, receiver) = mpsc::channel(limits.max_outstanding);
        let state = Arc::new(Mutex::new(State {
            next_id: 1,
            closed: false,
            pending: HashMap::new(),
        }));
        Ok((
            Self {
                requests: sender,
                state: Arc::clone(&state),
                limits,
            },
            ExternalKdcHost {
                requests: tokio::sync::Mutex::new(receiver),
                state,
                limits,
            },
        ))
    }

    async fn forward(&mut self, request: &NetworkRequest) -> io::Result<Vec<u8>> {
        let request_size = request.url.as_str().len().checked_add(request.data.len());
        request_size
            .filter(|&size| size <= self.limits.max_request_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "external KDC request exceeds byte limit"))?;

        let (sender, receiver) = oneshot::channel();
        let id = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("external KDC state poisoned"))?;
            if state.closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "external KDC host closed"));
            }
            if self.limits.max_outstanding <= state.pending.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "external KDC outstanding limit reached",
                ));
            }
            let id = ExternalKdcRequestId(state.next_id);
            state.next_id = state
                .next_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("external KDC IDs exhausted"))?;
            state.pending.insert(id, Some(sender));
            id
        };
        let _pending = PendingRequest {
            id,
            state: Arc::clone(&self.state),
        };
        self.requests
            .try_send(ExternalKdcRequest {
                id,
                protocol: request.protocol,
                url: request.url.clone(),
                data: request.data.clone(),
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "external KDC request queue full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "external KDC host closed")
                }
            })?;
        receiver
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "external KDC host closed"))?
    }
}

impl ironrdp_tokio::NetworkClient for ExternalKdcClient {
    async fn send(&mut self, network_request: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        self.forward(network_request)
            .await
            .map_err(|error| custom_err!("external KDC request failed", error))
    }
}

impl ExternalKdcHost {
    /// Receives the next live request, skipping requests cancelled while queued.
    ///
    /// Returns `None` when all client clones and their sends have been dropped.
    /// Cancelling this receive does not consume a request.
    pub async fn next_request(&self) -> Option<ExternalKdcRequest> {
        while let Some(request) = self.requests.lock().await.recv().await {
            if self.is_pending(request.id) {
                return Some(request);
            }
        }
        None
    }

    /// Reports whether a request can still accept its first response.
    ///
    /// Cancellation can race with the caller; [`Self::respond`] is authoritative.
    pub fn is_pending(&self, id: ExternalKdcRequestId) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.pending.get(&id).is_some_and(Option::is_some))
    }

    /// Delivers bytes, a host error, or explicit cancellation to a matching send.
    ///
    /// Unknown, duplicate, and cancelled IDs return `NotFound`.
    /// An oversized response returns `InvalidInput` and also fails the waiting send.
    /// No response is retried and no fallback network client is invoked.
    pub fn respond(&self, id: ExternalKdcRequestId, response: ExternalKdcResponse) -> io::Result<()> {
        let sender = self
            .state
            .lock()
            .map_err(|_| io::Error::other("external KDC state poisoned"))?
            .pending
            .get_mut(&id)
            .and_then(Option::take)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "external KDC request is not pending"))?;
        let oversized =
            matches!(&response, ExternalKdcResponse::Bytes(bytes) if self.limits.max_response_bytes < bytes.len());
        let result = if oversized {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "external KDC response exceeds byte limit",
            ))
        } else {
            match response {
                ExternalKdcResponse::Bytes(bytes) => Ok(bytes),
                ExternalKdcResponse::Error(kind) => Err(io::Error::new(kind, "external KDC host reported failure")),
                ExternalKdcResponse::Cancelled => Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "external KDC request cancelled",
                )),
            }
        };
        sender
            .send(result)
            .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "external KDC request is not pending"))?;
        if oversized {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "external KDC response exceeds byte limit",
            ))
        } else {
            Ok(())
        }
    }
}

impl Drop for ExternalKdcHost {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            state.pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use core::error::Error as _;

    use futures_util::poll;
    use ironrdp_tokio::NetworkClient as _;

    use super::*;

    fn request(protocol: KdcProtocol) -> NetworkRequest {
        NetworkRequest {
            protocol,
            url: Url::parse("https://kdc.invalid/KdcProxy").expect("synthetic URL"),
            data: vec![0, 0, 0, 3, 10, 20, 30],
        }
    }

    async fn send_request(client: &mut ExternalKdcClient, request: &NetworkRequest) -> io::Result<Vec<u8>> {
        client.send(request).await.map_err(|error| {
            let kind = error
                .source()
                .and_then(|source| source.downcast_ref::<io::Error>())
                .expect("forwarding errors retain their I/O cause")
                .kind();
            io::Error::new(kind, error)
        })
    }

    #[rstest::rstest]
    #[case::tcp(KdcProtocol::Tcp)]
    #[case::udp(KdcProtocol::Udp)]
    #[case::http(KdcProtocol::Http)]
    #[case::https(KdcProtocol::Https)]
    #[tokio::test]
    async fn forwards_protocol_url_and_framed_bytes_unchanged(#[case] protocol: KdcProtocol) -> anyhow::Result<()> {
        // oracle: The forwarding request must preserve the existing NetworkClient's opaque request and response.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        let input = request(protocol);
        let send = client.send(&input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        assert_eq!(forwarded.protocol, input.protocol);
        assert_eq!(forwarded.url, input.url);
        assert_eq!(forwarded.data, input.data);
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![0, 0, 0, 1, 42]))?;
        assert_eq!(send.await?, [0, 0, 0, 1, 42]);
        Ok(())
    }

    #[tokio::test]
    async fn routes_out_of_order_responses_and_rejects_duplicate_ids() -> anyhow::Result<()> {
        // oracle: Concurrent sends must receive only the response for their ID, exactly once.
        let (mut first, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        let mut second = first.clone();
        let input = request(KdcProtocol::Tcp);
        let first_send = first.send(&input);
        let second_send = second.send(&input);
        tokio::pin!(first_send, second_send);
        assert!(poll!(&mut first_send).is_pending());
        assert!(poll!(&mut second_send).is_pending());
        let first_request = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing first request"))?;
        let second_request = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing second request"))?;
        assert_ne!(first_request.id, second_request.id);
        host.respond(second_request.id, ExternalKdcResponse::Bytes(vec![2]))?;
        assert!(poll!(&mut first_send).is_pending());
        assert_eq!(second_send.await?, [2]);
        assert_eq!(
            host.respond(second_request.id, ExternalKdcResponse::Cancelled)
                .expect_err("duplicate response")
                .kind(),
            io::ErrorKind::NotFound
        );
        host.respond(first_request.id, ExternalKdcResponse::Bytes(vec![1]))?;
        assert_eq!(first_send.await?, [1]);
        Ok(())
    }

    #[tokio::test]
    async fn bounds_dequeued_work_and_unconsumed_responses() -> anyhow::Result<()> {
        // oracle: The requested outstanding-work bound includes host work and responses awaiting consumption.
        let limits = ExternalKdcLimits {
            max_outstanding: 1,
            ..ExternalKdcLimits::default()
        };
        let (mut client, host) = ExternalKdcClient::new(limits)?;
        let mut other = client.clone();
        let input = request(KdcProtocol::Tcp);
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        assert_eq!(
            send_request(&mut other, &input)
                .await
                .expect_err("saturated work")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![1]))?;
        assert_eq!(
            send_request(&mut other, &input)
                .await
                .expect_err("buffered response")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(send.await?, [1]);
        let next = send_request(&mut other, &input);
        tokio::pin!(next);
        assert!(poll!(&mut next).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing replacement request"))?;
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(Vec::new()))?;
        assert!(next.await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn oversized_response_fails_both_delivery_and_waiter() -> anyhow::Result<()> {
        // oracle: The requested response-byte bound must reject excessive bytes without leaving the send waiting.
        let limits = ExternalKdcLimits {
            max_response_bytes: 2,
            ..ExternalKdcLimits::default()
        };
        let (mut client, host) = ExternalKdcClient::new(limits)?;
        let input = request(KdcProtocol::Tcp);
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        assert_eq!(
            host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![1, 2, 3]))
                .expect_err("oversized response")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            send.await.expect_err("oversized response delivered").kind(),
            io::ErrorKind::InvalidInput
        );
        Ok(())
    }

    #[rstest::rstest]
    #[case::host_error(
        ExternalKdcResponse::Error(io::ErrorKind::ConnectionRefused),
        io::ErrorKind::ConnectionRefused
    )]
    #[case::cancellation(ExternalKdcResponse::Cancelled, io::ErrorKind::Interrupted)]
    #[tokio::test]
    async fn delivers_host_errors_and_explicit_cancellation(
        #[case] response: ExternalKdcResponse,
        #[case] expected: io::ErrorKind,
    ) -> anyhow::Result<()> {
        // oracle: Host errors and cancellation must terminate the matching send, never fall back to real networking.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        let input = request(KdcProtocol::Tcp);
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        host.respond(forwarded.id, response)?;
        assert_eq!(send.await.expect_err("host failure delivered").kind(), expected);
        Ok(())
    }

    #[tokio::test]
    async fn dropped_send_rejects_late_response_and_releases_capacity() -> anyhow::Result<()> {
        // oracle: Cancelling the caller must invalidate its ID and release bounded work for a later send.
        let limits = ExternalKdcLimits {
            max_outstanding: 1,
            ..ExternalKdcLimits::default()
        };
        let (mut client, host) = ExternalKdcClient::new(limits)?;
        let input = request(KdcProtocol::Tcp);
        let id = {
            let send = send_request(&mut client, &input);
            tokio::pin!(send);
            assert!(poll!(&mut send).is_pending());
            host.next_request()
                .await
                .ok_or_else(|| anyhow::anyhow!("missing request"))?
                .id
        };
        assert!(!host.is_pending(id));
        assert_eq!(
            host.respond(id, ExternalKdcResponse::Bytes(vec![1]))
                .expect_err("late response")
                .kind(),
            io::ErrorKind::NotFound
        );
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let replacement = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing replacement request"))?;
        assert_ne!(replacement.id, id);
        host.respond(replacement.id, ExternalKdcResponse::Bytes(vec![2]))?;
        assert_eq!(send.await?, [2]);
        Ok(())
    }

    #[tokio::test]
    async fn skips_cancelled_queued_work_and_preserves_cancelled_receive() -> anyhow::Result<()> {
        // oracle: A cancelled receive consumes nothing; a cancelled send must not be dispatched as new host work.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        assert!(poll!(core::pin::pin!(host.next_request())).is_pending());
        let input = request(KdcProtocol::Tcp);
        {
            let send = send_request(&mut client, &input);
            tokio::pin!(send);
            assert!(poll!(&mut send).is_pending());
        }
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing live request"))?;
        assert!(host.is_pending(forwarded.id));
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![9]))?;
        assert_eq!(send.await?, [9]);
        assert!(poll!(core::pin::pin!(host.next_request())).is_pending());
        Ok(())
    }

    #[tokio::test]
    async fn host_drop_terminates_outstanding_and_future_sends() -> anyhow::Result<()> {
        // oracle: A dropped host cannot service any request and must release all waiting sends.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        let mut other = client.clone();
        let input = request(KdcProtocol::Tcp);
        let send = send_request(&mut client, &input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let _request = host.next_request().await;
        drop(host);
        assert_eq!(send.await.expect_err("host closed").kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            send_request(&mut other, &input)
                .await
                .expect_err("host already closed")
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        Ok(())
    }

    #[tokio::test]
    async fn host_can_respond_while_waiting_for_another_request() -> anyhow::Result<()> {
        // oracle: An asynchronous host must not deadlock response delivery behind its pending request receive.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        let input = request(KdcProtocol::Tcp);
        let send = tokio::spawn(async move { client.send(&input).await });
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        let next = host.next_request();
        tokio::pin!(next);
        assert!(poll!(&mut next).is_pending());
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![42]))?;
        assert_eq!(send.await??, [42]);
        assert!(next.await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_request_before_copying_past_byte_limit() -> anyhow::Result<()> {
        // oracle: Bounded forwarding must account for both the URL and copied request data.
        let input = request(KdcProtocol::Tcp);
        let limits = ExternalKdcLimits {
            max_request_bytes: input.url.as_str().len() + input.data.len() - 1,
            ..ExternalKdcLimits::default()
        };
        let (mut client, host) = ExternalKdcClient::new(limits)?;
        assert_eq!(
            send_request(&mut client, &input)
                .await
                .expect_err("oversized request")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(poll!(core::pin::pin!(host.next_request())).is_pending());
        Ok(())
    }

    #[tokio::test]
    async fn accepts_request_and_response_at_exact_byte_limits() -> anyhow::Result<()> {
        // oracle: The supplied byte limits permit exactly that many bytes, not one byte fewer.
        let input = request(KdcProtocol::Tcp);
        let limits = ExternalKdcLimits {
            max_outstanding: 1,
            max_request_bytes: input.url.as_str().len() + input.data.len(),
            max_response_bytes: 3,
        };
        let (mut client, host) = ExternalKdcClient::new(limits)?;
        let send = client.send(&input);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
        let forwarded = host
            .next_request()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing request"))?;
        host.respond(forwarded.id, ExternalKdcResponse::Bytes(vec![1, 2, 3]))?;
        assert_eq!(send.await?, [1, 2, 3]);
        Ok(())
    }

    #[rstest::rstest]
    #[case::zero_outstanding(0, 1, 1)]
    #[case::excessive_outstanding(usize::MAX, 1, 1)]
    #[case::zero_request_bytes(1, 0, 1)]
    #[case::zero_response_bytes(1, 1, 0)]
    #[test]
    fn invalid_limits_are_errors_not_panics(
        #[case] max_outstanding: usize,
        #[case] max_request_bytes: usize,
        #[case] max_response_bytes: usize,
    ) {
        // oracle: The forwarding experiment must reject unusable bounds without panicking in channel construction.
        let limits = ExternalKdcLimits {
            max_outstanding,
            max_request_bytes,
            max_response_bytes,
        };
        assert!(matches!(ExternalKdcClient::new(limits), Err(error) if error.kind() == io::ErrorKind::InvalidInput));
    }

    #[tokio::test]
    async fn exhausted_ids_fail_without_reusing_an_id() -> anyhow::Result<()> {
        // oracle: Request IDs must not wrap and misroute a stale response to new work.
        let (mut client, host) = ExternalKdcClient::new(ExternalKdcLimits::default())?;
        client.state.lock().expect("state lock").next_id = u64::MAX;
        let input = request(KdcProtocol::Tcp);
        assert_eq!(
            send_request(&mut client, &input)
                .await
                .expect_err("ID exhaustion")
                .kind(),
            io::ErrorKind::Other
        );
        assert!(poll!(core::pin::pin!(host.next_request())).is_pending());
        Ok(())
    }
}
