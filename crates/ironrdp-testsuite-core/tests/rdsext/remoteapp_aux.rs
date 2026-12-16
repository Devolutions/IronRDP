use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdsext::remoteapp_aux::{
    RemoteAppAuxClient, RemoteAppAuxHandler, RemoteAppAuxPdu, SUPER_WET_INK_PARAMETERS_SIZE,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, encoded};

struct RecordingHandler(Arc<Mutex<Vec<bool>>>);

impl RemoteAppAuxHandler for RecordingHandler {
    fn set_mmcss(&mut self, enabled: bool) {
        self.0.lock().unwrap().push(enabled);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InkEvent {
    Created(u64, [u8; SUPER_WET_INK_PARAMETERS_SIZE]),
    Destroyed(u64),
}

struct InkHandler(Arc<Mutex<Vec<InkEvent>>>);

impl RemoteAppAuxHandler for InkHandler {
    fn set_mmcss(&mut self, _enabled: bool) {}

    fn super_wet_ink_created(&mut self, window: u64, parameters: &[u8; SUPER_WET_INK_PARAMETERS_SIZE]) {
        self.0.lock().unwrap().push(InkEvent::Created(window, *parameters));
    }

    fn super_wet_ink_destroyed(&mut self, window: u64) {
        self.0.lock().unwrap().push(InkEvent::Destroyed(window));
    }
}

fn client() -> (RemoteAppAuxClient, Arc<Mutex<Vec<bool>>>) {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let client = RemoteAppAuxClient::new(Box::new(RecordingHandler(Arc::clone(&changes))));
    (client, changes)
}

fn enable_mmcss(enable: u8) -> [u8; 12] {
    [
        0x06, 0x00, 0x00, 0x00, // ENABLE_MMCSS
        0x0C, 0x00, 0x00, 0x00, // pduLength
        enable, 0x00, 0x00, 0x00, // enable
    ]
}

// oracle: reference mstscax.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection
#[test]
fn opening_the_channel_sends_version_1_caps() {
    let (mut client, _) = client();

    let messages = encoded(&client.start(CHANNEL_ID).expect("start channel"));

    assert_eq!(
        messages,
        [vec![
            0x01, 0x00, 0x00, 0x00, // CAPS
            0x0A, 0x00, 0x00, 0x00, // pduLength
            0x01, 0x00, // version
        ]]
    );
}

// oracle: reference mstscax.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, Client behavior
#[rstest]
#[case::one_enables(0x01, true)]
#[case::zero_disables(0x00, false)]
#[case::other_values_disable(0x02, false)]
fn enable_mmcss_reaches_the_handler(#[case] enable: u8, #[case] enabled: bool) {
    let (mut client, changes) = client();
    client.start(CHANNEL_ID).expect("start channel");

    let replies = client.process(CHANNEL_ID, &enable_mmcss(enable)).expect("process PDU");

    assert!(replies.is_empty());
    assert_eq!(*changes.lock().unwrap(), [enabled]);
}

// oracle: reference mstscax.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, PDUs (types 3 and 4)
#[test]
fn super_wet_ink_pdus_reach_the_handler() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = RemoteAppAuxClient::new(Box::new(InkHandler(Arc::clone(&events))));
    client.start(CHANNEL_ID).expect("start channel");
    let mut create = vec![
        0x03, 0x00, 0x00, 0x00, // CREATE_SUPER_WET_INK
        0x48, 0x00, 0x00, 0x00, // pduLength
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // window
    ];
    create.extend(1..=56u8); // parameters
    let destroy = [
        0x04, 0x00, 0x00, 0x00, // DESTROY_SUPER_WET_INK
        0x10, 0x00, 0x00, 0x00, // pduLength
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // window
    ];

    assert!(client.process(CHANNEL_ID, &create).expect("process create").is_empty());
    assert!(
        client
            .process(CHANNEL_ID, &destroy)
            .expect("process destroy")
            .is_empty()
    );

    let parameters: [u8; SUPER_WET_INK_PARAMETERS_SIZE] = core::array::from_fn(|i| u8::try_from(i + 1).unwrap());
    assert_eq!(
        *events.lock().unwrap(),
        [InkEvent::Created(7, parameters), InkEvent::Destroyed(7)]
    );
}

// oracle: reference mstscax.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, Client behavior
#[test]
fn closing_after_an_enable_restores_the_priority() {
    let (mut client, changes) = client();
    client.start(CHANNEL_ID).expect("start channel");
    client.process(CHANNEL_ID, &enable_mmcss(1)).expect("process PDU");

    client.close(CHANNEL_ID);

    assert_eq!(*changes.lock().unwrap(), [true, false]);
}

// oracle: reference mstscax.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, Client behavior
#[test]
fn closing_after_a_disable_reports_nothing() {
    let (mut client, changes) = client();
    client.start(CHANNEL_ID).expect("start channel");
    client.process(CHANNEL_ID, &enable_mmcss(1)).expect("process PDU");
    client.process(CHANNEL_ID, &enable_mmcss(0)).expect("process PDU");

    client.close(CHANNEL_ID);

    assert_eq!(*changes.lock().unwrap(), [true, false]);
}

// oracle: reference rdsdwmdr.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, PDUs
#[rstest]
#[case::error(
    vec![0x02, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x16, 0x20, 0x26, 0xC0],
    RemoteAppAuxPdu::Error { error_code: 0xC026_2016 },
)]
#[case::destroy_super_wet_ink(
    vec![0x04, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
    RemoteAppAuxPdu::DestroySuperWetInk { window: 0x1122_3344_5566_7788 },
)]
#[case::composition_window_dpi(
    vec![
        0x05, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, // COMPOSITION_WINDOW_DPI, pduLength
        0x02, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // window
        0x90, 0x00, 0x00, 0x00, // dpi 144
    ],
    RemoteAppAuxPdu::CompositionWindowDpi { window: 0x0102, dpi: 144 },
)]
fn server_pdu_decodes_from_its_layout(#[case] bytes: Vec<u8>, #[case] expected: RemoteAppAuxPdu) {
    assert_eq!(
        ironrdp_core::decode::<RemoteAppAuxPdu>(&bytes).expect("decode PDU"),
        expected
    );
}

