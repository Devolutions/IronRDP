use core::net::Ipv4Addr;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;
use core::time::Duration;
use std::sync::Arc;

use ironrdp_async::FramedWrite as _;
use ironrdp_core::{ReadCursor, decode_cursor, impl_as_any};
use ironrdp_pdu::gcc::{ChannelName, ClientEarlyCapabilityFlags};
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_server::{
    OutboundQueue, QueuedWriter, RdpServer, ServerEvent, ServerResult, dispatch_static_channel_events,
};
use ironrdp_server_session::{ServerActiveStage, ServerActiveStageBuilder};
use ironrdp_svc::{StaticChannelSet, SvcMessage, SvcProcessor, SvcServerProcessor};
use ironrdp_tokio::TokioFramed;
use rstest::rstest;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{Semaphore, oneshot};

const NAME: ChannelName = ChannelName::from_static(b"testchn\0");
const CHANNEL_ID: u16 = 1005;

#[derive(Debug)]
struct NamedChannel;

impl_as_any!(NamedChannel);

impl SvcProcessor for NamedChannel {
    fn channel_name(&self) -> ChannelName {
        NAME
    }

    fn process(&mut self, _payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

impl SvcServerProcessor for NamedChannel {}

fn server() -> RdpServer {
    RdpServer::builder()
        .with_addr((Ipv4Addr::LOCALHOST, 0))
        .with_no_security()
        .with_no_input()
        .with_no_display()
        .build()
}

/// Wraps `static_channels` into an active stage joined under user channel 1002 and I/O channel 1003.
pub(crate) fn stage(static_channels: StaticChannelSet) -> ServerActiveStage {
    ServerActiveStageBuilder {
        static_channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        client_early_capability_flags: ClientEarlyCapabilityFlags::empty(),
        rail: None,
        window_list: None,
        max_graphics_size: None,
        autodetect: false,
        soft_sync_negotiated: false,
        multitransport_response_success: None,
    }
    .build()
}

fn channels(joined: bool) -> StaticChannelSet {
    let mut channels = StaticChannelSet::new();
    let key = channels.insert_dynamic(NamedChannel).unwrap();
    if joined {
        channels.attach_channel_id_by_key(key, CHANNEL_ID);
    }
    channels
}

fn write(payload: Vec<u8>, permits: &Arc<Semaphore>) -> (ServerEvent, oneshot::Receiver<()>) {
    let (completion, processed) = oneshot::channel();
    (
        ServerEvent::StaticChannelWithCompletion {
            name: NAME,
            payload,
            completion,
            permit: Arc::clone(permits).try_acquire_owned().unwrap(),
            is_current: Box::new(|| true),
        },
        processed,
    )
}

/// Queues `events` as the client loop does, then writes the queue to `transport`.
async fn dispatch_and_write(
    channels: StaticChannelSet,
    mut events: Vec<ServerEvent>,
    transport: &mut TokioFramed<tokio::io::DuplexStream>,
) -> ServerResult<()> {
    let queue = OutboundQueue::default();
    dispatch_static_channel_events(
        &mut server(),
        stage(channels),
        &mut events,
        &mut QueuedWriter::new(&queue),
    )
    .await?;
    queue.finish();
    queue.write_queued(transport).await
}

fn chunks(bytes: &[u8]) -> Vec<(ChannelPduHeader, Vec<u8>)> {
    let mut frames = ReadCursor::new(bytes);
    let mut chunks = Vec::new();
    while !frames.is_empty() {
        let frame: X224<SendDataIndication<'_>> = decode_cursor(&mut frames).unwrap();
        assert_eq!(frame.0.channel_id, CHANNEL_ID);
        assert_eq!(frame.0.initiator_id, 1002);
        let mut chunk = ReadCursor::new(frame.0.user_data.as_ref());
        let header = decode_cursor(&mut chunk).unwrap();
        chunks.push((header, chunk.remaining().to_vec()));
    }
    chunks
}

// oracle: spec MS-RDPBCGR §2.2.6.1.1; spec MS-RDPBCGR §3.1.5.2.1; total length and FIRST | LAST.
#[rstest]
#[case::short(19)]
#[case::below_boundary(1599)]
#[case::at_boundary(1600)]
#[tokio::test]
async fn writes_to_the_named_joined_channel(#[case] length: u32) {
    let permits = Arc::new(Semaphore::new(1));
    let payload = vec![0x42; usize::try_from(length).unwrap()];
    let (event, processed) = write(payload.clone(), &permits);
    let (stream, mut peer) = tokio::io::duplex(8192);
    let mut transport = TokioFramed::new(stream);
    dispatch_and_write(channels(true), vec![event], &mut transport)
        .await
        .unwrap();
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    let chunks = chunks(&bytes);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].0.length, length);
    let boundary = ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST;
    assert_eq!(chunks[0].0.flags & boundary, boundary);
    // oracle: mutant setting SHOW_PROTOCOL when payload length equals the chunk size.
    assert!(!chunks[0].0.flags.contains(ChannelControlFlags::FLAG_SHOW_PROTOCOL));
    assert_eq!(chunks[0].1, payload);
    // oracle: mutant closing completion on a successful write or leaking its producer permit.
    processed.await.unwrap();
    assert_eq!(permits.available_permits(), 1);
}

