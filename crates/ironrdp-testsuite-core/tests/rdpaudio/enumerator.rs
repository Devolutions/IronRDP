use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpaudio::AudioDeviceType;
use ironrdp_rdpaudio::enumerator::{
    AudioDeviceEntry, Capabilities, ClientDeviceEnumeratorPdu, DeviceEnumeratorClient, MAX_NAME_CHARS,
    MAX_PERSISTENT_ID_CHARS, ServerDeviceEnumeratorPdu,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{
    CHANNEL_ID, SERVER_CAPS_BOTH, config, encoded, endpoint, headphones, redirection, redirection_with, speakers,
};

const SPEAKERS_ENTRY: [u8; 28] = [
    0x01, 0x00, 0x00, 0x00, // deviceId 1
    0x01, 0x00, 0x00, 0x00, // deviceType: playback
    0x01, 0x00, 0x00, 0x00, // isDefault
    b'S', 0x00, b'p', 0x00, b'k', 0x00, 0x00, 0x00, // name "Spk"
    b'{', 0x00, b'1', 0x00, b'}', 0x00, 0x00, 0x00, // persistentId "{1}"
];

const HEADPHONES_ENTRY: [u8; 26] = [
    0x02, 0x00, 0x00, 0x00, // deviceId 2
    0x01, 0x00, 0x00, 0x00, // deviceType: playback
    0x00, 0x00, 0x00, 0x00, // isDefault
    b'H', 0x00, b'P', 0x00, 0x00, 0x00, // name "HP"
    b'{', 0x00, b'2', 0x00, b'}', 0x00, 0x00, 0x00, // persistentId "{2}"
];

const MICROPHONE_ENTRY: [u8; 28] = [
    0x03, 0x00, 0x00, 0x00, // deviceId 3
    0x02, 0x00, 0x00, 0x00, // deviceType: capture
    0x01, 0x00, 0x00, 0x00, // isDefault
    b'M', 0x00, b'i', 0x00, b'c', 0x00, 0x00, 0x00, // name "Mic"
    b'{', 0x00, b'3', 0x00, b'}', 0x00, 0x00, 0x00, // persistentId "{3}"
];

fn client_caps(flags: u8) -> Vec<u8> {
    vec![
        0x01, // msgType: capabilities
        0x01, 0x00, 0x00, 0x00, // version 1
        flags, 0x00, 0x00, 0x00, // flags
        0x00, 0x00, 0x00, 0x00, // reserved
    ]
}

fn server_caps(flags: u8) -> [u8; 13] {
    [
        0x01, // msgType: capabilities
        0x01, 0x00, 0x00, 0x00, // version 1
        flags, 0x00, 0x00, 0x00, // flags
        0x00, 0x00, 0x00, 0x00, // reserved
    ]
}

fn device_list(count: u8, entries: &[&[u8]]) -> Vec<u8> {
    let mut pdu = vec![
        0x02, // msgType: device list
        count, 0x00, 0x00, 0x00, // deviceCount
    ];
    entries.iter().for_each(|entry| pdu.extend_from_slice(entry));
    pdu
}

fn set_default(device_type: u8, device_id: u8) -> [u8; 9] {
    [
        0x06, // msgType: set default device
        device_type,
        0x00,
        0x00,
        0x00, // deviceType
        device_id,
        0x00,
        0x00,
        0x00, // deviceId
    ]
}

fn started(client: &mut DeviceEnumeratorClient) {
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device enumerator channel
#[test]
fn server_capabilities_are_answered_with_capabilities_and_the_device_list() {
    let (redirection, _) = redirection(config(true, true, false));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);

    let replies = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));

    assert_eq!(
        replies,
        [
            client_caps(0x03),
            device_list(3, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY, &MICROPHONE_ENTRY])
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Capabilities
#[test]
fn a_direction_the_server_does_not_offer_is_not_listed() {
    let (redirection, _) = redirection(config(true, true, false));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);

    let replies = encoded(&client.process(CHANNEL_ID, &server_caps(0x01)).expect("process PDU"));

    assert_eq!(
        replies,
        [client_caps(0x01), device_list(2, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY])]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list, which numbers only the enabled directions
#[test]
fn a_direction_the_client_disables_is_neither_offered_nor_numbered() {
    let (redirection, log) = redirection(config(false, true, false));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);

    let replies = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));

    let microphone_as_first = [
        0x01, 0x00, 0x00, 0x00, // deviceId 1
        0x02, 0x00, 0x00, 0x00, // deviceType: capture
        0x01, 0x00, 0x00, 0x00, // isDefault
        b'M', 0x00, b'i', 0x00, b'c', 0x00, 0x00, 0x00, // name "Mic"
        b'{', 0x00, b'3', 0x00, b'}', 0x00, 0x00, 0x00, // persistentId "{3}"
    ];
    assert_eq!(replies, [client_caps(0x02), device_list(1, &[&microphone_as_first])]);
    assert_eq!(log.lock().unwrap().enumerated, [AudioDeviceType::Capture]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Capabilities, where a negotiated direction stays negotiated
#[test]
fn a_later_capabilities_exchange_adds_directions_without_removing_any() {
    let (redirection, _) = redirection(config(true, true, false));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);
    client.process(CHANNEL_ID, &server_caps(0x01)).expect("process PDU");

    let replies = encoded(&client.process(CHANNEL_ID, &server_caps(0x02)).expect("process PDU"));

    assert_eq!(
        replies,
        [
            client_caps(0x02),
            device_list(3, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY, &MICROPHONE_ENTRY])
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview, which enumerates once per session
#[test]
fn endpoints_are_enumerated_once_and_keep_their_ids_across_channel_instances() {
    let (redirection, log) = redirection(config(true, true, false));
    let mut first = redirection.device_enumerator_channel();
    started(&mut first);
    first.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU");
    first.close(CHANNEL_ID);
    let mut second = redirection.device_enumerator_channel();
    started(&mut second);

    let replies = encoded(&second.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));

    assert_eq!(
        replies[1],
        device_list(3, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY, &MICROPHONE_ENTRY])
    );
    assert_eq!(
        log.lock().unwrap().enumerated,
        [AudioDeviceType::Playback, AudioDeviceType::Capture]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list, which skips endpoints without a persistent ID
#[test]
fn an_endpoint_without_persistent_id_is_skipped_without_using_an_id() {
    let (redirection, _) = redirection_with(
        config(true, false, false),
        vec![endpoint("render-nameless", "X", "", false), speakers()],
        Vec::new(),
    );
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);

    let replies = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));

    assert_eq!(replies[1], device_list(1, &[&SPEAKERS_ENTRY]));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set default device
