//! Moving the graphics onto the UDP transport, which a late Initiate Multitransport Response can allow
//! ([MS-RDPEDYC] 3.1.5.3).
//!
//! [MS-RDPEDYC]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedyc/

use ironrdp_core::encode_vec;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_dvc::{DrdynvcServer, encode_dvc_messages};
use ironrdp_pdu::Action;
use ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu;
use ironrdp_server_session::ServerActiveStageOutput;
use ironrdp_svc::{ChannelFlags, SvcMessage};
use rstest::rstest;

use crate::dvc::TestPayload;

use super::{
    MESSAGE_CHANNEL_ID, builder, client_frame, graphics_channels, now, open_graphics,
    stage_with_graphics_and_audio_open,
};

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
    let mut builder = builder(graphics_channels());
    builder.activation.soft_sync_negotiated = soft_sync_negotiated;
    let mut stage = builder.build();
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

/// What the stage records as the tunnel of each dynamic channel in `channel_ids`.
fn tunnels_of(
    stage: &ironrdp_server_session::ServerActiveStage,
    channel_ids: &[u32],
) -> Vec<Option<SoftSyncTunnelType>> {
    let drdynvc = stage.get_svc_processor::<DrdynvcServer>().expect("DRDYNVC");
    channel_ids
        .iter()
        .map(|id| drdynvc.tunnel_for_outgoing_channel(*id))
        .collect()
}

fn graphics_went_over_udp(outputs: &[ServerActiveStageOutput]) -> bool {
    outputs
        .iter()
        .any(|output| matches!(output, ServerActiveStageOutput::TunnelData { .. }))
}

// oracle: spec MS-RDPEDYC §3.3.5.3.1, the request lists each dynamic channel the server will send over the tunnel.
#[test]
fn the_request_that_moves_the_graphics_also_moves_the_channels_it_is_given() {
    let (mut stage, graphics_id, audio_id) = stage_with_graphics_and_audio_open();

    let outputs = stage
        .encode_egfx_messages_with_udp_channels(
            Some(graphics_id),
            &[audio_id],
            vec![SvcMessage::from(vec![0; 16])],
            now(),
        )
        .expect("encode the graphics");

    assert!(graphics_went_over_udp(&outputs), "{outputs:?}");
    assert_eq!(
        tunnels_of(&stage, &[graphics_id, audio_id]),
        [
            Some(SoftSyncTunnelType::RELIABLE_UDP),
            Some(SoftSyncTunnelType::RELIABLE_UDP)
        ]
    );
}

// The specification states no rule for a channel the request does not list.
// Staying on TCP is inferred from MS-RDPEDYC 3.2.5.3.2 and 3.3.5.3.1.
// oracle: mutant moving a channel the embedder did not name onto the tunnel with the graphics.
#[test]
fn a_channel_the_request_does_not_list_stays_on_tcp() {
    let (mut stage, graphics_id, audio_id) = stage_with_graphics_and_audio_open();

    let outputs = stage
        .encode_egfx_messages(Some(graphics_id), vec![SvcMessage::from(vec![0; 16])], now())
        .expect("encode the graphics");

    assert!(graphics_went_over_udp(&outputs), "{outputs:?}");
    assert_eq!(
        tunnels_of(&stage, &[graphics_id, audio_id]),
        [Some(SoftSyncTunnelType::RELIABLE_UDP), None]
    );
}

// oracle: mutant dropping the skip of a repeated ID, so the request fails and the graphics stay on TCP.
#[test]
fn a_repeated_channel_does_not_keep_the_graphics_on_tcp() {
    let (mut stage, graphics_id, audio_id) = stage_with_graphics_and_audio_open();

    let outputs = stage
        .encode_egfx_messages_with_udp_channels(
            Some(graphics_id),
            &[graphics_id, audio_id, audio_id],
            vec![SvcMessage::from(vec![0; 16])],
            now(),
        )
        .expect("encode the graphics");

    assert!(graphics_went_over_udp(&outputs), "{outputs:?}");
    assert_eq!(
        tunnels_of(&stage, &[graphics_id, audio_id]),
        [
            Some(SoftSyncTunnelType::RELIABLE_UDP),
            Some(SoftSyncTunnelType::RELIABLE_UDP)
        ]
    );
}

// oracle: mutant listing a channel that is not open, so the request fails and the graphics stay on TCP.
#[test]
fn a_listed_channel_that_is_not_open_does_not_keep_the_graphics_on_tcp() {
    let (mut stage, graphics_id, audio_id) = stage_with_graphics_and_audio_open();
    let not_open_id = graphics_id.max(audio_id) + 100;

    let outputs = stage
        .encode_egfx_messages_with_udp_channels(
            Some(graphics_id),
            &[audio_id, not_open_id],
            vec![SvcMessage::from(vec![0; 16])],
            now(),
        )
        .expect("encode the graphics");

    assert!(graphics_went_over_udp(&outputs), "{outputs:?}");
    assert_eq!(
        tunnels_of(&stage, &[graphics_id, audio_id, not_open_id]),
        [
            Some(SoftSyncTunnelType::RELIABLE_UDP),
            Some(SoftSyncTunnelType::RELIABLE_UDP),
            None
        ]
    );
}

// oracle: mutant returning one frame for each TCP message, or a frame ahead of the tunnel data.
// The server hands the flow-control permit of an audio event to the one frame, so it has to come once and last.
#[test]
fn the_tcp_messages_of_one_call_come_back_in_one_frame_after_the_tunnel_data() {
    let (mut stage, graphics_id, audio_id) = stage_with_graphics_and_audio_open();
    // The graphics move onto the tunnel, and the audio channel, which the request does not list, stays on TCP.
    stage
        .encode_egfx_messages(Some(graphics_id), vec![SvcMessage::from(vec![0; 16])], now())
        .expect("encode the graphics");
    let data = |channel_id: u32| {
        encode_dvc_messages(
            channel_id,
            vec![Box::new(TestPayload(vec![0; 8]))],
            ChannelFlags::empty(),
        )
        .expect("encode the data")
    };
    let mut messages = data(audio_id);
    messages.extend(data(graphics_id));
    messages.extend(data(audio_id));

    let outputs = stage.encode_dvc_messages(messages).expect("encode the messages");

    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::TunnelData { .. },
                ServerActiveStageOutput::ResponseFrame(_)
            ]
        ),
        "{outputs:?}"
    );
}
