use core::num::{NonZeroU16, NonZeroUsize};
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ironrdp_async::FramedWrite as _;
use ironrdp_core::{ReadCursor, decode, decode_cursor, encode_vec};
use ironrdp_dvc::DrdynvcServer;
use ironrdp_dvc::pdu::{
    CapabilitiesResponsePdu, CapsVersion, CreateResponsePdu, CreationStatus, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu,
    DrdynvcServerPdu,
};
use ironrdp_echo::server::EchoServer;
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitySet as GfxCapabilitySet, GfxPdu};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_pdu::Action;
use ironrdp_pdu::bitmap::BitmapUpdateData;
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::gcc::ClientNetworkData;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::scan_code::KeyboardFlags as ScanCodeFlags;
use ironrdp_pdu::input::{InputEvent, InputEventPdu, ScanCodePdu};
use ironrdp_pdu::mcs;
use ironrdp_pdu::rdp::capability_sets::CapabilitySet;
use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_server::heartbeat::HeartbeatConfig;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, DynamicChannelFactory, GfxContext, GfxDvcBridge,
    GfxServerFactory, GfxServerHandle, KeyboardEvent, MouseEvent, PixelFormat, RdpServer, RdpServerDisplay,
    RdpServerDisplayUpdates, RdpServerInputHandler, ServerEvent, ServerEventSender, ServerResult,
};
use ironrdp_svc::{StaticVirtualChannel, SvcMessage, client_encode_svc_messages, make_channel_definition};
use ironrdp_tokio::TokioFramed;
use tokio::io::DuplexStream;
use tokio::sync::mpsc;

struct EchoFactory(Arc<AtomicU32>);

impl DynamicChannelFactory for EchoFactory {
    fn attach(&self, channels: DrdynvcServer) -> DrdynvcServer {
        let channels = channels.with_dynamic_channel(EchoServer::new().with_initial_request(vec![0x71, 0x82]));
        self.0.store(
            channels.get_channel_id_by_type::<EchoServer>().unwrap(),
            Ordering::Relaxed,
        );
        channels
    }
}

struct Display {
    receiver: Option<mpsc::Receiver<DisplayUpdate>>,
    initial_sizes: Arc<Mutex<Vec<DesktopSize>>>,
}

impl Display {
    fn new(receiver: mpsc::Receiver<DisplayUpdate>) -> Self {
        Self {
            receiver: Some(receiver),
            initial_sizes: Arc::default(),
        }
    }
}

struct Updates {
    receiver: mpsc::Receiver<DisplayUpdate>,
}

#[async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: 1280,
            height: 720,
        }
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        self.initial_sizes.lock().unwrap().push(client_size);
        self.size().await
    }

    async fn updates(&mut self, _: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let receiver = self.receiver.take().unwrap_or_else(|| mpsc::channel(1).1);
        Ok(Box::new(Updates { receiver }))
    }

    async fn offers_display_control(&mut self) -> bool {
        false
    }
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        match self.receiver.recv().await {
            Some(update) => Ok(Some(update)),
            None => core::future::pending().await,
        }
    }
}

struct InputRecorder(mpsc::UnboundedSender<KeyboardEvent>);

impl RdpServerInputHandler for InputRecorder {
    fn keyboard(&mut self, event: KeyboardEvent) {
        self.0.send(event).expect("input receiver is alive");
    }

    fn mouse(&mut self, _event: MouseEvent) {}
}

async fn read_frame(client: &mut TokioFramed<DuplexStream>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(5), client.read_pdu())
        .await
        .expect("server must answer without losing channel traffic")
        .unwrap()
        .1
        .to_vec()
}

async fn read_dvc(client: &mut TokioFramed<DuplexStream>, channel: u16) -> DrdynvcServerPdu {
    let frame = read_frame(client).await;
    let data = decode::<X224<mcs::SendDataIndication<'_>>>(&frame).unwrap().0;
    assert_eq!(data.channel_id, channel);
    // oracle: spec MS-RDPBCGR §2.2.6.1.1: CHANNEL_PDU_HEADER is eight bytes.
    decode(&data.user_data[8..]).unwrap()
}

