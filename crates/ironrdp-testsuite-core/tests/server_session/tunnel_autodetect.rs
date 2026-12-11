//! Bandwidth Measure Results the client returns in RDP_TUNNEL_SUBHEADERs on the UDP tunnel ([MS-RDPBCGR] 1.3.9).
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_core::encode_vec;
use ironrdp_pdu::rdp::autodetect::AutoDetectResponse;
use ironrdp_rdpemt::{SubHeaderType, TunnelSubHeader};
use ironrdp_server_session::{AutoDetectMeasurement, ServerActiveStageOutput};
use ironrdp_svc::SvcMessage;

use super::{now, stage_with_graphics_on_udp};

// oracle: spec MS-RDPBCGR §2.2.14.2.1, 125 000 bytes in 1000 ms is 1000 kbit/s.
// oracle: mutant failing the whole batch on a malformed sub-header, or taking a request for a response.
#[test]
fn bandwidth_results_on_the_tunnel_complete_the_measurement() {
    let (mut stage, graphics_id) = stage_with_graphics_on_udp();
    // Large enough to be bracketed with a measurement.
    let outputs = stage
        .encode_egfx_messages(Some(graphics_id), vec![SvcMessage::from(vec![1; 10 * 1024])], now())
        .expect("encode the graphics");
    let Some(ServerActiveStageOutput::TunnelData { sub_headers, .. }) = outputs.first() else {
        panic!("expected the bandwidth Start first, got {outputs:?}");
    };
    let sequence_number = u16::from_le_bytes([sub_headers[0].data[0], sub_headers[0].data[1]]);

    let results = AutoDetectResponse::BandwidthMeasureResults {
        sequence_number,
        response_type: 0x000B,
        time_delta_ms: 1000,
        byte_count: 125_000,
    };
    let sub_headers = [
        // Malformed, dropped without affecting the one after it.
        TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectResponse,
            data: vec![0x01],
        },
        // Not something the client sends on the tunnel.
        TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectRequest,
            data: vec![0x07, 0x00, 0x14, 0x00],
        },
        TunnelSubHeader {
            sub_header_type: SubHeaderType::AutoDetectResponse,
            // The sub-header supplies headerLength and headerTypeId itself.
            data: encode_vec(&results).expect("encode Bandwidth Measure Results")[2..].to_vec(),
        },
    ];

    let outputs = stage.process_tunnel_sub_headers(now(), &sub_headers);

    assert!(
        matches!(
            outputs.as_slice(),
            [ServerActiveStageOutput::AutoDetect(AutoDetectMeasurement::Bandwidth {
                bandwidth_kbps: Some(1000)
            })]
        ),
        "{outputs:?}"
    );
}