async fn assert_pending(future: Pin<&mut impl Future>) {
    let mut future = future;
    core::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

async fn behind_event(event: ServerEvent, after_wait: impl FnOnce(), permits: &Semaphore) -> Vec<u8> {
    let (stream, mut peer) = tokio::io::duplex(1);
    let mut transport = TokioFramed::new(stream);
    let blocker_permits = Arc::new(Semaphore::new(1));
    let (blocker, mut blocker_done) = write(b"blocker".to_vec(), &blocker_permits);
    {
        // Queue events during a stalled write, then cancel or invalidate the second while the first is stalled.
        let queue = OutboundQueue::default();
        let mut writer = QueuedWriter::new(&queue);
        let mut competing_writer = writer.clone();
        competing_writer.write_all(b"ahead").await.unwrap();
        let writing = queue.write_queued(&mut transport);
        tokio::pin!(writing);
        assert_pending(writing.as_mut()).await;

        let mut server = server();
        let mut events = vec![blocker, event];
        tokio::time::timeout(
            Duration::from_secs(5),
            dispatch_static_channel_events(&mut server, stage(channels(true)), &mut events, &mut writer),
        )
        .await
        .unwrap()
        .unwrap();
        assert_pending(writing.as_mut()).await;
        assert_eq!(permits.available_permits(), 0);

        let mut ahead = [0; 5];
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut writing => panic!("writer stopped before the preceding event: {result:?}"),
                result = peer.read_exact(&mut ahead) => { result.unwrap(); }
            }
        })
        .await
        .unwrap();
        assert_eq!(ahead, *b"ahead");
        assert_pending(writing.as_mut()).await;
        assert_eq!(blocker_done.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        after_wait();

        queue.finish();
        tokio::time::timeout(Duration::from_secs(5), async {
            let (sent, bytes) = tokio::join!(&mut writing, read_frame(&mut peer));
            sent.unwrap();
            assert_eq!(chunks(&bytes)[0].1, b"blocker");
        })
        .await
        .unwrap();
    }
    blocker_done.await.unwrap();
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    bytes
}

// oracle: mutant checking cancellation for the whole batch before writing its first event.
#[tokio::test]
async fn cancellation_is_checked_after_the_preceding_event() {
    let permits = Arc::new(Semaphore::new(1));
    let (event, processed) = write(b"canceled behind another event".to_vec(), &permits);
    let bytes = behind_event(event, || drop(processed), &permits).await;
    assert!(bytes.is_empty(), "canceled data escaped after the preceding event");
    assert_eq!(permits.available_permits(), 1);
}

// oracle: mutant checking validity for the whole batch before writing its first event.
#[tokio::test]
async fn invalidation_is_checked_after_the_preceding_event() {
    let permits = Arc::new(Semaphore::new(1));
    let current = Arc::new(AtomicBool::new(true));
    let (completion, processed) = oneshot::channel();
    let event = ServerEvent::StaticChannelWithCompletion {
        name: NAME,
        payload: b"replaced consumer".to_vec(),
        completion,
        permit: Arc::clone(&permits).try_acquire_owned().unwrap(),
        is_current: Box::new({
            let current = Arc::clone(&current);
            move || current.load(Ordering::SeqCst)
        }),
    };
    let bytes = behind_event(event, || current.store(false, Ordering::SeqCst), &permits).await;
    assert!(bytes.is_empty(), "invalidated data escaped after the preceding event");
    assert!(processed.await.is_err());
    assert_eq!(permits.available_permits(), 1);
}