#[tokio::test(start_paused = true)]
async fn factory_channel_remains_registered_across_reactivation() {
    // mutant: A resize-triggered reactivation drops a factory-owned Echo processor or its pending request.
    let (sender, receiver) = mpsc::channel(1);
    let echo_id = Arc::new(AtomicU32::new(u32::MAX));
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(Display::new(receiver))
        .with_dynamic_channel_factory(Box::new(EchoFactory(Arc::clone(&echo_id))))
        .build();
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let activation = super::activation::play_client_with_network(
            &mut client,
            true,
            &[],
            None,
            Some(ClientNetworkData {
                channels: vec![make_channel_definition(
                    &StaticVirtualChannel::new(DrdynvcServer::new()),
                )],
            }),
        )
        .await;
        let user = activation.user_channel_id;
        let [dvc] = activation.static_channel_ids.as_slice() else {
            panic!("expected one dynamic-channel static virtual channel");
        };
        assert!(matches!(
            read_dvc(&mut client, *dvc).await,
            DrdynvcServerPdu::Capabilities(_)
        ));
        let caps = DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(CapsVersion::V2));
        client
            .write_all(&client_encode_svc_messages(vec![SvcMessage::from(caps)], *dvc, user).unwrap())
            .await
            .unwrap();
        let create = loop {
            let DrdynvcServerPdu::Create(create) = read_dvc(&mut client, *dvc).await else {
                panic!("expected DVC creation");
            };
            if create.channel_id() == echo_id.load(Ordering::Relaxed) {
                break create;
            }
        };
        sender
            .send(DisplayUpdate::Resize(DesktopSize {
                width: 1024,
                height: 768,
            }))
            .await
            .unwrap();
        let deactivate = read_frame(&mut client).await;
        let deactivate = decode::<X224<mcs::SendDataIndication<'_>>>(&deactivate).unwrap().0;
        assert!(matches!(
            decode::<ShareControlHeader>(&deactivate.user_data)
                .unwrap()
                .share_control_pdu,
            ShareControlPdu::ServerDeactivateAll(_)
        ));
        super::activation::reactivate_client_with_capabilities(
            &mut client,
            DesktopSize {
                width: 1024,
                height: 768,
            },
            Vec::new(),
        )
        .await;
        let reply = DrdynvcClientPdu::Create(CreateResponsePdu::new(create.channel_id(), CreationStatus::OK));
        client
            .write_all(&client_encode_svc_messages(vec![SvcMessage::from(reply)], *dvc, user).unwrap())
            .await
            .unwrap();
        let DrdynvcServerPdu::Data(data) = read_dvc(&mut client, *dvc).await else {
            panic!("expected initial ECHO request");
        };
        let DrdynvcDataPdu::Data(data) = data else {
            panic!("small ECHO message must fit one chunk");
        };
        assert_eq!(data.into_data(), vec![0x71, 0x82]);
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

const HEARTBEAT: HeartbeatConfig = HeartbeatConfig {
    period_secs: 10,
    warning_count: 3,
    reconnect_count: 7,
};

/// Reads the next frame, which a server that paused tokio's clock sends only once its timer is due.
async fn read_after_timer(client: &mut TokioFramed<DuplexStream>) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(120), client.read_pdu())
        .await
        .expect("the server's timer must fire")
        .unwrap()
        .1
        .to_vec()
}

fn assert_heartbeat(frame: &[u8], message_channel: u16) {
    let data = decode::<X224<mcs::SendDataIndication<'_>>>(frame)
        .expect("an MCS Send Data Indication")
        .0;
    assert_eq!(
        data.channel_id, message_channel,
        "a heartbeat goes over the message channel"
    );
    // oracle: spec MS-RDPBCGR §2.2.16.1 (Basic Security Header with SEC_HEARTBEAT, then reserved, period, count1 and
    // count2)
    assert_eq!(
        &data.user_data[data.user_data.len() - 8..],
        [0x00, 0x40, 0x00, 0x00, 0x00, 10, 3, 7]
    );
}

