use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpaudio::AudioEndpoint;
use ironrdp_rdpaudio::input::{AudioInputDataClient, CaptureEndpoint, SetCaptureDevicePdu};
use ironrdp_rdpeai::client::{AudioPacketSink, RdpeaiCaptureHandler};
use ironrdp_rdpsnd::pdu::AudioFormat;
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, encoded, listed_redirection, microphone};

struct FakeCapture {
    selected: Arc<Mutex<Vec<String>>>,
}

impl RdpeaiCaptureHandler for FakeCapture {
    fn supported_formats(&self) -> &[AudioFormat] {
        &[]
    }

    fn open(
        &mut self,
        _capture_format: &AudioFormat,
        _encode_format: &AudioFormat,
        _packet_size: usize,
        _sink: AudioPacketSink,
    ) -> i32 {
        0
    }

    fn set_format(&mut self, _encode_format: &AudioFormat, _packet_size: usize) -> bool {
        true
    }

    fn close(&mut self) {}
}

impl CaptureEndpoint for FakeCapture {
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint) {
        self.selected.lock().unwrap().push(endpoint.endpoint_id.clone());
    }
}

fn started_client() -> (AudioInputDataClient, Arc<Mutex<Vec<String>>>) {
    let selected = Arc::new(Mutex::new(Vec::new()));
    let capture = FakeCapture {
        selected: Arc::clone(&selected),
    };
    let mut client = listed_redirection().input_data_channel(Box::new(capture), Box::new(|_, _| Ok(())));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, selected)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set capture device
#[test]
fn set_capture_device_selects_the_listed_endpoint() {
    let (mut client, selected) = started_client();
    let pdu = [
        0x08, // MessageId: set capture device
        0x03, 0x00, 0x00, 0x00, // deviceId 3: microphone
    ];

    let replies = client.process(CHANNEL_ID, &pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert_eq!(*selected.lock().unwrap(), [microphone().endpoint_id]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set capture device
#[rstest]
#[case::playback_device_id(&[0x08, 0x01, 0x00, 0x00, 0x00])]
#[case::unknown_device_id(&[0x08, 0x09, 0x00, 0x00, 0x00])]
#[case::truncated(&[0x08, 0x03, 0x00, 0x00])]
#[case::empty(&[])]
fn set_capture_device_that_does_not_resolve_is_ignored(#[case] pdu: &[u8]) {
    let (mut client, selected) = started_client();

    let replies = client.process(CHANNEL_ID, pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert!(selected.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEAI §3.2.5.1.2, the client answers the server's Version PDU with its own
#[test]
fn audio_input_messages_reach_the_rdpeai_client() {
    let (mut client, selected) = started_client();
    let version = [
        0x01, // MessageId: MSG_SNDIN_VERSION
        0x01, 0x00, 0x00, 0x00, // Version 1
    ];

    let replies = encoded(&client.process(CHANNEL_ID, &version).expect("process PDU"));

    assert_eq!(replies, [version.to_vec()]);
    assert!(selected.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEAI §3.2.5.3.2, each format change confirmation precedes the first packet in the new format, so
// replies go to the uplink that carries the capture data
#[test]
fn ordered_replies_go_through_the_capture_uplink() {
    let uplink = Arc::new(Mutex::new(Vec::new()));
    let queued = Arc::clone(&uplink);
    let capture = FakeCapture {
        selected: Arc::new(Mutex::new(Vec::new())),
    };
    let mut client = listed_redirection()
        .input_data_channel(
            Box::new(capture),
            Box::new(move |channel_id, messages| {
                let messages = messages
                    .iter()
                    .map(|message| message.encode_unframed_pdu().expect("encode uplink message"))
                    .collect::<Vec<_>>();
                queued.lock().unwrap().push((channel_id, messages));
                Ok(())
            }),
        )
        .with_ordered_replies();
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    let version = [
        0x01, // MessageId: MSG_SNDIN_VERSION
        0x01, 0x00, 0x00, 0x00, // Version 1
    ];

    let replies = client.process(CHANNEL_ID, &version).expect("process PDU");

    assert!(replies.is_empty());
    // The uplink carries DRDYNVC Data PDUs: Cmd 3 with a one-byte channel ID, the channel ID, then the reply.
    let mut data_pdu = vec![0x30, u8::try_from(CHANNEL_ID).expect("one-byte channel ID")];
    data_pdu.extend_from_slice(&version);
    assert_eq!(*uplink.lock().unwrap(), [(CHANNEL_ID, vec![data_pdu])]);
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn set_capture_device_round_trips_through_encode_and_decode(device_id in any::<u32>()) {
        let pdu = SetCaptureDevicePdu { device_id };
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<SetCaptureDevicePdu>(&bytes).expect("decode PDU"), pdu);
    }
}
