#![cfg(target_arch = "wasm32")]

use core::any::TypeId;

use futures_util::future::{Either, select};
use iron_remote_desktop::{IronError as _, Session as _};
use ironrdp::connector::connection_activation::ConnectionActivationFactory;
use ironrdp::pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp::pdu::gcc::RdpVersion;
use ironrdp::pdu::mcs::{DisconnectProviderUltimatum, DisconnectReason, McsMessage, SendDataRequest};
use ironrdp::pdu::rdp::capability_sets::{InputFlags, WindowSupportLevel};
use ironrdp::pdu::x224::X224;
use ironrdp_core::{Encode as _, WriteCursor};
use ironrdp_pdu::window::{
    DesktopOrder, MonitoredDesktop, ShowState, WindowOrder, WindowOrderBody, WindowPoint, WindowSize, WindowState,
    WindowStyle, WindowingOrder,
};
use ironrdp_rail::pdu::{ClientStatusPdu, ExecutePdu, HandshakeExPdu, HandshakePdu, RailPdu};
use ironrdp_svc::SvcMessage;
use wasm_bindgen_test::wasm_bindgen_test;

use super::*;

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;
const RAIL_CHANNEL_ID: u16 = 1004;
const SHARE_ID: u32 = 0x0001_0000;

struct RestoreGlobals(js_sys::Function);

impl Drop for RestoreGlobals {
    fn drop(&mut self) {
        self.0.call0(&JsValue::NULL).expect("restore browser globals");
    }
}

/// A Fast-Path Orders update carrying `orders` ([MS-RDPBCGR] 2.2.9.1.2.1.2, [MS-RDPERP] 2.2.1.3).
fn windowing_orders(orders: &[WindowingOrder]) -> Vec<u8> {
    let mut data = u16::try_from(orders.len()).expect("order count").to_le_bytes().to_vec();
    for order in orders {
        let start = data.len();
        data.resize(start + order.size(), 0);
        order
            .encode(&mut WriteCursor::new(&mut data[start..]))
            .expect("encode windowing order");
    }
    let update = FastPathUpdatePdu {
        fragmentation: Fragmentation::Single,
        update_code: UpdateCode::Orders,
        compression_flags: None,
        compression_type: None,
        data: &data,
    };
    let mut frame =
        ironrdp_core::encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), update.size())).expect("encode header");
    frame.extend(ironrdp_core::encode_vec(&update).expect("encode update"));
    frame
}

/// What a RemoteApp session reported to the page and sent on the RAIL channel.
struct RemoteAppRun {
    window_lists: Vec<JsValue>,
    rail_pdus: Vec<RailPdu>,
}

/// The RAIL PDUs in the frames the client wrote, in order.
fn sent_rail_pdus(frames: &[Vec<u8>]) -> Vec<RailPdu> {
    let mut pdus = Vec::new();
    for frame in frames {
        let mut cursor = ironrdp_core::ReadCursor::new(frame);
        while !cursor.is_empty() {
            let X224(request) =
                ironrdp_core::decode_cursor::<X224<SendDataRequest<'_>>>(&mut cursor).expect("decode a client frame");
            if request.channel_id == RAIL_CHANNEL_ID {
                // Past the Channel PDU Header ([MS-RDPBCGR] 2.2.6.1.1): one chunk per RAIL PDU here.
                let payload = request.user_data.get(8..).expect("a channel PDU header");
                pdus.push(ironrdp_core::decode::<RailPdu>(payload).expect("decode a RAIL PDU"));
            }
        }
    }
    pdus
}