// oracle: mutant starting the session's timers once per connection, so that the first heartbeat after a reactivation is
// due on the first loop's schedule, which the traffic of the reactivation turns into a skipped tick
#[tokio::test(start_paused = true)]
async fn the_heartbeat_period_restarts_with_the_connection_loop_after_a_reactivation() {
    let (sender, receiver) = mpsc::channel(1);
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(Display::new(receiver))
        .build();
    server.enable_heartbeat(HEARTBEAT);
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let activation = super::activation::play_client_with_heartbeat_support(&mut client).await;
        let message_channel = activation.message_channel_id.expect("a message channel");
        // Three seconds into the first loop's first period.
        tokio::time::sleep(Duration::from_secs(3)).await;
        sender
            .send(DisplayUpdate::Resize(DesktopSize {
                width: 1024,
                height: 768,
            }))
            .await
            .unwrap();
        let deactivate = read_frame(&mut client).await;
        let deactivate = decode::<X224<mcs::SendDataIndication<'_>>>(&deactivate).unwrap().0;
        assert!(matches!(
            decode::<ShareControlHeader>(&deactivate.user_data)
                .unwrap()
                .share_control_pdu,
            ShareControlPdu::ServerDeactivateAll(_)
        ));
        super::activation::reactivate_client_with_capabilities(
            &mut client,
            DesktopSize {
                width: 1280,
                height: 720,
            },
            Vec::new(),
        )
        .await;
        let reactivated = tokio::time::Instant::now();

        let frame = read_after_timer(&mut client).await;

        assert_heartbeat(&frame, message_channel);
        let waited = reactivated.elapsed();
        assert!(
            Duration::from_secs(10) <= waited && waited < Duration::from_secs(11),
            "the heartbeat is due one period after the loop began, not after {waited:?}"
        );
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

// oracle: spec MS-RDPBCGR §2.2.16.1 (a Heartbeat PDU SHOULD only be sent when no other PDUs have been sent to the
// client in a given heartbeat interval)
// oracle: mutant a loop that reports the same write count at every call, so that the session sees no traffic and sends
// a heartbeat at the end of the first period
#[tokio::test(start_paused = true)]
async fn traffic_in_a_heartbeat_period_holds_the_heartbeat_back_through_the_connection_loop() {
    let (sender, receiver) = mpsc::channel(1);
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(Display::new(receiver))
        .build();
    server.enable_heartbeat(HEARTBEAT);
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let activation = super::activation::play_client_with_heartbeat_support(&mut client).await;
        let message_channel = activation.message_channel_id.expect("a message channel");
        let started = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        sender.send(DisplayUpdate::HidePointer).await.unwrap();
        let (action, _pointer) = tokio::time::timeout(Duration::from_secs(5), client.read_pdu())
            .await
            .expect("the pointer update must arrive")
            .unwrap();
        assert_eq!(action, Action::FastPath);

        let frame = read_after_timer(&mut client).await;

        assert_heartbeat(&frame, message_channel);
        let waited = started.elapsed();
        assert!(
            Duration::from_secs(20) <= waited && waited < Duration::from_secs(21),
            "the pointer update at 5 s makes the tick at 10 s a busy interval, so the heartbeat comes at 20 s, not at \
             {waited:?}"
        );
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

// oracle: spec MS-RDPBCGR §1.3.1.3 (the server chooses the desktop size of a Deactivation-Reactivation Sequence in its
// Demand Active PDU, and the sequence re-executes only the Capability Exchange and Connection Finalization phases);
// reference mstsc (its reactivation Confirm Active still carries the size it connected at, which this client replays);
// design decision of this change: `RdpServerDisplay::request_initial_size` is the connection-time size request, so a
// reactivation doesn't make it again
#[tokio::test]
async fn reactivation_keeps_the_resized_display() {
    // mutant: the reactivation's Confirm Active asks the display for an initial size again, resizing it back.
    let (sender, receiver) = mpsc::channel(1);
    let display = Display::new(receiver);
    let initial_sizes = Arc::clone(&display.initial_sizes);
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(display)
        .build();
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        super::activation::play_client_with_network(&mut client, true, &[], None, None).await;
        sender
            .send(DisplayUpdate::Resize(DesktopSize {
                width: 1024,
                height: 768,
            }))
            .await
            .unwrap();
        let deactivate = read_frame(&mut client).await;
        let deactivate = decode::<X224<mcs::SendDataIndication<'_>>>(&deactivate).unwrap().0;
        assert!(matches!(
            decode::<ShareControlHeader>(&deactivate.user_data)
                .unwrap()
                .share_control_pdu,
            ShareControlPdu::ServerDeactivateAll(_)
        ));
        let connected_at = DesktopSize {
            width: 1280,
            height: 720,
        };
        let demand =
            super::activation::reactivate_client_with_capabilities(&mut client, connected_at, Vec::new()).await;
        let bitmap = demand
            .iter()
            .find_map(|capability| match capability {
                CapabilitySet::Bitmap(bitmap) => Some(bitmap),
                _ => None,
            })
            .expect("a Bitmap capability set in the Demand Active");
        assert_eq!((bitmap.desktop_width, bitmap.desktop_height), (1024, 768));
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
    assert_eq!(
        *initial_sizes.lock().unwrap(),
        [DesktopSize {
            width: 1280,
            height: 720,
        }],
        "only the first activation asks for an initial size, with the size the client connected at"
    );
}

// oracle: spec MS-RDPEDISP §1.3: a server remoting graphics over MS-RDPEGFX restarts the pipeline to resize, without a
// Deactivation-Reactivation Sequence.
#[tokio::test(start_paused = true)]
async fn graphics_resize_keeps_the_display_session() {
    // mutant: GraphicsResize handled as Resize, which sends Deactivate All and starts a new display session.
    let (sender, receiver) = mpsc::channel(2);
    let (mut server, pipeline) = graphics_pipeline_server(receiver);
    let events = server.event_sender().clone();
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let (dvc, graphics) = start_graphics_pipeline(&mut client).await;
        let size = DesktopSize {
            width: 1920,
            height: 1080,
        };
        let (surface, messages) = {
            let handle = pipeline.lock().unwrap().clone().unwrap();
            let mut gfx = handle.lock().unwrap();
            gfx.resize_with_monitors(size.width, size.height, super::acceptor::dual_monitors());
            let surface = gfx.create_surface(640, 480).unwrap();
            let messages = ironrdp_dvc::encode_dvc_messages(
                gfx.channel_id().unwrap(),
                gfx.drain_output(),
                ironrdp_svc::ChannelFlags::empty(),
            )
            .unwrap();
            (surface, messages)
        };
        events
            .send(ServerEvent::Egfx(ironrdp_server::EgfxServerMessage::SendMessages {
                messages,
            }))
            .unwrap();
        sender.send(DisplayUpdate::GraphicsResize(size)).await.unwrap();
        // oracle: spec MS-RDPEGFX §2.2.2.14 (the reset describes the session, not the first surface).
        let mut decoder = ironrdp_graphics::zgfx::Decompressor::new();
        let mut pdus = Vec::new();
        for _ in 0..2 {
            let DrdynvcServerPdu::Data(data) = read_dvc(&mut client, dvc).await else {
                panic!("expected graphics data");
            };
            assert_eq!(data.channel_id(), graphics);
            let DrdynvcDataPdu::Data(data) = data else {
                panic!("expected unfragmented graphics data");
            };
            let mut bytes = Vec::new();
            decoder.decompress(data.data(), &mut bytes).unwrap();
            pdus.push(decode::<GfxPdu>(&bytes).unwrap());
        }
        let [GfxPdu::ResetGraphics(reset), GfxPdu::CreateSurface(created)] = pdus.as_slice() else {
            panic!("expected one graphics reset before the first surface");
        };
        assert_eq!((reset.width, reset.height), (1920, 1080));
        assert_eq!(reset.monitors, super::acceptor::dual_monitors());
        assert_eq!(created.surface_id, surface);
        // A new display session would not see this update: `Display` hands its receiver to the first one only.
        sender.send(DisplayUpdate::HidePointer).await.unwrap();
        let (action, frame) = tokio::time::timeout(Duration::from_secs(5), client.read_pdu())
            .await
            .expect("the display session must go on")
            .unwrap();
        assert_eq!(
            action,
            Action::FastPath,
            "expected the pointer update, not Deactivate All"
        );
        let mut cursor = ReadCursor::new(&frame);
        decode_cursor::<FastPathHeader>(&mut cursor).unwrap();
        let update = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor).unwrap();
        assert_eq!(update.update_code, UpdateCode::HiddenPointer);
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

// oracle: spec MS-RDPBCGR §3.3.5.8.1.1 and §3.3.5.8.1.2: in-flight keyboard events reach the session.
#[tokio::test]
async fn in_flight_keyboard_input_survives_reactivation_before_confirm() {
    let (display_tx, display_rx) = mpsc::channel(1);
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_input_handler(InputRecorder(input_tx))
        .with_display_handler(Display::new(display_rx))
        .build();
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        let activation = super::activation::play_client_with_network(&mut client, true, &[], None, None).await;
        let size = DesktopSize {
            width: 1024,
            height: 768,
        };
        display_tx.send(DisplayUpdate::Resize(size)).await.unwrap();
        let deactivate = read_frame(&mut client).await;
        let deactivate = decode::<X224<mcs::SendDataIndication<'_>>>(&deactivate).unwrap().0;
        assert!(matches!(
            decode::<ShareControlHeader>(&deactivate.user_data)
                .unwrap()
                .share_control_pdu,
            ShareControlPdu::ServerDeactivateAll(_)
        ));

        let pressed = FastPathInput::single(FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e));
        let slow = ShareDataPdu::Input(InputEventPdu(vec![
            InputEvent::ScanCode(ScanCodePdu {
                flags: ScanCodeFlags::DOWN,
                key_code: 0x30,
            }),
            InputEvent::ScanCode(ScanCodePdu {
                flags: ScanCodeFlags::RELEASE,
                key_code: 0x30,
            }),
        ]));
        let slow = super::acceptor::encode_send_data_request(
            activation.user_channel_id,
            deactivate.channel_id,
            &super::acceptor::encode_client_share_data(slow),
        );
        let released = FastPathInput::single(FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e));
        // Input already in flight can arrive after the server sends Deactivate All.
        client.write_all(&encode_vec(&pressed).unwrap()).await.unwrap();
        client.write_all(&slow).await.unwrap();
        client.write_all(&encode_vec(&released).unwrap()).await.unwrap();
        super::activation::reactivate_client_with_capabilities(&mut client, size, Vec::new()).await;

        let mut events = Vec::new();
        for _ in 0..4 {
            events.push(
                tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
                    .await
                    .expect("in-flight keyboard event is delivered")
                    .expect("input receiver remains open"),
            );
        }
        assert!(matches!(
            events.as_slice(),
            [
                KeyboardEvent::Pressed {
                    code: 0x1e,
                    extended: false,
                    extended1: false
                },
                KeyboardEvent::Pressed {
                    code: 0x30,
                    extended: false,
                    extended1: false
                },
                KeyboardEvent::Released {
                    code: 0x30,
                    extended: false,
                    extended1: false
                },
                KeyboardEvent::Released {
                    code: 0x1e,
                    extended: false,
                    extended1: false
                }
            ]
        ));
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

/// A `width`x`height` BgrX32 update at the origin, all one gray, which fills a desktop of that size.
fn gray_desktop(width: u16, height: u16) -> BitmapUpdate {
    let stride = usize::from(width) * 4;
    BitmapUpdate {
        x: 0,
        y: 0,
        width: NonZeroU16::new(width).unwrap(),
        height: NonZeroU16::new(height).unwrap(),
        format: PixelFormat::BgrX32,
        data: vec![0x80; stride * usize::from(height)].into(),
        stride: NonZeroUsize::new(stride).unwrap(),
    }
}

/// Reads Fast-Path updates until a Hidden Pointer one, and returns the bottom edge, exclusive, of every bitmap rectangle
/// sent before it.
async fn bitmap_bottoms_until_hidden_pointer(client: &mut TokioFramed<DuplexStream>) -> Vec<u16> {
    let mut bottoms = Vec::new();
    let mut data = Vec::new();
    loop {
        let (action, frame) = tokio::time::timeout(Duration::from_secs(5), client.read_pdu())
            .await
            .expect("the display session must go on")
            .unwrap();
        if action != Action::FastPath {
            continue;
        }
        let mut cursor = ReadCursor::new(&frame);
        decode_cursor::<FastPathHeader>(&mut cursor).unwrap();
        let update = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor).unwrap();
        data.extend_from_slice(update.data);
        if matches!(update.fragmentation, Fragmentation::First | Fragmentation::Next) {
            continue;
        }
        match update.update_code {
            UpdateCode::HiddenPointer => return bottoms,
            UpdateCode::Bitmap => bottoms.extend(
                decode::<BitmapUpdateData<'_>>(&data)
                    .unwrap()
                    .rectangles
                    .iter()
                    .map(|tile| tile.rectangle.bottom + 1),
            ),
            _ => {}
        }
        data.clear();
    }
}

