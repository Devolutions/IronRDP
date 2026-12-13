//! Client input on the core input path, the Advanced Input channel and the Display Control channel.

use ironrdp_ainput::{ClientPdu, MouseEventFlags, MousePdu};
use ironrdp_core::encode_vec;
use ironrdp_displaycontrol::pdu::{
    DisplayControlCapabilities, DisplayControlMonitorLayout, DisplayControlPdu, MonitorLayoutEntry,
};
use ironrdp_displaycontrol::server::DisplayControlServer;
use ironrdp_dvc::pdu::{ClosePdu, CreateResponsePdu, CreationStatus, DataPdu, DrdynvcClientPdu, DrdynvcDataPdu};
use ironrdp_dvc::{DrdynvcServer, DvcProcessor as _};
use ironrdp_pdu::Action;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_server_session::{AInputHandler, KeyboardEvent, MouseEvent, ServerActiveStage, ServerActiveStageOutput};
use ironrdp_svc::SvcProcessor as _;

use super::{
    IO_CHANNEL_ID, USER_CHANNEL_ID, builder, client_frame, confirm_drdynvc_capabilities, drdynvc_channels, now,
    open_dynamic_channel, send_drdynvc,
};

/// A stage that offers the Advanced Input and Display Control channels.
fn stage_offering_builtin_dvcs() -> ServerActiveStage {
    let mut stage = builder(drdynvc_channels(
        DrdynvcServer::new()
            .with_dynamic_channel(AInputHandler::new())
            .with_dynamic_channel(DisplayControlServer::new(DisplayControlCapabilities::single_monitor())),
    ))
    .build();
    confirm_drdynvc_capabilities(&mut stage);
    stage
}

/// A stage whose client opened the Advanced Input and Display Control channels, with their IDs.
fn stage_with_builtin_dvcs() -> (ServerActiveStage, u32, u32) {
    let mut stage = stage_offering_builtin_dvcs();
    let ainput_id = open_dynamic_channel::<AInputHandler>(&mut stage);
    let display_control_id = open_dynamic_channel::<DisplayControlServer>(&mut stage);
    (stage, ainput_id, display_control_id)
}

fn ainput_mouse_move(ainput_id: u32, x: i32, y: i32) -> DrdynvcClientPdu {
    let mouse = ClientPdu::Mouse(MousePdu {
        time: 0,
        flags: MouseEventFlags::MOVE,
        x,
        y,
    });
    DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
        ainput_id,
        encode_vec(&mouse).expect("encode the Advanced Input mouse PDU"),
    )))
}

/// Sends `events` over the core input path, in a Fast-Path Input Event PDU.
fn send_fast_path_input(
    stage: &mut ServerActiveStage,
    events: Vec<FastPathInputEvent>,
) -> Vec<ServerActiveStageOutput> {
    let input = FastPathInput::new(events).expect("a non-empty input PDU");
    stage
        .process(
            Action::FastPath,
            &encode_vec(&input).expect("encode the input PDU"),
            now(),
        )
        .expect("process the input PDU")
}

/// Sends a key press and a mouse move over the core input path.
fn send_core_input(stage: &mut ServerActiveStage) -> Vec<ServerActiveStageOutput> {
    send_fast_path_input(
        stage,
        vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 30),
            FastPathInputEvent::MouseEvent(ironrdp_pdu::input::MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: 12,
                y_position: 34,
            }),
        ],
    )
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2.2.1 and §2.2.8.1.1.3.1.1.3 decide the press, release and move.
#[test]
fn fast_path_input_becomes_input_outputs_in_wire_order() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_fast_path_input(
        &mut stage,
        vec![
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 30),
            FastPathInputEvent::MouseEvent(ironrdp_pdu::input::MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: 12,
                y_position: 34,
            }),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 30),
        ],
    );

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::Keyboard(KeyboardEvent::Pressed {
                    code: 30,
                    extended: false,
                    extended1: false
                }),
                ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 12, y: 34 }),
                ServerActiveStageOutput::Keyboard(KeyboardEvent::Released {
                    code: 30,
                    extended: false,
                    extended1: false
                }),
            ]
        ),
        "{outputs:?}"
    );
}

// oracle: mutant ignoring a client Shutdown Request PDU.
#[test]
fn shutdown_request_becomes_a_disconnect_output() {
    let mut stage = builder(Default::default()).build();
    let shutdown = ShareControlHeader {
        share_id: 0,
        pdu_source: USER_CHANNEL_ID,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::ShutdownRequest,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: ironrdp_pdu::rdp::client_info::CompressionType::K8,
        }),
    };
    let frame = client_frame(
        IO_CHANNEL_ID,
        encode_vec(&shutdown).expect("encode the Shutdown Request PDU"),
    );

    let outputs = stage.process(Action::X224, &frame, now()).expect("process the frame");

    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::Disconnect]),
        "{outputs:?}"
    );
}

