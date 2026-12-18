use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::conctrl::{
    CapsAdvertisePdu, CapsConfirmPdu, ChannelMove, ChannelTransferList, ChannelTransferRequestPdu,
    ChannelTransferResponsePdu, ConnectionControlCaps, HOST_MIN_CLIENT_PDU_TYPE, MultitransportInitiatePdu,
    MultitransportResponsePdu, accepted_before_active, coded_ice_descriptor, pdu_type,
};
use ironrdp_rdpnano::side_stream::MAX_CHUNK_SIZE;
use ironrdp_rdpnano::signaling::{IceInfoPdu, SideTransportConfigPdu};
use rstest::rstest;

/// Security cookie of the MS-RDPEMT §4.1 example.
const COOKIE: [u8; 16] = [
    0xE2, 0xF0, 0xD1, 0x08, 0x56, 0x7F, 0xB4, 0x3A, 0xDC, 0xF4, 0xB3, 0xDC, 0x16, 0x92, 0x1E, 0x3A,
];

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Capabilities
#[test]
fn client_caps_advertise_matches_the_windows_app_bytes() {
    let bytes = [
        0x01, 0x00, 0x00, 0x00, // type 1, reserved
        0x43, 0x41, 0x50, 0x53, // CAPS
        0x01, 0x00, 0x00, 0x00, // version
        0x10, 0x00, 0x00, 0x00, // length
        0x2B, 0x00, 0x01, 0x00, // maxPduType 43, 1
    ];
    assert_eq!(encode_vec(&CapsAdvertisePdu::client()).unwrap(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Capabilities
#[rstest]
#[case::below_the_client(0x1E, 30)]
#[case::above_the_client(0x32, 43)]
fn caps_confirm_negotiates_the_lower_version(#[case] server_max: u8, #[case] negotiated: u16) {
    let bytes = [
        0x02, 0x00, 0x00, 0x00, // type 2, reserved
        0x43, 0x41, 0x50, 0x53, // CAPS
        0x01, 0x00, 0x00, 0x00, // version
        0x10, 0x00, 0x00, 0x00, // length
        server_max, 0x00, 0x07, 0x00, // maxPduType, at14
    ];
    let confirm = decode::<CapsConfirmPdu>(&bytes).unwrap();
    assert_eq!(
        confirm.caps,
        ConnectionControlCaps {
            max_pdu_type: u16::from(server_max),
            at14: 7,
        }
    );
    assert_eq!(confirm.negotiated_version(), negotiated);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Capabilities
#[rstest]
#[case::wrong_magic([0x43, 0x41, 0x50, 0x54], 1, 16)]
#[case::wrong_version([0x43, 0x41, 0x50, 0x53], 2, 16)]
#[case::longer_set([0x43, 0x41, 0x50, 0x53], 1, 20)]
fn caps_confirm_rejects_sets_the_client_does_not_take(#[case] magic: [u8; 4], #[case] version: u8, #[case] length: u8) {
    let mut bytes = vec![0x02, 0x00, 0x00, 0x00];
    bytes.extend_from_slice(&magic);
    bytes.extend_from_slice(&[version, 0, 0, 0, length, 0, 0, 0, 0x2B, 0x00, 0x01, 0x00]);
    bytes.resize(4 + usize::from(length), 0);
    assert!(decode::<CapsConfirmPdu>(&bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Capabilities
#[rstest]
#[case::caps_confirm(2, true)]
#[case::type_38(38, true)]
#[case::type_40(40, true)]
#[case::ice_info(21, false)]
#[case::channel_transfer(29, false)]
fn only_three_types_pass_before_the_channel_is_active(#[case] pdu: u16, #[case] accepted: bool) {
    assert_eq!(accepted_before_active(pdu), accepted);
}

/// A type 23 PDU with `reserved` and the bytes after the cookie.
fn multitransport_initiate(reserved: u16, trailing: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x17, 0x00, 0x00, 0x00]; // type 23, reserved
    bytes.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // requestId
    bytes.extend_from_slice(&[0x01, 0x00]); // requestedProtocol: UDPFECR
    bytes.extend_from_slice(&reserved.to_le_bytes());
    bytes.extend_from_slice(&COOKIE);
    bytes.extend_from_slice(trailing);
    bytes
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Initiate Multitransport Request data
#[test]
fn multitransport_initiate_over_conctrl_carries_the_request_body() {
    let pdu = decode::<MultitransportInitiatePdu>(&multitransport_initiate(0, &[])).unwrap();
    assert_eq!(pdu.request.request_id, 1);
    assert_eq!(pdu.request.requested_protocol, 1);
    assert_eq!(pdu.request.security_cookie, COOKIE);
    assert!(pdu.request.trailing.is_empty());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Initiate Multitransport Request data
#[test]
fn port_range_is_read_big_endian_from_the_last_four_bytes() {
    let pdu =
        decode::<MultitransportInitiatePdu>(&multitransport_initiate(0x3, &[0xAA, 0xC3, 0x50, 0xC3, 0x5A])).unwrap();
    assert_eq!(pdu.request.ice_port_range(), Some((50000, 50010)));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Initiate Multitransport Request data
#[rstest]
#[case::only_four_trailing_bytes(0x3, &[0xC3, 0x50, 0xC3, 0x5A])]
#[case::without_trailing_data_bit(0x2, &[0xAA, 0xC3, 0x50, 0xC3, 0x5A])]
#[case::without_port_range_bit(0x1, &[0xAA, 0xC3, 0x50, 0xC3, 0x5A])]
fn port_range_is_ignored_when_the_client_skips_it(#[case] reserved: u16, #[case] trailing: &[u8]) {
    let pdu = decode::<MultitransportInitiatePdu>(&multitransport_initiate(reserved, trailing)).unwrap();
    assert_eq!(pdu.request.ice_port_range(), None);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel transfer
#[test]
fn channel_transfer_request_lists_channels_per_tunnel() {
    let bytes = [
        0x1D, 0x00, 0x00, 0x00, // type 29, reserved
        0x99, 0x00, // not read by the client
        0x02, 0x00, // count
        0x01, 0x00, 0x02, 0x00, // tunnel 1, two channels
        0x05, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, // channels 5 and 7
        0x03, 0x00, 0x01, 0x00, // tunnel 3, one channel
        0x09, 0x00, 0x00, 0x00, // channel 9
    ];
    let request = decode::<ChannelTransferRequestPdu>(&bytes).unwrap();
    assert_eq!(
        request,
        ChannelTransferRequestPdu {
            at4: 0x99,
            lists: vec![
                ChannelTransferList {
                    tunnel_type: 1,
                    channel_ids: vec![5, 7],
                },
                ChannelTransferList {
                    tunnel_type: 3,
                    channel_ids: vec![9],
                },
            ],
        }
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel transfer
#[test]
fn channel_transfer_response_echoes_each_tunnel_type() {
    let request = ChannelTransferRequestPdu {
        at4: 0,
        lists: vec![
            ChannelTransferList {
                tunnel_type: 1,
                channel_ids: vec![5, 7],
            },
            ChannelTransferList {
                tunnel_type: 3,
                channel_ids: vec![9],
            },
        ],
    };
    let bytes = [
        0x1E, 0x00, 0x00, 0x00, // type 30, reserved
        0x00, 0x00, // reserved
        0x02, 0x00, // count
        0x01, 0x00, 0x03, 0x00, // tunnel types
    ];
    assert_eq!(encode_vec(&request.response()).unwrap(), bytes);
    assert_eq!(
        decode::<ChannelTransferResponsePdu>(&bytes).unwrap(),
        request.response()
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Channel transfer
#[test]
fn channel_transfer_request_shorter_than_sixteen_bytes_is_rejected() {
    // One list with no channel is complete but 12 bytes long.
    let bytes = [0x1D, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00];
    assert!(decode::<ChannelTransferRequestPdu>(&bytes).is_err());
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection control channel
#[test]
fn pdu_type_reads_the_first_two_bytes() {
    assert_eq!(pdu_type(&[0x15, 0x00, 0x00, 0x00]), Some(21));
    assert_eq!(pdu_type(&[0x15]), None);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller host
#[test]
fn side_transport_packets_carry_at_most_1232_stream_bytes() {
    assert_eq!(MAX_CHUNK_SIZE, 1232);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Connection control on the host
#[rstest]
#[case::by_default(false, 0x18, 24)]
#[case::with_the_connect_sequence(true, 0x23, 35)]
fn host_confirms_its_own_maximum(#[case] connect_sequence: bool, #[case] host_max: u8, #[case] negotiated: u16) {
    let bytes = [
        0x02, 0x00, 0x00, 0x00, // type 2, reserved
        0x43, 0x41, 0x50, 0x53, // CAPS
        0x01, 0x00, 0x00, 0x00, // version
        0x10, 0x00, 0x00, 0x00, // length
        host_max, 0x00, 0x00, 0x00, // maxPduType, 0
    ];
    let confirm = CapsConfirmPdu::host(connect_sequence);
    assert_eq!(encode_vec(&confirm).unwrap(), bytes);
    assert_eq!(
        decode::<CapsConfirmPdu>(&bytes).unwrap().negotiated_version(),
        negotiated
    );
    assert!(ConnectionControlCaps::client().max_pdu_type >= HOST_MIN_CLIENT_PDU_TYPE);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Moving channels
#[rstest]
#[case::without_capabilities(None, ChannelMove::SoftSync)]
#[case::default_host(Some(24), ChannelMove::SoftSync)]
#[case::below_type_29(Some(28), ChannelMove::SoftSync)]
#[case::from_type_29(Some(29), ChannelMove::ConnectionControl)]
#[case::connect_sequence_host(Some(35), ChannelMove::ConnectionControl)]
fn host_moves_channels_with_conctrl_only_from_version_29(#[case] version: Option<u16>, #[case] method: ChannelMove) {
    assert_eq!(ChannelMove::for_negotiated_version(version), method);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Moving channels
#[test]
fn host_channel_transfer_request_moves_channels_to_tunnel_1() {
    let bytes = [
        0x1D, 0x00, 0x00, 0x00, // type 29, reserved
        0x01, 0x00, // at4: 1
        0x01, 0x00, // count
        0x01, 0x00, 0x02, 0x00, // tunnelType 1, channelCount 2
        0x07, 0x00, 0x00, 0x00, // channel 7
        0x09, 0x00, 0x00, 0x00, // channel 9
    ];
    let request = ChannelTransferRequestPdu::host(vec![7, 9]);
    assert_eq!(encode_vec(&request).unwrap(), bytes);
    assert_eq!(
        encode_vec(&request.response()).unwrap(),
        [0x1E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00]
    );
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Moving channels
#[test]
fn host_channel_transfer_request_without_channels_is_too_short_for_the_client() {
    let bytes = encode_vec(&ChannelTransferRequestPdu::host(Vec::new())).unwrap();
    assert_eq!(bytes.len(), 12);
    assert!(decode::<ChannelTransferRequestPdu>(&bytes).is_err());
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[test]
fn host_request_without_conctrl_appends_its_descriptor() {
    let mut descriptor = vec![0xAA, 0xBB];
    descriptor.extend_from_slice(b"{\"Version\":\"1\"}");
    let pdu = decode::<MultitransportInitiatePdu>(&multitransport_initiate(0x0001, &descriptor)).unwrap();
    assert_eq!(pdu.request.coded_ice_descriptor(), Some(descriptor.as_slice()));
    assert_eq!(
        pdu.request.ice_session_description(),
        Some(b"{\"Version\":\"1\"}".as_slice())
    );
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[test]
fn host_request_with_port_range_puts_it_after_the_descriptor() {
    let mut trailing = vec![0x00, 0x00, b'{', b'}'];
    trailing.extend_from_slice(&[0x95, 0x9C, 0x03, 0xE8]); // 38300 and 1000, big-endian
    let pdu = decode::<MultitransportInitiatePdu>(&multitransport_initiate(0x0003, &trailing)).unwrap();
    assert_eq!(pdu.request.ice_session_description(), Some(b"{}".as_slice()));
    assert_eq!(pdu.request.ice_port_range(), Some((38300, 1000)));
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[rstest]
#[case::no_trailing_bit(0x0000, &[0x00, 0x00, b'{', b'}'])]
#[case::nothing_appended(0x0001, &[])]
#[case::only_the_prefix(0x0001, &[0x00, 0x00])]
fn request_without_a_host_description(#[case] reserved: u16, #[case] trailing: &[u8]) {
    let pdu = decode::<MultitransportInitiatePdu>(&multitransport_initiate(reserved, trailing)).unwrap();
    assert_eq!(pdu.request.ice_session_description(), None);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[test]
fn host_port_range_pdu_matches_the_session_host_bytes() {
    let bytes = [
        0x16, 0x00, 0x00, 0x00, // type 22, 0
        0x00, 0x00, 0x00, 0x00, // u32 0
        0x01, 0x00, 0x01, 0x00, // version 1, count 1
        0x9C, 0x95, 0xE8, 0x03, // ICEClientPortBase 38300, ICEClientPortRange 1000
    ];
    let pdu = decode::<SideTransportConfigPdu>(&bytes).unwrap();
    assert_eq!(pdu.entries, [38300 | (1000 << 16)]);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Multitransport on the host
#[test]
fn host_ice_info_pdu_drops_the_descriptor_prefix() {
    let bytes = [
        0x15, 0x00, 0x00, 0x00, // type 21, 0
        0x00, 0x00, 0x00, 0x00, // sidebandType 0
        0x01, 0x00, 0x02, 0x00, // version 1, length 2
        b'{', b'}',
    ];
    let pdu = decode::<IceInfoPdu>(&bytes).unwrap();
    assert_eq!(pdu.sideband_type.0, 0);
    assert_eq!(pdu.data, b"{}");
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §ICE descriptions on the host
#[test]
fn descriptor_response_carries_two_zero_bytes_then_the_json() {
    let response = MultitransportResponsePdu {
        request_id: 5,
        hr_response: MultitransportResponsePdu::ICE_DESCRIPTOR,
        data: coded_ice_descriptor(b"{}"),
    };
    let bytes = [
        0x18, 0x00, 0x00, 0x00, // type 24, 0
        0x05, 0x00, 0x00, 0x00, // requestId
        0x01, 0x00, 0x00, 0x00, // hrResponse 1
        0x00, 0x00, b'{', b'}',
    ];
    assert_eq!(encode_vec(&response).unwrap(), bytes);
    assert_eq!(decode::<MultitransportResponsePdu>(&bytes).unwrap(), response);
}

// oracle: reference rdpserverbase.dll 10.0.26100.9549 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Response and tunnel
#[test]
fn response_shorter_than_twelve_bytes_is_rejected() {
    assert!(
        decode::<MultitransportResponsePdu>(&[0x18, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
            .is_err()
    );
}