// oracle: spec MS-RDPEDISP §1.3 (a graphics pipeline resize goes on with the display session, at the new size) and
// MS-RDPBCGR §2.2.9.1.2.1.2 (a client draws the bitmap rectangles it is sent); the first desktop is 720 rows, so the
// client was never sent rows 720 to 799, and only a rectangle reaching row 799 can draw them
#[tokio::test(start_paused = true)]
async fn graphics_resize_sends_the_rows_an_enlarged_desktop_adds() {
    // mutant: GraphicsResize keeps the old-size framebuffer, and the bitmap filling the larger desktop is diffed
    // against it, leaving out the rows the old one did not have.
    let (sender, receiver) = mpsc::channel(4);
    let (mut server, pipeline) = graphics_pipeline_server(receiver);
    let (client, server_stream) = tokio::io::duplex(64 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        start_graphics_pipeline(&mut client).await;
        sender
            .send(DisplayUpdate::Bitmap(gray_desktop(1280, 720)))
            .await
            .unwrap();
        sender.send(DisplayUpdate::HidePointer).await.unwrap();
        assert_eq!(
            bitmap_bottoms_until_hidden_pointer(&mut client).await.iter().max(),
            Some(&720)
        );

        let enlarged = DesktopSize {
            width: 1280,
            height: 800,
        };
        resize_pipeline(&pipeline, enlarged);
        sender.send(DisplayUpdate::GraphicsResize(enlarged)).await.unwrap();
        sender
            .send(DisplayUpdate::Bitmap(gray_desktop(1280, 800)))
            .await
            .unwrap();
        sender.send(DisplayUpdate::HidePointer).await.unwrap();
        assert_eq!(
            bitmap_bottoms_until_hidden_pointer(&mut client).await.iter().max(),
            Some(&800),
            "the rows below the old desktop must be sent"
        );
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

/// The graphics pipeline of the connection a [`graphics_pipeline_server`] runs, once it has one.
type Pipeline = Arc<Mutex<Option<GfxServerHandle>>>;

struct GfxFactory(Pipeline);

impl ServerEventSender for GfxFactory {
    fn set_sender(&mut self, _: mpsc::UnboundedSender<ServerEvent>) {}
}

impl GfxServerFactory for GfxFactory {
    fn build_gfx_handler(&self, _: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(GfxHandler)
    }

    fn build_server_with_handle(&self, ctx: GfxContext) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let handle = Arc::new(Mutex::new(GraphicsPipelineServer::new(self.build_gfx_handler(ctx))));
        *self.0.lock().unwrap() = Some(Arc::clone(&handle));
        Some((GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

/// Restarts `pipeline` at `size`, queuing its Reset Graphics PDU, as a display does before a
/// [`DisplayUpdate::GraphicsResize`].
fn resize_pipeline(pipeline: &Pipeline, size: DesktopSize) {
    let handle = pipeline.lock().unwrap().clone().expect("a graphics pipeline");
    let mut server = handle.lock().unwrap();
    assert!(server.is_ready(), "the pipeline must be ready to resize");
    server.resize(size.width, size.height);
}

struct GfxHandler;

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, _: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, _: &GfxCapabilitySet) {}
}

/// A server offering the graphics pipeline, whose display session gets the updates sent to `receiver`, and its
/// connection's pipeline.
fn graphics_pipeline_server(receiver: mpsc::Receiver<DisplayUpdate>) -> (RdpServer, Pipeline) {
    let pipeline = Pipeline::default();
    let server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(Display::new(receiver))
        .with_gfx_factory(Some(Box::new(GfxFactory(Arc::clone(&pipeline)))))
        .build();
    (server, pipeline)
}

/// Reads a Deactivate All PDU, completes the reactivation, and checks that its Demand Active PDU carries `size`.
async fn assert_reactivates_at(client: &mut TokioFramed<DuplexStream>, size: DesktopSize) {
    let deactivate = read_frame(client).await;
    let deactivate = decode::<X224<mcs::SendDataIndication<'_>>>(&deactivate).unwrap().0;
    assert!(matches!(
        decode::<ShareControlHeader>(&deactivate.user_data)
            .unwrap()
            .share_control_pdu,
        ShareControlPdu::ServerDeactivateAll(_)
    ));
    let demand = super::activation::reactivate_client_with_capabilities(
        client,
        DesktopSize {
            width: 1280,
            height: 720,
        },
        Vec::new(),
    )
    .await;
    let bitmap = demand
        .iter()
        .find_map(|capability| match capability {
            CapabilitySet::Bitmap(bitmap) => Some(bitmap),
            _ => None,
        })
        .expect("a Bitmap capability set in the Demand Active");
    assert_eq!((bitmap.desktop_width, bitmap.desktop_height), (size.width, size.height));
}

/// Connects a client that advertises the graphics pipeline, opens the pipeline's channel and completes its capability
/// exchange, so the server's pipeline is ready once this returns.
async fn start_graphics_pipeline(client: &mut TokioFramed<DuplexStream>) -> (u16, u32) {
    let activation = super::activation::play_client_with_graphics_pipeline(
        client,
        ClientNetworkData {
            channels: vec![make_channel_definition(
                &StaticVirtualChannel::new(DrdynvcServer::new()),
            )],
        },
    )
    .await;
    let user = activation.user_channel_id;
    let [dvc] = activation.static_channel_ids.as_slice() else {
        panic!("expected one dynamic-channel static virtual channel");
    };
    assert!(matches!(
        read_dvc(client, *dvc).await,
        DrdynvcServerPdu::Capabilities(_)
    ));
    let caps = DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(CapsVersion::V2));
    client
        .write_all(&client_encode_svc_messages(vec![SvcMessage::from(caps)], *dvc, user).unwrap())
        .await
        .unwrap();
    let graphics = loop {
        let DrdynvcServerPdu::Create(create) = read_dvc(client, *dvc).await else {
            panic!("expected DVC creation");
        };
        if create.channel_name() == ironrdp_egfx::CHANNEL_NAME {
            break create.channel_id();
        }
    };
    let created = DrdynvcClientPdu::Create(CreateResponsePdu::new(graphics, CreationStatus::OK));
    let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[GfxCapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }]));
    let advertise = DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
        graphics,
        encode_vec(&advertise).unwrap(),
    )));
    client
        .write_all(
            &client_encode_svc_messages(vec![SvcMessage::from(created), SvcMessage::from(advertise)], *dvc, user)
                .unwrap(),
        )
        .await
        .unwrap();
    // The Capabilities Confirm PDU, sent once the server has taken the capabilities.
    loop {
        if let DrdynvcServerPdu::Data(data) = read_dvc(client, *dvc).await
            && data.channel_id() == graphics
        {
            return (*dvc, graphics);
        }
    }
}