/// Runs a RemoteApp session that launches `launch`, receives `frames` and is disconnected after
/// `end_after_ms`.
async fn run_remote_app_session(frames: Vec<Vec<u8>>, launch: Option<ExecutePdu>, end_after_ms: u32) -> RemoteAppRun {
    let fixture = js_sys::Function::new_no_args(
        r#"
        const previous = {
            CanvasRenderingContext2D: globalThis.CanvasRenderingContext2D,
            ImageData: globalThis.ImageData,
        };
        globalThis.CanvasRenderingContext2D = class { putImageData() {} };
        globalThis.ImageData = class {};
        const socket = {
            readyState: 1,
            listeners: new Map(),
            addEventListener(type, listener) { this.listeners.set(type, listener); },
            removeEventListener() {},
            close() {},
            dispatchEvent() {},
            emit(data) { this.listeners.get("message")({ data }); },
            emitLater(data, ms) { setTimeout(() => this.emit(data), ms); },
        };
        return {
            socket,
            canvas: { getContext() { return new CanvasRenderingContext2D(); } },
            restore() {
                for (const [name, value] of Object.entries(previous)) {
                    if (value === undefined) delete globalThis[name];
                    else globalThis[name] = value;
                }
            },
        };
        "#,
    )
    .call0(&JsValue::NULL)
    .expect("create browser fixture");
    let get = |name| js_sys::Reflect::get(&fixture, &JsValue::from_str(name)).expect("read browser fixture");
    let _restore = RestoreGlobals(get("restore").unchecked_into());
    let socket = get("socket");
    let canvas: HtmlCanvasElement = get("canvas").unchecked_into();
    let websocket =
        WebSocket::try_from(socket.clone().unchecked_into::<web_sys::WebSocket>()).expect("create WebSocket adapter");
    let (reader, _writer) = futures_util::AsyncReadExt::split(websocket);
    let emitter = |name| -> js_sys::Function {
        js_sys::Reflect::get(&socket, &JsValue::from_str(name))
            .expect("read message emitter")
            .unchecked_into()
    };
    let buffer = |frame: &[u8]| js_sys::Uint8Array::from(frame).buffer();
    for frame in &frames {
        emitter("emit")
            .call1(&socket, &buffer(frame))
            .expect("deliver server frame");
    }
    let disconnect = ironrdp_core::encode_vec(&X224(McsMessage::DisconnectProviderUltimatum(
        DisconnectProviderUltimatum::from_reason(DisconnectReason::ProviderInitiated),
    )))
    .expect("encode disconnect");
    emitter("emitLater")
        .call2(&socket, &buffer(&disconnect), &JsValue::from(end_after_ms))
        .expect("schedule the disconnection");

    let lists = js_sys::Array::new();
    let callback: js_sys::Function = js_sys::Function::new_with_args("lists", "return list => lists.push(list)")
        .call1(&JsValue::NULL, &lists)
        .expect("create window list callback")
        .unchecked_into();
    let (writer_tx, mut writer_rx) = mpsc::unbounded();
    let (input_events_tx, input_events_rx) = mpsc::unbounded();
    let desktop_size = connector::DesktopSize {
        width: 800,
        height: 600,
    };
    let config = build_config(
        Logon::default(),
        "ironrdp-web-test".to_owned(),
        DesktopSize {
            width: 800,
            height: 600,
        },
        false,
        SecurityConfig {
            enable_credssp: true,
            enable_standard_rdp_security: false,
        },
    );
    let mut static_channels = ironrdp_svc::StaticChannelSet::new();
    static_channels.insert(crate::rail::channel(0, 800, 600));
    static_channels.attach_channel_id(TypeId::of::<RailClient>(), RAIL_CHANNEL_ID);
    let session = Session {
        desktop_size,
        input_database: RefCell::new(ironrdp::input::Database::new()),
        writer_tx,
        input_events_tx,
        render_canvas: canvas,
        set_cursor_style_callback: js_sys::Function::new_no_args(""),
        set_cursor_style_callback_context: JsValue::NULL,
        audio_playback_callback: None,
        drive_request_callback: None,
        camera_callback: None,
        camera: None,
        webauthn_callback: None,
        webauthn_open_channels: None,
        monitor_layout_callback: None,
        rail_windows_callback: Some(callback),
        rail_execute_result_callback: None,
        canvas_resized_callback: None,
        initial_rail_execute: RefCell::new(launch),
        held_layout: HeldLayout::default(),
        stats: Rc::new(crate::stats::SessionStats::default()),
        input_events_rx: RefCell::new(Some(input_events_rx)),
        rdp_reader: RefCell::new(Some((reader, BytesMut::new()))),
        clipboard: RefCell::new(Some(None)),
        printer: RefCell::new(Some(None)),
        connection_result: RefCell::new(Some(connector::ConnectionResult {
            selected_protocol: ironrdp_pdu::nego::SecurityProtocol::SSL,
            kerberos_authenticated: false,
            rail_support_level: None,
            io_channel_id: IO_CHANNEL_ID,
            user_channel_id: USER_CHANNEL_ID,
            message_channel_id: None,
            share_id: SHARE_ID,
            static_channels,
            desktop_size,
            input_flags: InputFlags::empty(),
            enable_server_pointer: false,
            pointer_software_rendering: false,
            refresh_rect_support: false,
            suppress_output_support: false,
            window_support_level: Some(WindowSupportLevel::SupportedEx),
            drawing_orders_color_depth: None,
            monitor_layout: None,
            network_characteristics: None,
            activation_factory: ConnectionActivationFactory::new(config, IO_CHANNEL_ID, USER_CHANNEL_ID),
            compression_type: None,
            server_rdp_version: RdpVersion::V5_PLUS,
        })),
    };

    match select(
        Box::pin(session.run()),
        Box::pin(gloo_timers::future::TimeoutFuture::new(5_000)),
    )
    .await
    {
        Either::Left((Ok(_), _)) => {}
        Either::Left((Err(error), _)) => panic!("session failed: {}", error.backtrace()),
        Either::Right(_) => panic!("session timed out"),
    }

    let mut written = Vec::new();
    while let Ok(frame) = writer_rx.try_recv() {
        written.push(frame);
    }
    RemoteAppRun {
        window_lists: lists.iter().collect(),
        rail_pdus: sent_rail_pdus(&written),
    }
}

