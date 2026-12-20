use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_rdpeudp_tokio::{TunnelMessage, UdpTransport};
use tokio::io::{AsyncReadExt as _, AsyncWrite as _, AsyncWriteExt as _, DuplexStream};
use tokio::sync::{mpsc, watch};

#[test]
fn input_sender_reservation_prevents_state_changes_without_queue_capacity() {
    let (sender, mut receiver) = RdpInputSender::channel(1);
    let permit = sender.try_reserve().expect("the empty queue has capacity");
    assert!(sender.try_reserve().is_err());

    permit.send(RdpInputEvent::Resize {
        width: 1024,
        height: 768,
        scale_factor: 100,
        physical_size: None,
    });

    assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
}

struct Fixture {
    sender: RdpInputSender,
    peer: DuplexStream,
    datagram: mpsc::Sender<TunnelMessage>,
    session: Pin<Box<dyn Future<Output = ironrdp_session::SessionResult<bool>>>>,
    _out: mpsc::Receiver<TunnelMessage>,
}

fn fixture(
    stream_capacity: usize,
    input_capacity: usize,
    channel: mpsc::UnboundedReceiver<RdpInputEvent>,
    close: watch::Receiver<bool>,
) -> Fixture {
    let (sender, input) = RdpInputSender::channel(input_capacity);
    let (tcp, peer) = tokio::io::duplex(stream_capacity);
    let (datagram, rx) = mpsc::channel(1);
    let (tx, out) = mpsc::channel(1);
    let session = ironrdp_client::rdp::__test_active_session(
        connection(),
        tcp,
        UdpTransport::from_channels(rx, tx),
        input,
        channel,
        close,
    );
    Fixture {
        sender,
        peer,
        datagram,
        session: Box::pin(session),
        _out: out,
    }
}

// oracle: mutant gating both reads while a sender holds the last permit.
#[tokio::test(start_paused = true)]
async fn an_input_reservation_cannot_block_idle_transports() {
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let mut live = fixture(POINTER.len(), 1, channel, close);
    let sender = live.sender.clone();
    let _permit = sender.try_reserve().unwrap();
    assert_readers_ready(&mut live).await;
}

// oracle: mutant a batched move keeps the readers closed until its deadline even with the input queue empty.
#[tokio::test(start_paused = true)]
async fn a_move_awaiting_its_send_interval_allows_both_reads() {
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let mut live = fixture(POINTER.len(), 1, channel, close);
    live.sender
        .try_send(RdpInputEvent::FastPath([mouse_move()].into_iter().collect()))
        .unwrap();

    let mut cx = Context::from_waker(Waker::noop());
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    let mut byte = [0];
    assert!(
        core::pin::pin!(live.peer.read_exact(&mut byte))
            .poll(&mut cx)
            .is_pending()
    );
    assert_readers_ready(&mut live).await;
    tokio::time::advance(core::time::Duration::from_millis(5)).await;
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        core::pin::pin!(live.peer.read_exact(&mut byte)).poll(&mut cx),
        Poll::Ready(Ok(1))
    ));
}

async fn assert_readers_ready(live: &mut Fixture) {
    live.peer.write_all(&POINTER).await.unwrap();
    live.datagram.try_send(Vec::new().into()).unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    assert_eq!(live.datagram.capacity(), 1, "the session must take the UDP packet");
    assert!(matches!(
        Pin::new(&mut live.peer).poll_write(&mut cx, &POINTER),
        Poll::Ready(Ok(5))
    ));
}

// oracle: spec MS-RDPBCGR §2.2.9.1.2 and §2.2.9.1.2.1.6.
// The five-byte fast-path PDU contains one uncompressed default pointer update with no body.
const POINTER: [u8; 5] = [0, 5, 6, 0, 0];

#[derive(Clone, Copy, Debug)]
enum Reader {
    Tcp,
    Udp,
}

// oracle: mutant carrying a partial count across idle or opening a reader before the ninth input.
// Resetting the counter on every turn would prevent either reader from running.
#[rstest::rstest]
#[case::tcp(Reader::Tcp)]
#[case::udp(Reader::Udp)]
#[tokio::test(start_paused = true)]
async fn a_fresh_input_burst_defers_each_reader_for_eight_turns(#[case] reader: Reader) {
    // A ready read competes with the ninth input.
    // Repeat with just one ready reader so neither hides the other.
    let mut progressed = false;
    for _ in 0..32 {
        tokio::task::yield_now().await;
        progressed |= read_during_burst(reader).await;
    }
    assert!(progressed, "a ready transport never ran with input still queued");
}

