//! Refresh Rect and Suppress Output PDUs, which ask the server to send or withhold display updates.

use ironrdp_core::encode_vec;
use ironrdp_pdu::Action;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::rdp::headers::{
    CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::refresh_rectangle::RefreshRectanglePdu;
use ironrdp_pdu::rdp::suppress_output::SuppressOutputPdu;
use ironrdp_server_session::{ServerActiveStage, ServerActiveStageOutput};

use super::{IO_CHANNEL_ID, USER_CHANNEL_ID, builder, client_frame, now};

/// Hands the stage one client Share Data PDU on the I/O channel.
fn send_share_data(stage: &mut ServerActiveStage, share_data_pdu: ShareDataPdu) -> Vec<ServerActiveStageOutput> {
    let header = ShareControlHeader {
        share_id: 0,
        pdu_source: USER_CHANNEL_ID,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu,
            stream_priority: StreamPriority::Medium,
            compression_flags: CompressionFlags::empty(),
            compression_type: ironrdp_pdu::rdp::client_info::CompressionType::K8,
        }),
    };
    let frame = client_frame(IO_CHANNEL_ID, encode_vec(&header).expect("encode the Share Data PDU"));
    stage.process(Action::X224, &frame, now()).expect("process the frame")
}

fn refresh_rect(areas_to_refresh: Vec<InclusiveRectangle>) -> ShareDataPdu {
    ShareDataPdu::RefreshRectangle(RefreshRectanglePdu { areas_to_refresh })
}

fn area(left: u16, top: u16, right: u16, bottom: u16) -> InclusiveRectangle {
    InclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

// oracle: spec MS-RDPBCGR §3.3.5.11.1 requires updated graphics data for the region the PDU specifies
// oracle: mutant redrawing nothing, only the first area, or another rectangle than the one bounding them
#[test]
fn a_refresh_rect_asks_for_the_area_bounding_its_areas() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(
        &mut stage,
        refresh_rect(vec![area(10, 20, 30, 40), area(100, 5, 110, 15)]),
    );

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Redraw(redraw)] if *redraw == area(10, 5, 110, 40)
        ),
        "{outputs:?}"
    );
}

// oracle: mutant bounding a reversed rectangle with the others, or asking to redraw when every one is reversed
#[test]
fn a_refresh_rect_leaves_out_reversed_areas() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(
        &mut stage,
        refresh_rect(vec![area(10, 20, 30, 40), area(200, 300, 100, 5)]),
    );

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::Redraw(redraw)] if *redraw == area(10, 20, 30, 40)
        ),
        "{outputs:?}"
    );

    let outputs = send_share_data(&mut stage, refresh_rect(vec![area(30, 20, 10, 40)]));

    assert!(outputs.is_empty(), "{outputs:?}");
}

// oracle: mutant dropping the resume, or the redraw, when the Refresh Rect PDU ends a suppression.
#[test]
fn a_refresh_rect_after_suppress_output_resumes_then_redraws() {
    let mut stage = builder(Default::default()).build();
    let outputs = send_share_data(
        &mut stage,
        ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect: None }),
    );
    assert!(
        matches!(outputs.as_slice(), [ServerActiveStageOutput::DisplaySuppressed(true)]),
        "{outputs:?}"
    );

    let outputs = send_share_data(&mut stage, refresh_rect(vec![area(0, 0, 63, 63)]));

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::DisplaySuppressed(false),
                ServerActiveStageOutput::Redraw(redraw),
            ] if *redraw == area(0, 0, 63, 63)
        ),
        "{outputs:?}"
    );
}

// oracle: mutant asking for a redraw when the PDU lists no area.
#[test]
fn a_refresh_rect_without_areas_asks_for_nothing() {
    let mut stage = builder(Default::default()).build();

    let outputs = send_share_data(&mut stage, refresh_rect(Vec::new()));

    assert!(outputs.is_empty(), "{outputs:?}");
}