#[test]
fn server_default_device_is_ignored_without_sync() {
    let (redirection, log) = redirection(config(true, true, false));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);
    client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU");

    let replies = client.process(CHANNEL_ID, &set_default(0x01, 2)).expect("process PDU");

    assert!(replies.is_empty());
    assert!(log.lock().unwrap().defaults.is_empty());
    let relisted = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));
    assert_eq!(
        relisted[1],
        device_list(3, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY, &MICROPHONE_ENTRY])
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set default device
#[test]
fn server_default_device_moves_the_default_mark_and_reaches_the_provider() {
    let (redirection, log) = redirection(config(true, true, true));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);
    client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU");

    let replies = client.process(CHANNEL_ID, &set_default(0x01, 2)).expect("process PDU");

    assert!(replies.is_empty());
    assert_eq!(
        log.lock().unwrap().defaults,
        [(AudioDeviceType::Playback, headphones().endpoint_id)]
    );
    let mut speakers_not_default = SPEAKERS_ENTRY;
    speakers_not_default[8] = 0x00;
    let mut headphones_default = HEADPHONES_ENTRY;
    headphones_default[8] = 0x01;
    let relisted = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));
    assert_eq!(
        relisted[1],
        device_list(3, &[&speakers_not_default, &headphones_default, &MICROPHONE_ENTRY])
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set default device, which looks the ID up among endpoints of the given type
#[rstest]
#[case::unknown_id(set_default(0x01, 9))]
#[case::capture_id_as_playback(set_default(0x01, 3))]
#[case::unknown_device_type(set_default(0x03, 1))]
fn unresolvable_server_default_device_is_ignored(#[case] pdu: [u8; 9]) {
    let (redirection, log) = redirection(config(true, true, true));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);
    client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU");

    client.process(CHANNEL_ID, &pdu).expect("process PDU");

    assert!(log.lock().unwrap().defaults.is_empty());
    let relisted = encoded(&client.process(CHANNEL_ID, &SERVER_CAPS_BOTH).expect("process PDU"));
    assert_eq!(
        relisted[1],
        device_list(3, &[&SPEAKERS_ENTRY, &HEADPHONES_ENTRY, &MICROPHONE_ENTRY])
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device enumerator channel, which ignores short PDUs and unknown types
#[rstest]
#[case::empty(&[])]
#[case::short_capabilities(&SERVER_CAPS_BOTH[..12])]
#[case::short_set_default(&[0x06, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00])]
#[case::unknown_type(&[0x05, 0x00, 0x00, 0x00, 0x00])]
fn malformed_pdus_are_ignored(#[case] pdu: &[u8]) {
    let (redirection, log) = redirection(config(true, true, true));
    let mut client = redirection.device_enumerator_channel();
    started(&mut client);

    let replies = client.process(CHANNEL_ID, pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert!(log.lock().unwrap().enumerated.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list (a name of at most 259 code units)
#[test]
fn a_device_name_longer_than_windows_sends_is_not_encoded() {
    let pdu = ClientDeviceEnumeratorPdu::DeviceList(vec![AudioDeviceEntry {
        device_id: 1,
        device_type: AudioDeviceType::Playback,
        is_default: false,
        name: "n".repeat(MAX_NAME_CHARS + 1),
        persistent_id: "{1}".to_owned(),
    }]);

    assert!(encode_vec(&pdu).is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Device list (a persistent ID of at most 255 code units)
#[test]
fn a_persistent_id_longer_than_windows_sends_is_not_encoded() {
    let entry = |persistent_id_chars: usize| {
        ClientDeviceEnumeratorPdu::DeviceList(vec![AudioDeviceEntry {
            device_id: 1,
            device_type: AudioDeviceType::Playback,
            is_default: false,
            name: "Speakers".to_owned(),
            persistent_id: "p".repeat(persistent_id_chars),
        }])
    };

    assert!(encode_vec(&entry(MAX_PERSISTENT_ID_CHARS)).is_ok());
    assert!(encode_vec(&entry(MAX_PERSISTENT_ID_CHARS + 1)).is_err());
}

fn any_string(max_chars: usize) -> impl Strategy<Value = String> {
    proptest::collection::vec(any::<char>().prop_filter("no NUL", |c| *c != '\0'), 0..8)
        .prop_map(|chars| chars.into_iter().collect::<String>())
        .prop_filter("fits the field", move |s| s.encode_utf16().count() <= max_chars)
}

fn any_device_type() -> impl Strategy<Value = AudioDeviceType> {
    prop_oneof![Just(AudioDeviceType::Playback), Just(AudioDeviceType::Capture)]
}

fn any_capabilities() -> impl Strategy<Value = Capabilities> {
    (any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(version, flags, reserved)| Capabilities {
        version,
        flags,
        reserved,
    })
}

fn any_entry() -> impl Strategy<Value = AudioDeviceEntry> {
    (
        any::<u32>(),
        any_device_type(),
        any::<bool>(),
        any_string(MAX_NAME_CHARS),
        any_string(MAX_PERSISTENT_ID_CHARS),
    )
        .prop_map(
            |(device_id, device_type, is_default, name, persistent_id)| AudioDeviceEntry {
                device_id,
                device_type,
                is_default,
                name,
                persistent_id,
            },
        )
}

fn any_client_pdu() -> impl Strategy<Value = ClientDeviceEnumeratorPdu> {
    prop_oneof![
        any_capabilities().prop_map(ClientDeviceEnumeratorPdu::Capabilities),
        proptest::collection::vec(any_entry(), 0..4).prop_map(ClientDeviceEnumeratorPdu::DeviceList),
    ]
}

fn any_server_pdu() -> impl Strategy<Value = ServerDeviceEnumeratorPdu> {
    prop_oneof![
        any_capabilities().prop_map(ServerDeviceEnumeratorPdu::Capabilities),
        (any_device_type(), any::<u32>()).prop_map(|(device_type, device_id)| {
            ServerDeviceEnumeratorPdu::SetDefaultDevice { device_type, device_id }
        }),
    ]
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn client_pdu_round_trips_through_encode_and_decode(pdu in any_client_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<ClientDeviceEnumeratorPdu>(&bytes).expect("decode PDU"), pdu);
    }

    // oracle: property round-trip
    #[test]
    fn server_pdu_round_trips_through_encode_and_decode(pdu in any_server_pdu()) {
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<ServerDeviceEnumeratorPdu>(&bytes).expect("decode PDU"), pdu);
    }
}