async fn read_during_burst(reader: Reader) -> bool {
    use ironrdp_pdu::input::fast_path::{FastPathInput, KeyboardFlags};

    let keys = [
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e),
    ];
    let expected = ironrdp_core::encode_vec(&FastPathInput::new(keys.to_vec()).unwrap()).unwrap();
    assert_eq!(expected.len(), 6);
    // Exactly five key pairs in one direction, six pointer updates in the other.
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let mut live = fixture(30, 9, channel, close);
    let send = || live.sender.try_send(RdpInputEvent::FastPath(keys.into())).unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    // Fill the stream, then go idle for a turn.
    // The next write blocks so we can queue the entire second burst before the next select.
    for _ in 0..5 {
        send();
    }
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    send();
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    for _ in 0..9 {
        send();
    }
    match reader {
        Reader::Tcp => live.peer.write_all(&POINTER.repeat(6)).await.unwrap(),
        Reader::Udp => live.datagram.try_send(Vec::new().into()).unwrap(),
    }

    // Free one key pair at a time.
    // The peer cannot accept another update until the corresponding read actually runs.
    for turn in 1..=9 {
        let mut pair = [0; 6];
        live.peer.read_exact(&mut pair).await.unwrap();
        assert_eq!(pair.as_slice(), expected);
        assert!(live.session.as_mut().poll(&mut cx).is_pending());
        let progressed = match reader {
            Reader::Tcp => matches!(
                Pin::new(&mut live.peer).poll_write(&mut cx, &POINTER),
                Poll::Ready(Ok(5))
            ),
            Reader::Udp => live.datagram.capacity() == 1,
        };
        if progressed {
            assert_eq!(turn, 9, "a transport read interrupted the initial burst");
            return true;
        }
    }
    false
}

fn mouse_move() -> FastPathInputEvent {
    use ironrdp_pdu::input::MousePdu;
    use ironrdp_pdu::input::mouse::PointerFlags;

    FastPathInputEvent::MouseEvent(MousePdu {
        flags: PointerFlags::MOVE,
        number_of_wheel_rotation_units: 0,
        x_position: 15,
        y_position: 32,
    })
}

fn connection() -> ironrdp_connector::ConnectionResult {
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_connector::connection_activation::ConnectionActivationFactory;
    use ironrdp_pdu::rdp::capability_sets::{InputFlags, MajorPlatformType};

    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("input.invalid", 3389))
        .with_username("user")
        .with_password(String::new())
        .with_client_build(1)
        .with_client_dir(r"C:\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .build()
        .unwrap();
    let connector = ironrdp_client::__test_build_connector(&config, None).unwrap();
    ironrdp_connector::ConnectionResult {
        selected_protocol: ironrdp_pdu::nego::SecurityProtocol::SSL,
        kerberos_authenticated: false,
        io_channel_id: 1003,
        user_channel_id: 1002,
        message_channel_id: None,
        share_id: 0x103ea,
        static_channels: connector.static_channels,
        desktop_size: ironrdp_connector::DesktopSize { width: 128, height: 96 },
        input_flags: InputFlags::FASTPATH_INPUT,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        refresh_rect_support: false,
        suppress_output_support: false,
        window_support_level: None,
        rail_support_level: None,
        drawing_orders_color_depth: None,
        monitor_layout: None,
        network_characteristics: None,
        activation_factory: ConnectionActivationFactory::new(connector.config, 1003, 1002),
        compression_type: None,
        server_rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
    }
}

enum SignalAt {
    BlockedWrite,
    Queued,
    Drained,
}

// oracle: mutant leaving a mouse write blocked after close until the peer reads again.
#[tokio::test(start_paused = true)]
async fn user_close_cancels_a_blocked_write_with_input_queued() {
    let (_channels, channel) = mpsc::unbounded_channel();
    let (stop, close) = watch::channel(false);
    let result = with_queued_input(channel, close, SignalAt::BlockedWrite, || stop.send(true).unwrap()).await;
    assert!(matches!(result, Poll::Ready(Ok(true))));
}

// oracle: mutant gating clipboard events with the transport readers lets input win every time.
// Each keyboard write then blocks until the peer reads again.
#[tokio::test(start_paused = true)]
async fn clipboard_channel_loss_can_interrupt_queued_input() {
    // Tokio may choose either ready branch.
    // Check that the channel can win.
    let mut interrupted = false;
    for _ in 0..32 {
        tokio::task::yield_now().await;
        let (channels, channel) = mpsc::unbounded_channel();
        let (_stop, close) = watch::channel(false);
        if let Poll::Ready(result) = with_queued_input(channel, close, SignalAt::Queued, || drop(channels)).await {
            assert!(result.is_err(), "channel loss was reported as a user close");
            interrupted = true;
            break;
        }
    }
    assert!(interrupted, "queued input blocked every clipboard signal");
}