fn property(object: &JsValue, key: &str) -> JsValue {
    js_sys::Reflect::get(object, &JsValue::from_str(key)).expect("read window property")
}

#[wasm_bindgen_test]
async fn a_remote_app_session_lists_the_window_the_server_opens() {
    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 - a New Window order with its title and show state.
    // oracle: spec MS-RDPERP §3.2.5.1.8 - ActiveWindowId names the active window.
    // oracle: reference crates/ironrdp-client/src/rdp.rs hands the session the window support level after the
    // first activation, as after a reactivation, or the session decodes no windowing orders.
    const NOTEPAD: u32 = 0x0003_0F2A;
    let opened = WindowingOrder::Window(WindowOrder {
        window_id: NOTEPAD,
        is_new: true,
        body: WindowOrderBody::State(Box::new(WindowState {
            owner_window_id: Some(0),
            style: Some(WindowStyle {
                style: 0x14CF_0000,          // WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPSIBLINGS
                extended_style: 0x0000_0100, // WS_EX_WINDOWEDGE
            }),
            show_state: Some(ShowState::Show),
            title: Some("Untitled - Notepad".to_owned()),
            window_offset: Some(WindowPoint { x: 100, y: 80 }),
            window_size: Some(WindowSize {
                width: 640,
                height: 480,
            }),
            ..WindowState::default()
        })),
    });
    let activated = WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
        hooked: true,
        active_window_id: Some(NOTEPAD),
        z_order: Some(vec![NOTEPAD]),
        ..MonitoredDesktop::default()
    }));

    let run = run_remote_app_session(vec![windowing_orders(&[opened, activated])], None, 0).await;

    let last = run.window_lists.last().expect("a window list");
    let windows = js_sys::Array::from(last);
    assert_eq!(windows.length(), 1);
    let window = windows.get(0);
    assert_eq!(property(&window, "id").as_f64(), Some(f64::from(NOTEPAD)));
    assert_eq!(
        property(&window, "title").as_string().as_deref(),
        Some("Untitled - Notepad")
    );
    assert_eq!(property(&window, "state").as_string().as_deref(), Some("normal"));
    assert_eq!(property(&window, "active").as_bool(), Some(true));
}

fn server_rail_handshake() -> Vec<u8> {
    ironrdp_svc::server_encode_svc_messages(
        vec![SvcMessage::from(RailPdu::Handshake(HandshakePdu {
            build_number: 26100,
        }))],
        RAIL_CHANNEL_ID,
        USER_CHANNEL_ID,
    )
    .expect("encode the server's handshake")
}