// oracle: mutant confusing channel registration or another channel's join with the requested channel's join.
#[rstest]
#[case::joined(true, NAME, true)]
#[case::registered_only(false, NAME, false)]
#[case::different_name(true, ChannelName::from_static(b"otherch\0"), false)]
#[tokio::test]
async fn query_reports_the_named_channel_join(
    #[case] joined: bool,
    #[case] queried: ChannelName,
    #[case] expected: bool,
) {
    let (reply, answer) = oneshot::channel();
    let (stream, mut peer) = tokio::io::duplex(128);
    let mut transport = TokioFramed::new(stream);
    dispatch_and_write(
        channels(joined),
        vec![ServerEvent::StaticChannelJoined(queried, reply)],
        &mut transport,
    )
    .await
    .unwrap();
    assert_eq!(answer.await.unwrap(), expected);
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes.is_empty(), "a join query wrote to the transport");
}

// oracle: spec MS-RDPBCGR §2.2.6.1.1; spec MS-RDPBCGR §3.1.5.2.1; total length, chunk size, flags, and order.
#[rstest]
#[case::above_boundary(
    1601,
    &[
        (ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_SHOW_PROTOCOL, 1600),
        (ChannelControlFlags::FLAG_LAST | ChannelControlFlags::FLAG_SHOW_PROTOCOL, 1),
    ],
)]
#[case::three_chunks(
    3201,
    &[
        (ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_SHOW_PROTOCOL, 1600),
        (ChannelControlFlags::FLAG_SHOW_PROTOCOL, 1600),
        (ChannelControlFlags::FLAG_LAST | ChannelControlFlags::FLAG_SHOW_PROTOCOL, 1),
    ],
)]
#[tokio::test]
async fn fragmented_pdus_preserve_payload_and_queue_order(
    #[case] length: u32,
    #[case] expected: &[(ChannelControlFlags, usize)],
) {
    let permits = Arc::new(Semaphore::new(2));
    let payload: Vec<u8> = (0..length).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let (first, first_done) = write(payload.clone(), &permits);
    let (second, second_done) = write(b"next".to_vec(), &permits);
    let (stream, mut peer) = tokio::io::duplex(8192);
    let mut transport = TokioFramed::new(stream);
    dispatch_and_write(channels(true), vec![first, second], &mut transport)
        .await
        .unwrap();
    // oracle: mutant closing completion on a successful fragmented or subsequent write.
    first_done.await.unwrap();
    second_done.await.unwrap();
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    let chunks = chunks(&bytes);
    assert_eq!(chunks.len(), expected.len() + 1);
    let shape: Vec<_> = chunks[..expected.len()]
        .iter()
        .map(|(header, data)| (header.length, header.flags, data.len()))
        .collect();
    let expected_shape: Vec<_> = expected.iter().map(|&(flags, size)| (length, flags, size)).collect();
    assert_eq!(shape, expected_shape);
    let reassembled: Vec<u8> = chunks[..expected.len()]
        .iter()
        .flat_map(|(_, data)| data.iter().copied())
        .collect();
    assert_eq!(reassembled, payload);
    let (next_header, next_payload) = &chunks[expected.len()];
    let boundary = ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST;
    assert_eq!(next_header.length, 4);
    assert_eq!(next_header.flags & boundary, boundary);
    assert_eq!(next_payload, b"next");
    // oracle: mutant leaking the permits of successfully written PDUs.
    assert_eq!(permits.available_permits(), 2);
}

async fn read_frame(peer: &mut tokio::io::DuplexStream) -> Vec<u8> {
    let mut header = [0; 4];
    peer.read_exact(&mut header).await.unwrap();
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    assert!((4..=8192).contains(&length), "invalid TPKT length");
    let mut bytes = vec![0; length];
    bytes[..4].copy_from_slice(&header);
    peer.read_exact(&mut bytes[4..]).await.unwrap();
    bytes
}