// oracle: mutant suppressing user shutdown after an input burst.
#[tokio::test(start_paused = true)]
async fn user_close_after_queued_input_ends_the_session_cleanly() {
    for _ in 0..16 {
        let (_channels, channel) = mpsc::unbounded_channel();
        let (stop, close) = watch::channel(false);
        let result = with_queued_input(channel, close, SignalAt::Drained, || stop.send(true).unwrap()).await;
        assert!(matches!(result, Poll::Ready(Ok(true))));
    }
}

// oracle: mutant treating loss of the clipboard channel as a user close.
#[tokio::test(start_paused = true)]
async fn clipboard_channel_loss_after_queued_input_reports_an_error() {
    for _ in 0..16 {
        let (channels, channel) = mpsc::unbounded_channel();
        let (_stop, close) = watch::channel(false);
        let result = with_queued_input(channel, close, SignalAt::Drained, || drop(channels)).await;
        assert!(matches!(
            result,
            Poll::Ready(Err(err)) if matches!(err.kind(), ironrdp_session::SessionErrorKind::General)
        ));
    }
}

// oracle: mutant omitting either read guard lets that transport take bytes before the input write.
// Each test repeats the race because Tokio varies the polling order of ready branches.
async fn with_queued_input(
    channel: mpsc::UnboundedReceiver<RdpInputEvent>,
    close: watch::Receiver<bool>,
    when: SignalAt,
    finish: impl FnOnce(),
) -> Poll<ironrdp_session::SessionResult<bool>> {
    use ironrdp_pdu::input::fast_path::{FastPathInput, KeyboardFlags};

    let motion = mouse_move();
    let keys = vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e),
    ];
    let encode = |events| ironrdp_core::encode_vec(&FastPathInput::new(events).unwrap()).unwrap();
    let expected = [encode(vec![motion]), encode(keys.clone())].concat();
    // A five-byte stream buffer blocks each write before the loop can read again.
    // The timed move takes nine bytes and the key pair takes six.
    assert_eq!(expected.len(), 3 * POINTER.len());
    let mut live = fixture(POINTER.len(), 1, channel, close);
    let mut cx = Context::from_waker(Waker::noop());
    // An idle select already checked its guards.
    // Start a timed mouse write first.
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    live.sender
        .try_send(RdpInputEvent::FastPath([motion].into_iter().collect()))
        .unwrap();
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    let mut received = [0; 15];
    assert!(
        core::pin::pin!(live.peer.read_exact(&mut received[..1]))
            .poll(&mut cx)
            .is_pending()
    );
    tokio::time::advance(core::time::Duration::from_millis(10)).await;
    assert!(live.session.as_mut().poll(&mut cx).is_pending());

    live.sender.try_send(RdpInputEvent::FastPath(keys.into())).unwrap();
    if matches!(when, SignalAt::BlockedWrite) {
        // The peer has read nothing, so only cancellation can finish this write.
        finish();
        return live.session.as_mut().poll(&mut cx);
    }

    // Both transports and the keyboard are ready before the next select begins.
    let read = |peer: &mut DuplexStream, buffer: &mut [u8]| {
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            core::pin::pin!(peer.read_exact(buffer)).poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
    };
    read(&mut live.peer, &mut received[..5]);
    live.peer.write_all(&POINTER).await.unwrap();
    live.datagram.try_send(vec![1].into()).unwrap();
    if matches!(when, SignalAt::Queued) {
        // If input wins, its write cannot finish until the peer reads again.
        finish();
        return live.session.as_mut().poll(&mut cx);
    }
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    assert_eq!(live.datagram.capacity(), 0, "UDP ran ahead of input");
    assert!(
        Pin::new(&mut live.peer).poll_write(&mut cx, &POINTER).is_pending(),
        "TCP ran ahead of input"
    );

    // Let the next input write complete.
    // Both reads must be eligible again.
    read(&mut live.peer, &mut received[5..10]);
    assert!(live.session.as_mut().poll(&mut cx).is_pending());
    read(&mut live.peer, &mut received[10..]);
    assert_eq!(received.as_slice(), expected);
    assert_eq!(live.datagram.capacity(), 1, "UDP must resume");
    assert!(matches!(
        Pin::new(&mut live.peer).poll_write(&mut cx, &POINTER),
        Poll::Ready(Ok(5))
    ));
    finish();
    live.session.as_mut().poll(&mut cx)
}