// oracle: mutant handing over mouse events before the opened notice, or AInputHandler::start not reporting the
// opened channel
#[test]
fn opening_ainput_comes_before_its_mouse_events() {
    let mut stage = stage_offering_builtin_dvcs();
    let ainput_id = stage
        .get_svc_processor::<DrdynvcServer>()
        .expect("DRDYNVC")
        .get_channel_id_by_type::<AInputHandler>()
        .expect("Advanced Input is offered");

    // The channel opens and a mouse event arrives before the stage takes what the channels received.
    let drdynvc = stage.get_svc_processor_mut::<DrdynvcServer>().expect("DRDYNVC");
    for pdu in [
        DrdynvcClientPdu::Create(CreateResponsePdu::new(ainput_id, CreationStatus::OK)),
        ainput_mouse_move(ainput_id, 1, 2),
    ] {
        drdynvc
            .process(&encode_vec(&pdu).expect("encode the DRDYNVC PDU"))
            .expect("process the DRDYNVC PDU");
    }
    let outputs = send_drdynvc(&mut stage, ainput_mouse_move(ainput_id, 3, 4));

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::AdvancedInputOpened,
                ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 1, y: 2 }),
                ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 3, y: 4 }),
            ]
        ),
        "{outputs:?}"
    );
}

// oracle: mutant that does not take what the built-in dynamic channels received after DRDYNVC processing.
#[test]
fn dynamic_channel_input_reaches_the_outputs() {
    let (mut stage, ainput_id, display_control_id) = stage_with_builtin_dvcs();

    let outputs = send_drdynvc(&mut stage, ainput_mouse_move(ainput_id, 1, 2));
    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 1, y: 2 })]
        ),
        "{outputs:?}"
    );

    let layout = DisplayControlMonitorLayout::new(&[MonitorLayoutEntry::new_primary(800, 600).unwrap()]).unwrap();
    let outputs = send_drdynvc(
        &mut stage,
        DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            display_control_id,
            encode_vec(&DisplayControlPdu::MonitorLayout(layout.clone())).expect("encode the layout"),
        ))),
    );
    let [ServerActiveStageOutput::DisplayLayout(received)] = outputs.as_slice() else {
        panic!("expected the received layout, got {outputs:?}");
    };
    assert_eq!(*received, layout);
}

// oracle: mutant dropping core mouse input as soon as the Advanced Input channel opens.
#[test]
fn an_unused_advanced_input_channel_leaves_the_mouse_to_core_input() {
    let (mut stage, _, _) = stage_with_builtin_dvcs();

    let outputs = send_core_input(&mut stage);

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::Keyboard(KeyboardEvent::Pressed { code: 30, .. }),
                ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 12, y: 34 })
            ]
        ),
        "{outputs:?}"
    );
}

// oracle: mutant delivering core mouse input while Advanced Input owns the mouse.
#[test]
fn core_mouse_input_is_dropped_while_advanced_input_owns_the_mouse() {
    let (mut stage, ainput_id, _) = stage_with_builtin_dvcs();
    send_drdynvc(&mut stage, ainput_mouse_move(ainput_id, 1, 2));

    let outputs = send_core_input(&mut stage);

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Keyboard(KeyboardEvent::Pressed {
                code: 30,
                ..
            })]
        ),
        "{outputs:?}"
    );
}

// oracle: mutant keeping Advanced Input mouse ownership after the client closes the channel.
#[test]
fn closing_advanced_input_returns_the_mouse_to_core_input() {
    let (mut stage, ainput_id, _) = stage_with_builtin_dvcs();
    send_drdynvc(&mut stage, ainput_mouse_move(ainput_id, 1, 2));
    send_drdynvc(&mut stage, DrdynvcClientPdu::Close(ClosePdu::new(ainput_id)));

    let outputs = send_core_input(&mut stage);

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::Keyboard(KeyboardEvent::Pressed { code: 30, .. }),
                ServerActiveStageOutput::Mouse(MouseEvent::Move { x: 12, y: 34 })
            ]
        ),
        "{outputs:?}"
    );
}

// oracle: mutant leaving AInputHandler without a 4 KiB DVC message size bound.
#[test]
fn advanced_input_bounds_inbound_dvc_messages() {
    assert_eq!(AInputHandler::new().max_message_size(), Some(4 * 1024));
}
