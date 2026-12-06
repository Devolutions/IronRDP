//! Moving the graphics onto the UDP transport, which a late Initiate Multitransport Response can allow
//! ([MS-RDPEDYC] 3.1.5.3).
//!
//! [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/

use ironrdp_core::encode_vec;
use ironrdp_pdu::Action;
use ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu;
use ironrdp_server_session::{ServerActiveStageBuilder, ServerActiveStageOutput};
use ironrdp_svc::SvcMessage;
use rstest::rstest;

use super::{MESSAGE_CHANNEL_ID, builder, client_frame, graphics_channels, now, open_graphics};

// oracle: spec MS-RDPEDYC §3.1.5.3 and §3.3.5.3.1 forbid Soft-Sync unless both peers negotiated SOFT_SYNC_TCP_TO_UDP
// and a successful Initiate Multitransport Response was received.
#[rstest]
#[case::soft_sync_not_negotiated(false, MultitransportResponsePdu::success(1), false)]
#[case::udp_failed(true, MultitransportResponsePdu::abort(1), false)]
#[case::udp_up(true, MultitransportResponsePdu::success(1), true)]
fn a_response_after_finalization_allows_migration_only_with_soft_sync_and_success(
    #[case] soft_sync_negotiated: bool,
    #[case] response: MultitransportResponsePdu,
    #[case] migrates: bool,
) {
    let mut stage = ServerActiveStageBuilder {
        soft_sync_negotiated,
        ..builder(graphics_channels())
    }
    .build();
    let graphics_id = open_graphics(&mut stage);
    let frame = client_frame(MESSAGE_CHANNEL_ID, encode_vec(&response).expect("encode the response"));
    stage
        .process(Action::X224, &frame, now())
        .expect("process the response");
    stage.udp_transport_opened();

    let outputs = stage
        .encode_egfx_messages(Some(graphics_id), vec![SvcMessage::from(vec![0; 16])], now())
        .expect("encode the graphics");

    let over_udp = outputs
        .iter()
        .any(|output| matches!(output, ServerActiveStageOutput::TunnelData { .. }));
    assert_eq!(over_udp, migrates, "{outputs:?}");
}
