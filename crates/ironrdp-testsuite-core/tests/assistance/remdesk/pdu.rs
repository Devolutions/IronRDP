use ironrdp_assistance::remdesk::pdu::{CtlPdu, OtherChannelPacket, VersionInfo};
use ironrdp_assistance::remdesk::{RaErrorCode, RemdeskPdu};
use ironrdp_core::{decode, encode_vec};
use proptest::prelude::*;
use rstest::rstest;

/// `REMOTEDESKTOP_CHANNELBUFHEADER` and `ChannelName` of an `RC_CTL` packet whose data is `data_len` bytes.
fn rc_ctl_header(data_len: u8) -> Vec<u8> {
    let mut header = vec![
        0x0E, 0x00, 0x00, 0x00, // ChannelNameLen: 14 bytes
        data_len, 0x00, 0x00, 0x00, // DataLen
    ];
    // ChannelName: "RC_CTL" and its null terminator, in UTF-16LE
    header.extend_from_slice(&[
        0x52, 0x00, 0x43, 0x00, 0x5F, 0x00, 0x43, 0x00, 0x54, 0x00, 0x4C, 0x00, 0x00, 0x00,
    ]);
    header
}

fn with_header(data: &[u8]) -> Vec<u8> {
    let mut bytes = rc_ctl_header(u8::try_from(data.len()).unwrap());
    bytes.extend_from_slice(data);
    bytes
}

// oracle: spec MS-RA §2.2.1.1, §2.2.1.2, §2.2.1.8; FreeRDP REMDESK_CHANNEL_CTL_SIZE (22) + DataLength (12)
#[test]
fn version_info_has_specified_wire_layout() {
    let bytes = with_header(&[
        0x06, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_VERSIONINFO
        0x01, 0x00, 0x00, 0x00, // versionMajor
        0x02, 0x00, 0x00, 0x00, // versionMinor
    ]);
    assert_eq!(bytes.len(), 34);

    let pdu = RemdeskPdu::Ctl(CtlPdu::VersionInfo(VersionInfo::SUPPORTED));
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
    assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
}

// oracle: spec MS-RA §2.2.1.7
#[test]
fn server_announce_has_specified_wire_layout() {
    let bytes = with_header(&[
        0x04, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_SERVER_ANNOUNCE
    ]);

    let pdu = RemdeskPdu::Ctl(CtlPdu::ServerAnnounce);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
    assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
}

// oracle: spec MS-RA §2.2.1.10, §2.2.6
#[test]
fn result_has_specified_wire_layout() {
    let bytes = with_header(&[
        0x02, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_RESULT
        0x29, 0x00, 0x00, 0x00, // result: SAFERROR_HELPEESAIDNO (41)
    ]);

    let pdu = RemdeskPdu::Ctl(CtlPdu::Result(RaErrorCode::HELPEE_SAID_NO));
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
    assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
}

// oracle: spec MS-RA §2.2.1.4 (both strings null-terminated)
#[test]
fn authenticate_has_specified_wire_layout() {
    let bytes = with_header(&[
        0x03, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_AUTHENTICATE
        0x41, 0x00, 0x2C, 0x00, 0x00, 0x00, // raConnectionString: "A," and its terminator
        0x39, 0x00, 0x3B, 0x00, 0x4E, 0x00, 0x00, 0x00, // expertBlob: "9;N" and its terminator
    ]);

    let pdu = RemdeskPdu::Ctl(CtlPdu::Authenticate {
        ra_connection_string: "A,".to_owned(),
        expert_blob: "9;N".to_owned(),
    });
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
    assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
}

// oracle: FreeRDP remdesk_send_ctl_verify_password_pdu (no terminator) and remdesk_send_ctl_expert_on_vista_pdu (raw bytes)
#[test]
fn version_2_messages_match_freerdp_framing() {
    let verify_password = with_header(&[
        0x08, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_VERIFY_PASSWORD
        0x39, 0x00, 0x3B, 0x00, // expertBlob: "9;", no terminator
    ]);
    let pdu = RemdeskPdu::Ctl(CtlPdu::VerifyPassword {
        expert_blob: "9;".to_owned(),
    });
    assert_eq!(encode_vec(&pdu).unwrap(), verify_password);
    assert_eq!(decode::<RemdeskPdu>(&verify_password).unwrap(), pdu);

    let expert_on_vista = with_header(&[
        0x09, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_EXPERT_ON_VISTA
        0xDE, 0xAD, 0xBE, // Encrypted Password, as raw bytes
    ]);
    let pdu = RemdeskPdu::Ctl(CtlPdu::ExpertOnVista {
        encrypted_password: vec![0xDE, 0xAD, 0xBE],
    });
    assert_eq!(encode_vec(&pdu).unwrap(), expert_on_vista);
    assert_eq!(decode::<RemdeskPdu>(&expert_on_vista).unwrap(), pdu);
}

// oracle: spec MS-RA §2.2.1.11 (a received terminator is not part of the blob)
#[test]
fn verify_password_drops_a_received_terminator() {
    let bytes = with_header(&[
        0x08, 0x00, 0x00, 0x00, // msgType: REMOTEDESKTOP_CTL_VERIFY_PASSWORD
        0x39, 0x00, 0x00, 0x00, // expertBlob: "9" and a terminator
    ]);
    assert_eq!(
        decode::<RemdeskPdu>(&bytes).unwrap(),
        RemdeskPdu::Ctl(CtlPdu::VerifyPassword {
            expert_blob: "9".to_owned()
        })
    );
}