// oracle: mutant acknowledging a stalled write, releasing its permit, or interleaving queued writes between its chunks.
#[tokio::test]
async fn completion_and_permit_wait_for_all_chunks_without_interleaving() {
    let permits = Arc::new(Semaphore::new(2));
    let payload = vec![0x42; 3201];
    let (event, mut processed) = write(payload.clone(), &permits);
    let (next, mut next_done) = write(b"next".to_vec(), &permits);
    let (stream, mut peer) = tokio::io::duplex(1);
    let mut transport = TokioFramed::new(stream);
    let queue = OutboundQueue::default();
    let mut writer = QueuedWriter::new(&queue);
    let mut competing_writer = writer.clone();
    let mut server = server();
    let mut events = vec![event, next];
    dispatch_static_channel_events(&mut server, stage(channels(true)), &mut events, &mut writer)
        .await
        .unwrap();
    competing_writer.write_all(b"writer").await.unwrap();
    queue.finish();
    let writing = queue.write_queued(&mut transport);
    tokio::pin!(writing);
    assert_pending(writing.as_mut()).await;
    assert_eq!(processed.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert_eq!(next_done.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert!(Arc::clone(&permits).try_acquire_owned().is_err());

    let bytes = tokio::time::timeout(Duration::from_secs(5), async {
        let (sent, bytes) = tokio::join!(&mut writing, async {
            let mut bytes = Vec::new();
            for _ in 0..3 {
                bytes.extend(read_frame(&mut peer).await);
            }
            let next = read_frame(&mut peer).await;
            assert_eq!(chunks(&next)[0].1, b"next");
            let mut competing = [0; 6];
            peer.read_exact(&mut competing).await.unwrap();
            assert_eq!(competing, *b"writer");
            bytes
        });
        sent.unwrap();
        bytes
    })
    .await
    .unwrap();
    assert_eq!(processed.try_recv(), Ok(()));
    assert_eq!(next_done.try_recv(), Ok(()));
    let reassembled: Vec<u8> = chunks(&bytes).into_iter().flat_map(|(_, data)| data).collect();
    assert_eq!(reassembled, payload);
    assert_eq!(permits.available_permits(), 2);
}

// oracle: mutant truncating an in-flight RDP frame or releasing its permit when its producer cancels.
#[tokio::test]
async fn cancellation_after_transmission_starts_finishes_the_frame() {
    let permits = Arc::new(Semaphore::new(1));
    let (event, processed) = write(b"finish this frame".to_vec(), &permits);
    let (stream, mut peer) = tokio::io::duplex(1);
    let mut transport = TokioFramed::new(stream);
    let queue = OutboundQueue::default();
    let mut writer = QueuedWriter::new(&queue);
    let mut server = server();
    let mut events = vec![event];
    dispatch_static_channel_events(&mut server, stage(channels(true)), &mut events, &mut writer)
        .await
        .unwrap();
    queue.finish();
    let writing = queue.write_queued(&mut transport);
    tokio::pin!(writing);
    assert_pending(writing.as_mut()).await;
    drop(processed);
    assert_pending(writing.as_mut()).await;
    assert_eq!(permits.available_permits(), 0);

    let bytes = tokio::time::timeout(Duration::from_secs(5), async {
        let (sent, bytes) = tokio::join!(&mut writing, read_frame(&mut peer));
        sent.unwrap();
        bytes
    })
    .await
    .unwrap();
    assert_eq!(chunks(&bytes)[0].1, b"finish this frame");
    assert_eq!(permits.available_permits(), 1);
}

// oracle: mutant acknowledging rejected writes or routing them to an unrelated joined channel.
#[rstest]
#[case::unjoined(false, NAME)]
#[case::different_name(true, ChannelName::from_static(b"otherch\0"))]
#[tokio::test]
async fn unjoined_destination_is_rejected(#[case] joined: bool, #[case] name: ChannelName) {
    let permits = Arc::new(Semaphore::new(1));
    let (completion, processed) = oneshot::channel();
    let event = ServerEvent::StaticChannelWithCompletion {
        name,
        payload: b"must not be sent".to_vec(),
        completion,
        permit: Arc::clone(&permits).try_acquire_owned().unwrap(),
        is_current: Box::new(|| true),
    };
    let (stream, mut peer) = tokio::io::duplex(128);
    let mut transport = TokioFramed::new(stream);
    dispatch_and_write(channels(joined), vec![event], &mut transport)
        .await
        .unwrap();
    assert!(processed.await.is_err());
    assert_eq!(permits.available_permits(), 1);
    drop(transport);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    assert!(bytes.is_empty(), "data reached an unjoined destination");
}

// oracle: mutant acknowledging failed transport writes or leaking their producer permits.
#[tokio::test]
async fn transport_failure_closes_completion_and_releases_the_permit() {
    let permits = Arc::new(Semaphore::new(1));
    let (event, processed) = write(b"cannot be delivered".to_vec(), &permits);
    let (stream, peer) = tokio::io::duplex(1);
    drop(peer);
    let mut transport = TokioFramed::new(stream);
    assert!(
        dispatch_and_write(channels(true), vec![event], &mut transport)
            .await
            .is_err()
    );
    assert!(processed.await.is_err());
    assert_eq!(permits.available_permits(), 1);
}

// oracle: mutant retaining the previous connection's queued channel data, join queries, or producer permits.
#[tokio::test]
async fn stale_session_events_close_replies_and_release_permits() {
    let mut server = server();
    let permits = Arc::new(Semaphore::new(1));
    let (event, processed) = write(b"previous connection".to_vec(), &permits);
    let (reply, joined) = oneshot::channel();
    server.event_sender().send(event).unwrap();
    server
        .event_sender()
        .send(ServerEvent::StaticChannelJoined(NAME, reply))
        .unwrap();
    server.discard_stale_session_events().await;
    assert!(processed.await.is_err());
    assert!(joined.await.is_err());
    assert_eq!(permits.available_permits(), 1);
}

/// The `max_message_size` of each warning `ironrdp_server` logs about the static channel message limit.
#[derive(Clone, Default)]
struct StaticLimitWarnings(Arc<std::sync::Mutex<Vec<u64>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for StaticLimitWarnings {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        struct MaxMessageSize(Option<u64>);

        impl tracing::field::Visit for MaxMessageSize {
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                if field.name() == "max_message_size" {
                    self.0 = Some(value);
                }
            }

            fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn core::fmt::Debug) {}
        }

        let metadata = event.metadata();
        if *metadata.level() != tracing::Level::WARN || !metadata.target().starts_with("ironrdp_server") {
            return;
        }
        let mut visitor = MaxMessageSize(None);
        event.record(&mut visitor);
        if let Some(max_message_size) = visitor.0 {
            self.0.lock().unwrap().push(max_message_size);
        }
    }
}