#[wasm_bindgen_test]
async fn the_program_is_launched_once_the_server_s_rail_handshake_arrives() {
    // oracle: spec MS-RDPERP §1.3.2.3 - the client's launch (a Client Execute PDU, §2.2.2.3.1) waits for the
    // server's handshake, which the client answers with its own first.
    // oracle: reference crates/ironrdp-client/src/rdp.rs releases what waited for the handshake 250 ms after it.
    let notepad = ExecutePdu {
        flags: 0,
        executable: "||notepad".to_owned(),
        working_directory: String::new(),
        arguments: String::new(),
    };

    let run = run_remote_app_session(vec![server_rail_handshake()], Some(notepad.clone()), 1_000).await;

    assert!(
        matches!(run.rail_pdus.first(), Some(RailPdu::Handshake(_))),
        "{:?}",
        run.rail_pdus
    );
    let executes: Vec<_> = run
        .rail_pdus
        .iter()
        .filter_map(|pdu| match pdu {
            RailPdu::Execute(execute) => Some(execute),
            _ => None,
        })
        .collect();
    assert_eq!(executes, [&notepad]);
    assert!(
        matches!(run.rail_pdus.last(), Some(RailPdu::Execute(_))),
        "the launch follows the initialization: {:?}",
        run.rail_pdus
    );
}

#[wasm_bindgen_test]
async fn a_remote_app_session_moves_and_sizes_windows_on_the_client() {
    // oracle: spec MS-RDPERP §1.3.2.5 - a client that supports local move/resize says so in its Client
    // Information PDU (§2.2.2.2.2, TS_RAIL_CLIENTSTATUS_ALLOWLOCALMOVESIZE).
    let run = run_remote_app_session(vec![server_rail_handshake()], None, 100).await;

    let status = run.rail_pdus.iter().find_map(|pdu| match pdu {
        RailPdu::ClientStatus(status) => Some(status.flags),
        _ => None,
    });
    assert!(
        status.is_some_and(|flags| flags & ClientStatusPdu::ALLOW_LOCAL_MOVE_SIZE != 0),
        "{:?}",
        run.rail_pdus
    );
    // oracle: spec MS-RDPERP §2.2.2.2.2 - TS_RAIL_CLIENTSTATUS_WINDOW_RESIZE_MARGIN_SUPPORTED asks the
    // server for the resize margins (§2.2.1.3.1.2.1) that the Client Window Move PDU's rectangle counts.
    assert!(
        status.is_some_and(|flags| flags & ClientStatusPdu::WINDOW_RESIZE_MARGIN != 0),
        "{:?}",
        run.rail_pdus
    );
}

#[wasm_bindgen_test]
async fn the_program_is_launched_once_the_server_s_enhanced_remote_app_handshake_arrives() {
    // oracle: spec MS-RDPERP §2.2.2.2.3 - a server that takes Enhanced RemoteApp sends a HandshakeEx PDU in place
    // of the Handshake PDU, which the client answers as it answers a Handshake PDU.
    let handshake_ex = ironrdp_svc::server_encode_svc_messages(
        vec![SvcMessage::from(RailPdu::HandshakeEx(HandshakeExPdu {
            build_number: 26100,
            flags: HandshakeExPdu::HIDEF,
        }))],
        RAIL_CHANNEL_ID,
        USER_CHANNEL_ID,
    )
    .expect("encode the server's HandshakeEx");
    let notepad = ExecutePdu {
        flags: 0,
        executable: "||notepad".to_owned(),
        working_directory: String::new(),
        arguments: String::new(),
    };

    let run = run_remote_app_session(vec![handshake_ex], Some(notepad.clone()), 1_000).await;

    assert!(
        matches!(run.rail_pdus.first(), Some(RailPdu::Handshake(_))),
        "{:?}",
        run.rail_pdus
    );
    assert!(
        matches!(run.rail_pdus.last(), Some(RailPdu::Execute(execute)) if *execute == notepad),
        "{:?}",
        run.rail_pdus
    );
}