// oracle: spec MS-RDPEGFX §2.2.2.14 (over the graphics pipeline, only the Reset Graphics PDU gives the client a new
// output size) and MS-RDPBCGR §1.3.1.3 (a reactivation's Demand Active PDU carries the server's desktop size); a client
// without a ready pipeline can only learn the new size from a reactivation
#[tokio::test(start_paused = true)]
async fn graphics_resize_without_a_ready_pipeline_reactivates() {
    // mutant: GraphicsResize without a ready pipeline only resizes the server's encoder, and the client keeps its old
    // desktop size.
    let (sender, receiver) = mpsc::channel(2);
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_no_security()
        .with_no_input()
        .with_display_handler(Display::new(receiver))
        .build();
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        super::activation::play_client_with_network(&mut client, true, &[], None, None).await;
        sender
            .send(DisplayUpdate::GraphicsResize(DesktopSize {
                width: 1024,
                height: 768,
            }))
            .await
            .unwrap();
        assert_reactivates_at(
            &mut client,
            DesktopSize {
                width: 1024,
                height: 768,
            },
        )
        .await;
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}

// oracle: spec MS-RDPEGFX §2.2.2.14 (a Reset Graphics PDU gives the client the pipeline's new output size) and
// MS-RDPBCGR §1.3.1.3 (a reactivation's Demand Active PDU carries the server's desktop size); a pipeline that queued no
// Reset Graphics PDU for the new size leaves the client only a reactivation to learn it from
#[tokio::test(start_paused = true)]
async fn graphics_resize_without_a_reset_graphics_of_that_size_reactivates() {
    // mutant: GraphicsResize only checks that the pipeline is ready, and the client keeps its old desktop size.
    let (sender, receiver) = mpsc::channel(2);
    let (mut server, _pipeline) = graphics_pipeline_server(receiver);
    let (client, server_stream) = tokio::io::duplex(16 * 1024);
    let client = async move {
        let mut client = TokioFramed::new(client);
        start_graphics_pipeline(&mut client).await;
        let size = DesktopSize {
            width: 1024,
            height: 768,
        };
        sender.send(DisplayUpdate::GraphicsResize(size)).await.unwrap();
        assert_reactivates_at(&mut client, size).await;
        client
            .write_all(
                &encode_vec(&X224(mcs::DisconnectProviderUltimatum {
                    reason: mcs::DisconnectReason::UserRequested,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(server.run_connection(server_stream), client);
    result.unwrap();
}