/// The static channel message limit warnings logged while building a server with these limits.
fn static_limit_warnings(max_static: Option<usize>, max_dynamic: Option<usize>) -> Vec<u64> {
    use tracing_subscriber::layer::SubscriberExt as _;

    let warnings = StaticLimitWarnings::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(warnings.clone()), || {
        let mut builder = RdpServer::builder()
            .with_addr((Ipv4Addr::LOCALHOST, 0))
            .with_no_security()
            .with_no_input()
            .with_no_display();
        if let Some(max_static) = max_static {
            builder = builder.with_max_static_channel_message_size(max_static);
        }
        if let Some(max_dynamic) = max_dynamic {
            builder = builder.with_max_dynamic_channel_message_size(max_dynamic);
        }
        builder.build()
    });
    warnings.0.lock().unwrap().clone()
}

// oracle: spec MS-RDPEDYC §2.2.3.1, a DYNVC_DATA_FIRST PDU may fill 1,600 bytes; mutant building silently with a static
// limit that refuses such a PDU when no dynamic channel limit bounds the DRDYNVC static channel instead.
#[test]
fn a_static_limit_below_a_full_drdynvc_pdu_is_logged() {
    assert_eq!(static_limit_warnings(Some(1599), None), [1599]);
}

#[rstest]
// oracle: mutant warning about a static limit that admits every conforming DRDYNVC PDU.
#[case::at_a_full_drdynvc_pdu(Some(1600), None)]
// oracle: mutant warning when a dynamic channel limit bounds the DRDYNVC static channel instead.
#[case::with_a_dynamic_limit(Some(1599), Some(1 << 20))]
// oracle: mutant warning without a static limit.
#[case::without_a_static_limit(None, None)]
fn a_configuration_that_admits_full_drdynvc_pdus_is_not_logged(
    #[case] max_static: Option<usize>,
    #[case] max_dynamic: Option<usize>,
) {
    assert_eq!(static_limit_warnings(max_static, max_dynamic), Vec::<u64>::new());
}