// oracle: reference rdsdwmdr.dll as recorded in crates/ironrdp-rdsext/PROTOCOL.md §RemoteApp auxiliary redirection, PDUs
#[test]
fn create_super_wet_ink_keeps_its_parameters_after_the_window() {
    let mut bytes = vec![
        0x03, 0x00, 0x00, 0x00, // CREATE_SUPER_WET_INK
        0x48, 0x00, 0x00, 0x00, // pduLength 72
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // window
    ];
    bytes.extend(1..=56u8);

    let pdu = ironrdp_core::decode::<RemoteAppAuxPdu>(&bytes).expect("decode PDU");

    let mut parameters = [0; SUPER_WET_INK_PARAMETERS_SIZE];
    parameters.iter_mut().zip(1u8..).for_each(|(byte, value)| *byte = value);
    assert_eq!(pdu, RemoteAppAuxPdu::CreateSuperWetInk { window: 1, parameters });
}

// oracle: mutant acting on a PDU the Windows client rejects (this client ignores what Windows drops the connection for)
#[rstest]
#[case::shorter_than_enable(vec![0x06, 0x00, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x01, 0x00])]
#[case::length_past_buffer(vec![0x06, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00])]
#[case::unknown_type(vec![0x09, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00])]
fn rejected_pdu_changes_nothing(#[case] pdu: Vec<u8>) {
    let (mut client, changes) = client();
    client.start(CHANNEL_ID).expect("start channel");

    let replies = client.process(CHANNEL_ID, &pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert!(changes.lock().unwrap().is_empty());
}

fn any_pdu() -> impl Strategy<Value = RemoteAppAuxPdu> {
    prop_oneof![
        any::<u16>().prop_map(|version| RemoteAppAuxPdu::Caps { version }),
        any::<u32>().prop_map(|error_code| RemoteAppAuxPdu::Error { error_code }),
        (
            any::<u64>(),
            proptest::collection::vec(any::<u8>(), SUPER_WET_INK_PARAMETERS_SIZE)
        )
            .prop_map(|(window, parameters)| RemoteAppAuxPdu::CreateSuperWetInk {
                window,
                parameters: parameters.try_into().expect("generated parameter size"),
            }),
        any::<u64>().prop_map(|window| RemoteAppAuxPdu::DestroySuperWetInk { window }),
        (any::<u64>(), any::<u32>()).prop_map(|(window, dpi)| RemoteAppAuxPdu::CompositionWindowDpi { window, dpi }),
        any::<u32>().prop_map(|enable| RemoteAppAuxPdu::EnableMmcss { enable }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn pdu_round_trips_through_encode_and_decode(pdu in any_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<RemoteAppAuxPdu>(&bytes).expect("decode PDU"), pdu);
    }
}