// oracle: spec MS-RA §2.1, §2.2.1.2 (chat channel "70")
#[test]
fn packet_for_another_channel_is_kept_undecoded() {
    let bytes = [
        0x06, 0x00, 0x00, 0x00, // ChannelNameLen: 6 bytes
        0x02, 0x00, 0x00, 0x00, // DataLen: 2 bytes
        0x37, 0x00, 0x30, 0x00, 0x00, 0x00, // ChannelName: "70" and its terminator
        0x68, 0x69, // data
    ];

    let pdu = RemdeskPdu::Other(OtherChannelPacket {
        channel_name: "70".to_owned(),
        data: b"hi".to_vec(),
    });
    assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
    assert_eq!(encode_vec(&pdu).unwrap(), bytes);
}

// oracle: spec MS-RA §2.2.1.2 (64-byte maximum), FreeRDP remdesk_read_channel_header (even length), §2.2.1.3 (msgType values)
#[rstest]
#[case::truncated_header(vec![0x0E, 0x00, 0x00, 0x00, 0x04, 0x00])]
#[case::channel_name_too_long({
    let mut bytes = vec![0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    bytes.extend_from_slice(&[0x41; 66]);
    bytes
})]
#[case::odd_channel_name_length(vec![0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x00, 0x00])]
#[case::data_past_the_end({
    let mut bytes = rc_ctl_header(8);
    bytes.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
    bytes
})]
#[case::ctl_without_message_type(rc_ctl_header(0))]
#[case::unknown_message_type(with_header(&[0x0D, 0x00, 0x00, 0x00]))]
#[case::result_without_code(with_header(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x00]))]
#[case::version_info_too_short(with_header(&[0x06, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]))]
#[case::authenticate_without_terminator(with_header(&[0x03, 0x00, 0x00, 0x00, 0x41, 0x00, 0x42, 0x00]))]
#[case::odd_string_length(with_header(&[0x08, 0x00, 0x00, 0x00, 0x41, 0x00, 0x42]))]
#[case::unpaired_surrogate(with_header(&[0x08, 0x00, 0x00, 0x00, 0x00, 0xD8, 0x41, 0x00]))]
fn malformed_packet_is_rejected(#[case] bytes: Vec<u8>) {
    assert!(decode::<RemdeskPdu>(&bytes).is_err());
}

#[test]
fn unencodable_packets_are_refused() {
    let long_name = RemdeskPdu::Other(OtherChannelPacket {
        channel_name: "A".repeat(32),
        data: Vec::new(),
    });
    assert!(encode_vec(&long_name).is_err());

    let embedded_null = RemdeskPdu::Ctl(CtlPdu::Authenticate {
        ra_connection_string: "a\0b".to_owned(),
        expert_blob: String::new(),
    });
    assert!(encode_vec(&embedded_null).is_err());
}

fn text() -> impl Strategy<Value = String> {
    "[^\u{0}]{0,40}"
}

fn bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..40)
}

fn ctl_pdu() -> impl Strategy<Value = CtlPdu> {
    prop_oneof![
        text().prop_map(|ra_connection_string| CtlPdu::RemoteControlDesktop { ra_connection_string }),
        any::<u32>().prop_map(|code| CtlPdu::Result(RaErrorCode(code))),
        (text(), text()).prop_map(|(ra_connection_string, expert_blob)| CtlPdu::Authenticate {
            ra_connection_string,
            expert_blob
        }),
        Just(CtlPdu::ServerAnnounce),
        Just(CtlPdu::Disconnect),
        (any::<u32>(), any::<u32>()).prop_map(|(major, minor)| CtlPdu::VersionInfo(VersionInfo { major, minor })),
        Just(CtlPdu::IsConnected),
        text().prop_map(|expert_blob| CtlPdu::VerifyPassword { expert_blob }),
        bytes().prop_map(|encrypted_password| CtlPdu::ExpertOnVista { encrypted_password }),
        bytes().prop_map(|name| CtlPdu::NoviceName { name }),
        bytes().prop_map(|name| CtlPdu::ExpertName { name }),
        bytes().prop_map(|token| CtlPdu::Token { token }),
    ]
}

fn remdesk_pdu() -> impl Strategy<Value = RemdeskPdu> {
    prop_oneof![
        ctl_pdu().prop_map(RemdeskPdu::Ctl),
        ("[0-9A-Za-z._]{0,31}", bytes())
            .prop_filter("RC_CTL is decoded as a control message", |(name, _)| name != "RC_CTL")
            .prop_map(|(channel_name, data)| RemdeskPdu::Other(OtherChannelPacket { channel_name, data })),
    ]
}

proptest! {
    #[test]
    fn every_packet_round_trips(pdu in remdesk_pdu()) {
        let bytes = encode_vec(&pdu).unwrap();
        prop_assert_eq!(decode::<RemdeskPdu>(&bytes).unwrap(), pdu);
    }

    #[test]
    fn decoding_arbitrary_bytes_does_not_panic(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
        let _ = decode::<RemdeskPdu>(&bytes);
    }
}
