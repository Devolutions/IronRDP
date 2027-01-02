use core::cell::RefCell;
use core::future::{Ready, ready};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;

use hmac::{Hmac, Mac as _};
use ironrdp_acceptor::{
    Acceptor, AcceptorResult, ChannelConnectionSequence, ConnectionSetupHandler, FinalizationSequence,
    MultitransportSecurityRng, ReceivedCredentials, accept_begin, accept_credssp_with, accept_finalize,
    accept_finalize_with,
};
use ironrdp_async::bytes::BytesMut;
use ironrdp_async::{Framed, FramedRead, FramedWrite, NetworkClient, StreamWrapper};
use ironrdp_connector::credssp::{CredsspAuth, CredsspSequence};
use ironrdp_connector::sspi::credssp::{ClientMode, ClientState, CredSspClient, CredSspMode, NStatusCode, TsRequest};
use ironrdp_connector::sspi::generator::{GeneratorState, NetworkRequest};
use ironrdp_connector::sspi::ntlm::NtlmConfig;
use ironrdp_connector::sspi::{self, AuthIdentity, NegotiateConfig, Username};
use ironrdp_connector::{
    ConnectorError, ConnectorErrorExt as _, ConnectorErrorKind, ConnectorResult, DesktopSize, Sequence, Written,
    encode_x224_packet,
};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_dvc::DrdynvcServer;
use ironrdp_dvc::pdu::{CreateResponsePdu, CreationStatus, DrdynvcClientPdu};
use ironrdp_echo::server::EchoServer;
use ironrdp_pdu::gcc::{
    ClientCoreOptionalData, ClientEarlyCapabilityFlags, ClientMessageChannelData, ClientMonitorData,
    ClientMonitorExtendedData, ExtendedMonitorInfo, Monitor, MonitorFlags, MonitorOrientation,
    MultiTransportChannelData, MultiTransportFlags,
};
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags as FastPathKeyboardFlags};
use ironrdp_pdu::input::scan_code::KeyboardFlags as ScanCodeFlags;
use ironrdp_pdu::input::{InputEvent, InputEventPdu, ScanCodePdu};
use ironrdp_pdu::mcs::{self, ConnectInitial};
use ironrdp_pdu::nego::{self, SecurityProtocol};
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::capability_sets::{CapabilitySet, Rail, RailSupportLevel, WindowList, WindowSupportLevel};
use ironrdp_pdu::rdp::client_info::{
    ClientAutoReconnect, ClientInfo, ClientInfoFlags, CompressionType, Credentials, DynamicTimeZone,
    ExtendedClientOptionalInfo, PerformanceFlags,
};
use ironrdp_pdu::rdp::finalization_messages::{ControlAction, ControlPdu, SynchronizePdu};
use ironrdp_pdu::rdp::headers::{
    BasicSecurityHeader, BasicSecurityHeaderFlags, CompressionFlags, ShareControlHeader, ShareControlPdu,
    ShareDataHeader, ShareDataPdu, StreamPriority, decode_share_control,
};
use ironrdp_pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu, RequestedProtocol};
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu};
use ironrdp_pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_svc::{StaticVirtualChannel, SvcMessage, SvcProcessor as _, client_encode_svc_messages};
use ironrdp_testsuite_core::client_info::CLIENT_INFO_UNICODE;
use ironrdp_testsuite_core::gcc::CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS;
use ironrdp_testsuite_core::rdp::{CLIENT_DEMAND_ACTIVE_PDU_BUFFER, CLIENT_INFO_PDU_BUFFER};
use md5::Md5;
use rc4::{KeyInit as _, Rc4, StreamCipher as _};

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;

/// Build a minimal ConnectionRequest with the given protocols and encode it.
fn encode_connection_request(protocol: SecurityProtocol) -> Vec<u8> {
    let request = nego::ConnectionRequest {
        nego_data: None,
        flags: nego::RequestFlags::empty(),
        protocol,
        correlation_info: None,
    };
    let mut buf = WriteBuf::new();
    ironrdp_core::encode_buf(&X224(request), &mut buf).unwrap();
    buf.filled().to_vec()
}

/// When server requires TLS but client only offers HYBRID|HYBRID_EX,
/// the acceptor must write an RDP_NEG_FAILURE PDU and return an error.
#[test]
fn neg_failure_on_protocol_mismatch() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1920,
            height: 1080,
        },
        Vec::new(),
        None,
    );

    // Step 1: feed the connection request (HYBRID | HYBRID_EX, no SSL)
    let request_bytes = encode_connection_request(SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX);
    let mut output = WriteBuf::new();
    let written = acceptor.step(&request_bytes, None, &mut output).unwrap();
    assert!(matches!(written, Written::Nothing));

    // Step 2: acceptor tries to send confirm, finds no common protocol
    let mut output = WriteBuf::new();
    let result = acceptor.step(&[], None, &mut output);

    // Must be an error
    assert!(result.is_err(), "expected error on protocol mismatch");

    // Must have written an RDP_NEG_FAILURE PDU to the output buffer
    let response_bytes = output.filled();
    assert!(!response_bytes.is_empty(), "expected RDP_NEG_FAILURE PDU in output");

    // Decode the response and verify it's a Failure with the right code
    let confirm = decode::<X224<nego::ConnectionConfirm>>(response_bytes).unwrap().0;
    match confirm {
        nego::ConnectionConfirm::Failure { code } => {
            assert_eq!(code, nego::FailureCode::SSL_REQUIRED_BY_SERVER);
        }
        nego::ConnectionConfirm::Response { .. } => {
            panic!("expected Failure, got Response");
        }
    }
}

/// An acceptor told to offer the graphics pipeline advertises it in the RDP Negotiation Response.
///
/// MS-RDPBCGR [2.2.1.2.1] RDP Negotiation Response (RDP_NEG_RSP): `DYNVC_GFX_PROTOCOL_SUPPORTED` means the server
/// supports the Graphics Pipeline Extension.
///
/// [2.2.1.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b2975bdc-6d56-49ee-9c57-f2ff3a0b6817
#[test]
fn negotiation_response_advertises_the_graphics_pipeline_when_offered() {
    let mut acceptor = tls_acceptor();
    acceptor.set_graphics_pipeline_offer(true);
    let flags = connection_confirm_flags(&mut acceptor);
    // oracle: spec MS-RDPBCGR §2.2.1.2.1 (the server supports the Graphics Pipeline Extension)
    assert!(flags.contains(nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
    // oracle: mutant the graphics pipeline flag replacing the response's other flags
    assert!(flags.contains(nego::ResponseFlags::EXTENDED_CLIENT_DATA_SUPPORTED));
}

/// An acceptor that wasn't told to offer the graphics pipeline doesn't claim to support it.
// oracle: spec MS-RDPBCGR §2.2.1.2.1 (the flag claims support for the Graphics Pipeline Extension)
// oracle: mutant the acceptor advertising the graphics pipeline by default
#[test]
fn negotiation_response_does_not_advertise_the_graphics_pipeline_by_default() {
    let flags = connection_confirm_flags(&mut tls_acceptor());
    assert!(!flags.contains(nego::ResponseFlags::DYNVC_GFX_PROTOCOL_SUPPORTED));
}

fn tls_acceptor() -> Acceptor {
    Acceptor::new(SecurityProtocol::SSL, DESKTOP_SIZE, Vec::new(), None)
}

/// Feed `acceptor` a Connection Request for TLS and return the flags of the RDP Negotiation Response it sends.
fn connection_confirm_flags(acceptor: &mut Acceptor) -> nego::ResponseFlags {
    let request_bytes = encode_connection_request(SecurityProtocol::SSL);
    let mut output = WriteBuf::new();
    acceptor.step(&request_bytes, None, &mut output).unwrap();

    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap();
    match decode::<X224<nego::ConnectionConfirm>>(output.filled()).unwrap().0 {
        nego::ConnectionConfirm::Response { flags, .. } => flags,
        nego::ConnectionConfirm::Failure { code } => panic!("expected Response, got Failure {code:?}"),
    }
}

/// When server and client agree on SSL, negotiation succeeds normally.
#[test]
fn neg_success_when_protocols_match() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1920,
            height: 1080,
        },
        Vec::new(),
        None,
    );

    let request_bytes = encode_connection_request(SecurityProtocol::SSL | SecurityProtocol::HYBRID);
    let mut output = WriteBuf::new();
    acceptor.step(&request_bytes, None, &mut output).unwrap();

    let mut output = WriteBuf::new();
    let written = acceptor.step(&[], None, &mut output).unwrap();
    assert!(!matches!(written, Written::Nothing));

    let response_bytes = output.filled();
    let confirm = decode::<X224<nego::ConnectionConfirm>>(response_bytes).unwrap().0;
    match confirm {
        nego::ConnectionConfirm::Response { protocol, flags } => {
            assert_eq!(protocol, SecurityProtocol::SSL);
            // The acceptor advertises support for Extended Client Data Blocks so the
            // client sends its Client Message Channel Data, enabling the message
            // channel to be negotiated.
            assert!(flags.contains(nego::ResponseFlags::EXTENDED_CLIENT_DATA_SUPPORTED));
        }
        nego::ConnectionConfirm::Failure { .. } => {
            panic!("expected Response, got Failure");
        }
    }
}

/// When the client advertises the message channel (Client Message Channel Data),
/// the acceptor allocates an MCS channel ID for it and returns it in Server
/// Message Channel Data. The ID is allocated after the I/O channel and any
/// static virtual channels, so the expected value is derived from the server's
/// network block rather than hard-coded.
#[test]
fn message_channel_advertised_when_client_requests_it() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1920,
            height: 1080,
        },
        Vec::new(),
        None,
    );

    // Connection request -> confirm -> (TLS upgrade) -> ready for ConnectInitial.
    let request_bytes = encode_connection_request(SecurityProtocol::SSL);
    acceptor.step(&request_bytes, None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.mark_security_upgrade_as_done();

    // Client GCC with the message channel block and no network channels, so the
    // allocated ID is deterministic.
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.network = None;
    blocks.message_channel = Some(ClientMessageChannelData);
    let connect_initial = ConnectInitial::with_gcc_blocks(blocks).unwrap();
    let mut initial_buf = WriteBuf::new();
    encode_x224_packet(&connect_initial, &mut initial_buf).unwrap();

    acceptor.step(initial_buf.filled(), None, &mut WriteBuf::new()).unwrap();

    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap();

    let payload = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let response = decode::<mcs::ConnectResponse>(payload.data.as_ref()).unwrap();
    let server_blocks = response.conference_create_response.gcc_blocks();

    let message_channel = server_blocks
        .message_channel
        .as_ref()
        .expect("acceptor must advertise Server Message Channel Data");

    // The message channel is allocated after the I/O channel and any static
    // virtual channels, so derive the expected ID from the server's network
    // block instead of coupling the assertion to the I/O channel base.
    let network = &server_blocks.network;
    let channel_count = u16::try_from(network.channel_ids.len()).expect("channel count fits in u16");
    let expected = network.io_channel + channel_count + 1;
    assert_eq!(message_channel.mcs_message_channel_id, expected);
}

/// When server requires HYBRID but client only offers SSL, the failure code
/// should be HYBRID_REQUIRED_BY_SERVER.
#[test]
fn neg_failure_hybrid_required() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX,
        DesktopSize {
            width: 1920,
            height: 1080,
        },
        Vec::new(),
        None,
    );

    let request_bytes = encode_connection_request(SecurityProtocol::SSL);
    let mut output = WriteBuf::new();
    acceptor.step(&request_bytes, None, &mut output).unwrap();

    let mut output = WriteBuf::new();
    let result = acceptor.step(&[], None, &mut output);
    assert!(result.is_err());

    let response_bytes = output.filled();
    let confirm = decode::<X224<nego::ConnectionConfirm>>(response_bytes).unwrap().0;
    match confirm {
        nego::ConnectionConfirm::Failure { code } => {
            assert_eq!(code, nego::FailureCode::HYBRID_REQUIRED_BY_SERVER);
        }
        nego::ConnectionConfirm::Response { .. } => {
            panic!("expected Failure, got Response");
        }
    }
}

pub(super) fn encode_send_data_request(initiator_id: u16, channel_id: u16, user_data: &[u8]) -> Vec<u8> {
    let mut buf = WriteBuf::new();
    ironrdp_core::encode_buf(
        &X224(mcs::SendDataRequest {
            initiator_id,
            channel_id,
            user_data: Cow::Borrowed(user_data),
        }),
        &mut buf,
    )
    .unwrap();
    buf.filled().to_vec()
}

/// Encode a client finalization ShareData PDU (Synchronize, Control, FontList),
/// mirroring the shape `ironrdp_acceptor`'s own `wrap_share_data` uses for the
/// server's confirmations of the same messages.
pub(super) fn encode_client_share_data(pdu: ShareDataPdu) -> Vec<u8> {
    let header = ShareControlHeader {
        share_id: 0,
        pdu_source: 0,
        share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: pdu,
            stream_priority: StreamPriority::Undefined,
            compression_flags: CompressionFlags::empty(),
            compression_type: CompressionType::K8,
        }),
    };
    encode_vec(&header).unwrap()
}

/// Drives `acceptor` from a fresh `InitiationWaitRequest` through
/// `SecureSettingsExchange`, i.e. everything that precedes licensing and is
/// identical regardless of what the multitransport tests below want to
/// exercise: negotiation, TLS upgrade marker, GCC exchange (with the given
/// client blocks) and the full MCS channel join sequence, then the Client
/// Info PDU. Returns `(user_channel_id, io_channel_id, message_channel_id)`
/// as actually assigned by the acceptor, so callers never have to hard-code
/// them.
fn drive_to_secure_settings_exchange(
    acceptor: &mut Acceptor,
    client_blocks: ironrdp_pdu::gcc::ClientGccBlocks,
) -> (u16, u16, Option<u16>, Option<MultiTransportFlags>) {
    drive_to_secure_settings_exchange_with_client_info(acceptor, client_blocks, &CLIENT_INFO_PDU_BUFFER)
}

/// [`drive_to_secure_settings_exchange`], sending `client_info` as the encoded Client Info PDU.
fn drive_to_secure_settings_exchange_with_client_info(
    acceptor: &mut Acceptor,
    client_blocks: ironrdp_pdu::gcc::ClientGccBlocks,
    client_info: &[u8],
) -> (u16, u16, Option<u16>, Option<MultiTransportFlags>) {
    let ids @ (user_channel_id, io_channel_id, ..) = drive_to_client_info(acceptor, client_blocks);
    // The Client Info PDU on the I/O channel.
    let client_info = encode_send_data_request(user_channel_id, io_channel_id, client_info);
    acceptor.step(&client_info, None, &mut WriteBuf::new()).unwrap();
    ids
}

/// Drives a fresh acceptor from the Connection Request to the Secure Settings Exchange, where it waits for the
/// client's Client Info PDU, and returns the user, I/O and message channel ids and the server's multitransport flags.
fn drive_to_client_info(
    acceptor: &mut Acceptor,
    client_blocks: ironrdp_pdu::gcc::ClientGccBlocks,
) -> (u16, u16, Option<u16>, Option<MultiTransportFlags>) {
    let request_bytes = encode_connection_request(SecurityProtocol::SSL);
    acceptor.step(&request_bytes, None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.mark_security_upgrade_as_done();

    let connect_initial = ConnectInitial::with_gcc_blocks(client_blocks).unwrap();
    let mut initial_buf = WriteBuf::new();
    encode_x224_packet(&connect_initial, &mut initial_buf).unwrap();
    acceptor.step(initial_buf.filled(), None, &mut WriteBuf::new()).unwrap();

    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap();
    let payload = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let response = decode::<mcs::ConnectResponse>(payload.data.as_ref()).unwrap();
    let server_blocks = response.conference_create_response.gcc_blocks();
    let io_channel_id = server_blocks.network.io_channel;
    let static_channel_ids = server_blocks.network.channel_ids.clone();
    let message_channel_id = server_blocks.message_channel.as_ref().map(|m| m.mcs_message_channel_id);
    let server_multitransport = server_blocks.multi_transport_channel.as_ref().map(|m| m.flags);

    // Erect Domain Request, Attach User Request, then confirm.
    let mut buf = WriteBuf::new();
    ironrdp_core::encode_buf(
        &X224(mcs::ErectDomainPdu {
            sub_height: 0,
            sub_interval: 0,
        }),
        &mut buf,
    )
    .unwrap();
    acceptor.step(buf.filled(), None, &mut WriteBuf::new()).unwrap();

    let mut buf = WriteBuf::new();
    ironrdp_core::encode_buf(&X224(mcs::AttachUserRequest), &mut buf).unwrap();
    acceptor.step(buf.filled(), None, &mut WriteBuf::new()).unwrap();

    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap();
    let attach_user_confirm = decode::<X224<mcs::AttachUserConfirm>>(output.filled()).unwrap().0;
    let user_channel_id = attach_user_confirm.initiator_id;

    let mut to_join = vec![user_channel_id, io_channel_id];
    to_join.extend(static_channel_ids);
    to_join.extend(message_channel_id);
    for channel_id in to_join {
        let mut buf = WriteBuf::new();
        ironrdp_core::encode_buf(
            &X224(mcs::ChannelJoinRequest {
                initiator_id: user_channel_id,
                channel_id,
            }),
            &mut buf,
        )
        .unwrap();
        acceptor.step(buf.filled(), None, &mut WriteBuf::new()).unwrap();
        acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    }

    // RdpSecurityCommencement (no input) -> SecureSettingsExchange.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();

    (
        user_channel_id,
        io_channel_id,
        message_channel_id,
        server_multitransport,
    )
}

fn rail_acceptor_waiting_confirm() -> (Acceptor, u16, u16) {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        vec![
            CapabilitySet::Rail(Rail {
                support_level: RailSupportLevel::SUPPORTED,
            }),
            CapabilitySet::WindowList(WindowList {
                support_level: WindowSupportLevel::SupportedEx,
                num_icon_caches: 3,
                num_icon_cache_entries: 12,
            }),
        ],
        None,
    );
    let mut info = decode::<ClientInfoPdu>(&CLIENT_INFO_PDU_BUFFER).unwrap();
    info.client_info.flags.insert(ClientInfoFlags::RAIL);
    let mut gcc = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    gcc.network = None;
    let (user_channel_id, io_channel_id, _, _) =
        drive_to_secure_settings_exchange_with_client_info(&mut acceptor, gcc, &encode_vec(&info).unwrap());
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    (acceptor, user_channel_id, io_channel_id)
}

fn rail_confirm(capabilities: Vec<CapabilitySet>, user_channel_id: u16, io_channel_id: u16) -> Vec<u8> {
    let mut confirm = decode::<ShareControlHeader>(&CLIENT_DEMAND_ACTIVE_PDU_BUFFER).unwrap();
    let ShareControlPdu::ClientConfirmActive(active) = &mut confirm.share_control_pdu else {
        panic!("fixture must contain Confirm Active");
    };
    active.pdu.capability_sets = capabilities;
    encode_send_data_request(user_channel_id, io_channel_id, &encode_vec(&confirm).unwrap())
}

#[test]
fn rail_confirmation_requires_window_list_capability() {
    // oracle: spec MS-RDPERP §3.3.5.1.5: an agreed RAIL connection requires both client capability sets.
    let (mut acceptor, user_channel_id, io_channel_id) = rail_acceptor_waiting_confirm();
    let capabilities = vec![CapabilitySet::Rail(Rail {
        support_level: RailSupportLevel::SUPPORTED,
    })];
    let result = acceptor.step(
        &rail_confirm(capabilities, user_channel_id, io_channel_id),
        None,
        &mut WriteBuf::new(),
    );

    assert!(result.is_err(), "RAIL must reject a client without Window List support");
}

#[test]
fn rail_confirmation_disables_icon_caches_larger_than_the_server_offer() {
    // oracle: reference MS-RDPERP §3.3.5.1.5 and §6 note 36: Windows disables icon caches exceeding the server offer.
    let (mut acceptor, user_channel_id, io_channel_id) = rail_acceptor_waiting_confirm();
    let capabilities = vec![
        CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        }),
        CapabilitySet::WindowList(WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: 4,
            num_icon_cache_entries: 13,
        }),
    ];
    acceptor
        .step(
            &rail_confirm(capabilities, user_channel_id, io_channel_id),
            None,
            &mut WriteBuf::new(),
        )
        .unwrap();
    let remote_app = acceptor.remote_app_capabilities().expect("RAIL should be negotiated");
    assert_eq!(remote_app.window_list.num_icon_caches, 0);
    assert_eq!(remote_app.window_list.num_icon_cache_entries, 0);
}

// oracle: spec MS-RDPERP §3.3.5.1.5: Rail must be present and both support levels must be nonzero.
#[rstest::rstest]
#[case::missing_rail(None, WindowSupportLevel::SupportedEx)]
#[case::rail_disabled(Some(RailSupportLevel::empty()), WindowSupportLevel::SupportedEx)]
#[case::window_disabled(Some(RailSupportLevel::SUPPORTED), WindowSupportLevel::NotSupported)]
fn rail_confirmation_rejects_missing_or_disabled_support(
    #[case] rail: Option<RailSupportLevel>,
    #[case] window: WindowSupportLevel,
) {
    let (mut acceptor, user, io) = rail_acceptor_waiting_confirm();
    let capabilities = rail
        .map(|support_level| CapabilitySet::Rail(Rail { support_level }))
        .into_iter()
        .chain(Some(CapabilitySet::WindowList(WindowList {
            support_level: window,
            num_icon_caches: 3,
            num_icon_cache_entries: 12,
        })))
        .collect();
    assert!(
        acceptor
            .step(&rail_confirm(capabilities, user, io), None, &mut WriteBuf::new())
            .is_err()
    );
}

// oracle: spec MS-RDPERP §3.3.5.1.5: client icon-cache dimensions can be at or below the server offer.
#[rstest::rstest]
#[case::smaller(2, 8)]
#[case::equal(3, 12)]
#[case::disabled(0, 0)]
fn rail_confirmation_preserves_supported_icon_cache_limits(#[case] caches: u8, #[case] entries: u16) {
    let (mut acceptor, user, io) = rail_acceptor_waiting_confirm();
    let capabilities = vec![
        CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        }),
        CapabilitySet::WindowList(WindowList {
            support_level: WindowSupportLevel::Supported,
            num_icon_caches: caches,
            num_icon_cache_entries: entries,
        }),
    ];
    acceptor
        .step(&rail_confirm(capabilities, user, io), None, &mut WriteBuf::new())
        .unwrap();
    let effective = &acceptor.remote_app_capabilities().unwrap().window_list;
    assert_eq!(effective.num_icon_caches, caches);
    assert_eq!(effective.num_icon_cache_entries, entries);
    assert_eq!(effective.support_level, WindowSupportLevel::Supported);
}

// oracle: reference MS-RDPERP §3.3.5.1.5, §6 product behavior note 36: either excessive dimension disables both caches.
#[rstest::rstest]
#[case::too_many_caches(4, 12)]
#[case::too_many_entries(3, 13)]
fn rail_confirmation_checks_each_icon_cache_dimension(#[case] caches: u8, #[case] entries: u16) {
    let (mut acceptor, user, io) = rail_acceptor_waiting_confirm();
    let capabilities = vec![
        CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        }),
        CapabilitySet::WindowList(WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: caches,
            num_icon_cache_entries: entries,
        }),
    ];
    acceptor
        .step(&rail_confirm(capabilities, user, io), None, &mut WriteBuf::new())
        .unwrap();
    let effective = &acceptor.remote_app_capabilities().unwrap().window_list;
    assert_eq!(effective.num_icon_caches, 0);
    assert_eq!(effective.num_icon_cache_entries, 0);
}

// oracle: spec MS-RDPBCGR §1.3.1.3 and MS-RDPERP §3.3.5.1.5: reactivation rechecks capabilities without resending Client Info.
#[test]
fn rail_reactivation_preserves_client_info_and_reconfirms_window_support() {
    let (mut acceptor, user, io) = rail_acceptor_waiting_confirm();
    let capabilities = vec![
        CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        }),
        CapabilitySet::WindowList(WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: 3,
            num_icon_cache_entries: 12,
        }),
    ];
    let confirm = rail_confirm(capabilities, user, io);
    acceptor.step(&confirm, None, &mut WriteBuf::new()).unwrap();
    complete_finalization(&mut acceptor, user, io);
    acceptor.get_result().unwrap();
    let mut acceptor = Acceptor::new_deactivation_reactivation(
        acceptor,
        DesktopSize {
            width: 1280,
            height: 720,
        },
    )
    .unwrap();
    assert!(acceptor.client_info_flags().unwrap().contains(ClientInfoFlags::RAIL));
    assert!(acceptor.remote_app_capabilities().is_none());
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&confirm, None, &mut WriteBuf::new()).unwrap();
    complete_finalization(&mut acceptor, user, io);
    assert_eq!(
        acceptor.remote_app_capabilities().unwrap().window_list.num_icon_caches,
        3
    );
}

pub(super) fn client_gcc_with_message_channel_and_multitransport(
    offer: Option<MultiTransportFlags>,
) -> ironrdp_pdu::gcc::ClientGccBlocks {
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.network = None;
    blocks.message_channel = Some(ClientMessageChannelData);
    blocks.multi_transport_channel = offer.map(|flags| MultiTransportChannelData { flags });
    blocks
}

/// Builds a fresh `Acceptor` at a common 1920x1080 desktop size with no static
/// channels or credentials. `offer` is passed straight through to
/// `set_multitransport_offer`; pass `None` to exercise the default-disabled
/// path, which is also what tests unrelated to multitransport use.
fn multitransport_acceptor(offer: Option<MultiTransportFlags>) -> Acceptor {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1920,
            height: 1080,
        },
        Vec::new(),
        None,
    );
    acceptor.set_multitransport_offer(offer);
    acceptor
}

/// The full happy path: the acceptor offers reliable UDP multitransport, the
/// client reciprocates, so the request goes out on the message channel and
/// `multitransport_request()` surfaces it. A late Initiate Multitransport
/// Response then arrives, interleaved before the mandatory Confirm Active
/// exactly as a real client would send it (MS-RDPBCGR 3.2.5.15.1: sent while
/// resolving its own bootstrapping, strictly before it ever reads Demand
/// Active), and the acceptor must tolerate it rather than erroring out while
/// still reaching capabilities confirmation.
#[test]
fn multitransport_offered_and_client_reciprocates() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (user_channel_id, _io_channel_id, message_channel_id, server_multitransport) =
        drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    let message_channel_id = message_channel_id.expect("message channel negotiated");
    assert_eq!(
        server_multitransport,
        Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR),
        "server should advertise the offer once the client reciprocated"
    );

    // LicensingExchange (sends license) -> MultitransportBootstrapping.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();

    assert!(
        acceptor.multitransport_request().is_none(),
        "no request sent until MultitransportBootstrapping actually runs"
    );

    // MultitransportBootstrapping: decides to offer, sends the request.
    let mut output = WriteBuf::new();
    let written = acceptor.step(&[], None, &mut output).unwrap();
    assert!(!matches!(written, Written::Nothing), "expected the request to be sent");

    let sent_request = acceptor
        .multitransport_request()
        .expect("request recorded after MultitransportBootstrapping")
        .clone();
    assert_eq!(sent_request.requested_protocol, RequestedProtocol::UdpFecR);
    assert_eq!(
        sent_request.security_header.flags,
        BasicSecurityHeaderFlags::TRANSPORT_REQ
    );

    let ctx = mcs::decode_send_data_indication(output.filled()).unwrap();
    assert_eq!(
        ctx.channel_id, message_channel_id,
        "request must go out on the message channel"
    );
    let on_wire_request = decode::<MultitransportRequestPdu>(ctx.user_data).unwrap();
    assert_eq!(on_wire_request, sent_request);

    // CapabilitiesSendServer: sends Demand Active, moves on to CapabilitiesWaitConfirm
    // (no monitor-layout support was advertised).
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    assert_eq!(acceptor.state().name(), "CapabilitiesWaitConfirm");

    // The client's Initiate Multitransport Response, arriving before Confirm Active.
    // MS-RDPBCGR 2.2.15.2: S_OK MUST only be sent to a server advertising
    // SOFTSYNC_TCP_TO_UDP, which this test's offer does not include; the
    // legitimate response here is a failure code.
    let response = MultitransportResponsePdu::abort(sent_request.request_id);
    let response_bytes = encode_send_data_request(user_channel_id, message_channel_id, &encode_vec(&response).unwrap());
    let written = acceptor.step(&response_bytes, None, &mut WriteBuf::new()).unwrap();
    assert!(matches!(written, Written::Nothing));
    assert_eq!(
        acceptor.state().name(),
        "CapabilitiesWaitConfirm",
        "the response must not advance past capabilities waiting"
    );

    // Now the actual Confirm Active.
    let confirm_active = encode_send_data_request(user_channel_id, _io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm_active, None, &mut WriteBuf::new()).unwrap();
    assert_eq!(acceptor.state().name(), "ConnectionFinalization");
}

/// A fixed `MultitransportSecurityRng` for deterministic assertions.
struct FixedMultitransportSecurityRng {
    cookie: [u8; 16],
    request_id: u32,
}

impl MultitransportSecurityRng for FixedMultitransportSecurityRng {
    fn fill_security_cookie(&mut self, cookie: &mut [u8; 16]) {
        *cookie = self.cookie;
    }

    fn next_request_id(&mut self) -> u32 {
        self.request_id
    }
}

/// The security cookie and request ID in the Initiate Multitransport Request
/// come from the injected `MultitransportSecurityRng`, not from a hidden
/// global RNG read inside `step()`: the acceptor is deterministic when its
/// randomness is supplied rather than sourced internally.
#[test]
fn multitransport_request_uses_the_injected_rng() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    acceptor.set_multitransport_security_rng(Box::new(FixedMultitransportSecurityRng {
        cookie: [0xAB; 16],
        request_id: 0x1234_5678,
    }));

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    drive_to_secure_settings_exchange(&mut acceptor, client_blocks);

    // LicensingExchange (sends license) -> MultitransportBootstrapping.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    // MultitransportBootstrapping: sends the request using the injected RNG.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();

    let sent_request = acceptor
        .multitransport_request()
        .expect("request recorded after MultitransportBootstrapping");
    assert_eq!(sent_request.security_cookie, [0xAB; 16]);
    assert_eq!(sent_request.request_id, 0x1234_5678);
}

/// The message channel also carries Auto-Detect Response and Heartbeat PDUs
/// (MS-RDPBCGR 2.2.1.4.5, 2.2.8.1.1.2.1), not just the Initiate Multitransport
/// Response. A guard keyed only on channel and outstanding-request, without
/// verifying the payload actually decodes as a response, would misclassify
/// that other traffic and drop it silently instead of letting the caller's
/// own (pre-existing, unrelated to this fix) handling see it.
#[test]
fn non_response_traffic_on_the_message_channel_is_not_misclassified() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (user_channel_id, _io_channel_id, message_channel_id, _) =
        drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    let message_channel_id = message_channel_id.expect("message channel negotiated");

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping: sends request
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer: sends Demand Active
    assert_eq!(acceptor.state().name(), "CapabilitiesWaitConfirm");

    // Traffic on the message channel that is not a MultitransportResponsePdu
    // (its wire format is just requestId/hrResponse, so arbitrary bytes of a
    // different shape and length reliably fail that specific decode). Before
    // the fix, the old channel-only guard treated this as a response and
    // silently dropped it (`Ok(Written::Nothing)`, no change of state,
    // forever). After the fix, it falls through to the same handling any
    // other unexpected traffic already gets here (a decode error), rather
    // than being silently and permanently swallowed.
    let not_a_response = encode_send_data_request(user_channel_id, message_channel_id, &[0xAA; 3]);
    let result = acceptor.step(&not_a_response, None, &mut WriteBuf::new());
    assert!(
        result.is_err(),
        "non-response message-channel traffic must not be silently swallowed as a response"
    );
}

/// With the Basic Security Header that the acceptor's ENCRYPTION_LEVEL_NONE
/// implies, the Initiate Multitransport Response is exactly 12 bytes
/// (MS-RDPBCGR 2.2.15.2). A message-channel payload that starts with a valid
/// response but carries trailing bytes is not one, so it must not be consumed
/// as a late response: it falls through to the same handling as any other
/// unexpected traffic.
#[test]
fn multitransport_response_with_trailing_bytes_is_not_consumed() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (user_channel_id, _io_channel_id, message_channel_id, _) =
        drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    let message_channel_id = message_channel_id.expect("message channel negotiated");

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping: sends request
    let sent_request = acceptor.multitransport_request().expect("request sent").clone();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer: sends Demand Active
    assert_eq!(acceptor.state().name(), "CapabilitiesWaitConfirm");

    let mut payload = encode_vec(&MultitransportResponsePdu::abort(sent_request.request_id)).unwrap();
    payload.push(0x00);
    let response_with_trailing_byte = encode_send_data_request(user_channel_id, message_channel_id, &payload);
    let result = acceptor.step(&response_with_trailing_byte, None, &mut WriteBuf::new());
    assert!(
        result.is_err(),
        "a response followed by trailing bytes must not be swallowed as a late response"
    );
}

/// MS-RDPBCGR 3.2.5.15.1 gives the Initiate Multitransport Response no fixed
/// position relative to the rest of the handshake: it depends on when the
/// client resolves its own bootstrapping and whether the sideband attempt
/// failed, so a conforming client can send it after Confirm Active, during
/// finalization, not only before it as `multitransport_offered_and_client_reciprocates`
/// exercises. `WaitRequestControl` is the sharpest of FinalizationSequence's
/// sub-states to hit: unlike `WaitSynchronize`/`WaitControlCooperate` (which
/// discard a decode error and advance anyway) or `WaitFontList` (which retries
/// on a decode error, tolerating one stray message), it propagates a decode
/// failure with `?`, so without tolerance the response's raw bytes (a bare
/// requestId/hrResponse pair, not a ShareControlHeader at all) fail to decode
/// and the connection is dropped outright.
#[test]
fn multitransport_response_arriving_during_finalization_is_tolerated() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (user_channel_id, io_channel_id, message_channel_id, _) =
        drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    let message_channel_id = message_channel_id.expect("message channel negotiated");

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping: sends request
    let sent_request = acceptor.multitransport_request().expect("request sent").clone();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer: sends Demand Active

    let confirm_active = encode_send_data_request(user_channel_id, io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm_active, None, &mut WriteBuf::new()).unwrap();
    assert_eq!(acceptor.state().name(), "ConnectionFinalization");

    // Drive the real Synchronize and ControlCooperate exchange first, reaching
    // WaitRequestControl.
    let synchronize = encode_send_data_request(
        user_channel_id,
        io_channel_id,
        &encode_client_share_data(ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: 0 })),
    );
    acceptor.step(&synchronize, None, &mut WriteBuf::new()).unwrap();

    let cooperate = encode_send_data_request(
        user_channel_id,
        io_channel_id,
        &encode_client_share_data(ShareDataPdu::Control(ControlPdu {
            action: ControlAction::Cooperate,
            grant_id: 0,
            control_id: 0,
        })),
    );
    acceptor.step(&cooperate, None, &mut WriteBuf::new()).unwrap();

    // The late response, arriving while WaitRequestControl is active.
    // MS-RDPBCGR 2.2.15.2: S_OK MUST only be sent to a server advertising
    // SOFTSYNC_TCP_TO_UDP, which this test's offer does not include; the
    // legitimate response here is a failure code.
    let response = MultitransportResponsePdu::abort(sent_request.request_id);
    let response_bytes = encode_send_data_request(user_channel_id, message_channel_id, &encode_vec(&response).unwrap());
    let written = acceptor
        .step(&response_bytes, None, &mut WriteBuf::new())
        .expect("a late response must not drop the connection");
    assert!(matches!(written, Written::Nothing));
    assert_eq!(
        acceptor.state().name(),
        "ConnectionFinalization",
        "a late response must not be treated as RequestControl"
    );

    // The real remainder of the sequence, undisturbed by the late response above.
    let request_control = encode_send_data_request(
        user_channel_id,
        io_channel_id,
        &encode_client_share_data(ShareDataPdu::Control(ControlPdu {
            action: ControlAction::RequestControl,
            grant_id: 0,
            control_id: 0,
        })),
    );
    acceptor.step(&request_control, None, &mut WriteBuf::new()).unwrap();

    let font_list = encode_send_data_request(
        user_channel_id,
        io_channel_id,
        &encode_client_share_data(ShareDataPdu::FontList(Default::default())),
    );
    acceptor.step(&font_list, None, &mut WriteBuf::new()).unwrap();

    // The server's four confirmation sends, completing finalization.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // SendSynchronizeConfirm
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // SendControlCooperateConfirm
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // SendGrantedControlConfirm
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // SendFontMap -> Accepted

    assert_eq!(acceptor.state().name(), "Connected");
}

/// Multitransport disabled (the default): no Server MultiTransportChannelData
/// block is advertised even though the client supports it, and no Initiate
/// Multitransport Request is ever sent.
#[test]
fn multitransport_not_offered_by_default() {
    let mut acceptor = multitransport_acceptor(None);

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (.., server_multitransport) = drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    assert_eq!(
        server_multitransport, None,
        "server must not advertise MultiTransportChannelData when multitransport is disabled"
    );

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    let written = acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    assert!(matches!(written, Written::Nothing));
    assert!(acceptor.multitransport_request().is_none());
    assert_eq!(acceptor.multitransport_soft_sync_negotiated(), None);
}

/// The request decision follows what the server advertised during Basic
/// Settings Exchange, not the live offer: enabling multitransport only after
/// the GCC response went out without a MultiTransportChannelData block must
/// not produce a request the client was never told about (MS-RDPBCGR 2.2.1.4).
#[test]
fn multitransport_offer_enabled_after_basic_settings_is_not_requested() {
    let mut acceptor = multitransport_acceptor(None);

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    let (.., server_multitransport) = drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    assert_eq!(server_multitransport, None);

    acceptor.set_multitransport_offer(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    let written = acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    assert!(matches!(written, Written::Nothing));
    assert!(acceptor.multitransport_request().is_none());
}

/// Likewise for Soft-Sync: adding `SOFT_SYNC_TCP_TO_UDP` to the offer after
/// the GCC response advertised reliable UDP without it must not make
/// `multitransport_soft_sync_negotiated()` report a negotiation that never
/// took place.
#[test]
fn soft_sync_added_after_basic_settings_is_not_negotiated() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks = client_gcc_with_message_channel_and_multitransport(Some(
        MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
    ));
    let (.., server_multitransport) = drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    assert_eq!(
        server_multitransport,
        Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR)
    );

    acceptor.set_multitransport_offer(Some(
        MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
    ));

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping: sends request
    assert!(acceptor.multitransport_request().is_some());
    assert_eq!(acceptor.multitransport_soft_sync_negotiated(), Some(false));
}

/// The acceptor offers multitransport, but the client's GCC blocks never
/// advertised reliable UDP support: nothing is sent, and per MS-RDPBCGR
/// 2.2.1.4 the server's own GCC response must omit the block entirely
/// rather than echo the offer the client never reciprocated.
#[test]
fn multitransport_not_offered_when_client_does_not_reciprocate() {
    let mut acceptor = multitransport_acceptor(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));

    let client_blocks = client_gcc_with_message_channel_and_multitransport(None);
    let (.., server_multitransport) = drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    assert_eq!(
        server_multitransport, None,
        "server must not advertise MultiTransportChannelData when the client didn't send one"
    );

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    let written = acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    assert!(matches!(written, Written::Nothing));
    assert!(acceptor.multitransport_request().is_none());
}

/// A server that asks for lossy UDP (`UdpFecL`) and offers it gets a lossy request on the
/// message channel when the client supports it, MS-RDPBCGR 2.2.15.1.
#[test]
fn multitransport_request_asks_for_the_chosen_lossy_transport() {
    let lossy = MultiTransportFlags::TRANSPORT_TYPE_UDP_FECL;
    let mut acceptor = multitransport_acceptor(Some(lossy));
    acceptor.set_multitransport_requested_protocol(RequestedProtocol::UdpFecL);

    let client_blocks = client_gcc_with_message_channel_and_multitransport(Some(lossy));
    let (_, _, message_channel_id, server_multitransport) =
        drive_to_secure_settings_exchange(&mut acceptor, client_blocks);
    let message_channel_id = message_channel_id.expect("message channel negotiated");
    assert_eq!(server_multitransport, Some(lossy));

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    let mut output = WriteBuf::new();
    let written = acceptor.step(&[], None, &mut output).unwrap(); // MultitransportBootstrapping
    assert!(!matches!(written, Written::Nothing), "expected the request to be sent");

    let sent_request = acceptor.multitransport_request().expect("request recorded").clone();
    assert_eq!(sent_request.requested_protocol, RequestedProtocol::UdpFecL);
    let ctx = mcs::decode_send_data_indication(output.filled()).unwrap();
    assert_eq!(ctx.channel_id, message_channel_id);
    assert_eq!(decode::<MultitransportRequestPdu>(ctx.user_data).unwrap(), sent_request);
}

/// A lossy request goes out only to a client that supports lossy UDP: one that advertises
/// reliable UDP alone gets no request, even though the server offered both.
#[test]
fn multitransport_lossy_request_needs_client_support_for_lossy() {
    let both = MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::TRANSPORT_TYPE_UDP_FECL;
    let mut acceptor = multitransport_acceptor(Some(both));
    acceptor.set_multitransport_requested_protocol(RequestedProtocol::UdpFecL);

    let client_blocks =
        client_gcc_with_message_channel_and_multitransport(Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR));
    drive_to_secure_settings_exchange(&mut acceptor, client_blocks);

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    let written = acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    assert!(matches!(written, Written::Nothing));
    assert!(acceptor.multitransport_request().is_none());
}

/// Drives a fresh acceptor through the whole connection sequence, from the Connection Request to `Connected`, with
/// `monitors` sent as the client's GCC [2.2.1.3.6] Client Monitor Data (TS_UD_CS_MONITOR), or with no such block
/// when `None`.
///
/// [2.2.1.3.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a8029f8e-01e1-4f19-af67-bcad5bdef624
fn accept(monitors: Option<Vec<Monitor>>) -> Acceptor {
    let client_blocks = client_blocks_with_monitors(monitors);
    let mut acceptor = multitransport_acceptor(None);

    let (user_channel_id, io_channel_id, ..) = drive_to_secure_settings_exchange(&mut acceptor, client_blocks);

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping: nothing to send

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer: sends Demand Active
    let confirm_active = encode_send_data_request(user_channel_id, io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm_active, None, &mut WriteBuf::new()).unwrap();
    finish_finalization(&mut acceptor, user_channel_id, io_channel_id);
    assert_eq!(acceptor.state().name(), "Connected");
    acceptor
}

const DESKTOP_SIZE: DesktopSize = DesktopSize {
    width: 1920,
    height: 1080,
};

/// Drives a fresh acceptor through the whole connection sequence, from the Connection Request to `Connected`, with
/// `client_blocks` as the client's GCC blocks and `client_info` as its encoded Client Info PDU.
/// Returns the connected acceptor, its result, and the user and I/O channel ids, which a test that reactivates the
/// acceptor needs.
fn accepted(
    client_blocks: ironrdp_pdu::gcc::ClientGccBlocks,
    client_info: &[u8],
) -> (Acceptor, AcceptorResult, u16, u16) {
    let mut acceptor = Acceptor::new(SecurityProtocol::SSL, DESKTOP_SIZE, Vec::new(), None);
    let (user_channel_id, io_channel_id, ..) =
        drive_to_secure_settings_exchange_with_client_info(&mut acceptor, client_blocks, client_info);
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);
    (acceptor, result, user_channel_id, io_channel_id)
}

/// Runs the Capability Exchange and Connection Finalization phases and returns the acceptor's result.
fn result_after_activation(acceptor: &mut Acceptor, user_channel_id: u16, io_channel_id: u16) -> AcceptorResult {
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer
    let confirm_active = encode_send_data_request(user_channel_id, io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm_active, None, &mut WriteBuf::new()).unwrap();
    finish_finalization(acceptor, user_channel_id, io_channel_id);
    assert_eq!(acceptor.state().name(), "Connected");
    acceptor.get_result().expect("a connected acceptor has a result")
}

/// The client's PDUs of the connection finalization, in the order it sends them.
fn client_finalization_pdus() -> [ShareDataPdu; 4] {
    [
        ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: 0 }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::Cooperate,
            grant_id: 0,
            control_id: 0,
        }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::RequestControl,
            grant_id: 0,
            control_id: 0,
        }),
        ShareDataPdu::FontList(Default::default()),
    ]
}

/// Steps `sequence` through `pdus`, each sent as a client Share Data PDU on the given channels.
fn send_client_finalization_pdus(
    sequence: &mut impl Sequence,
    user_channel_id: u16,
    io_channel_id: u16,
    pdus: impl IntoIterator<Item = ShareDataPdu>,
) {
    for pdu in pdus {
        let request = encode_send_data_request(user_channel_id, io_channel_id, &encode_client_share_data(pdu));
        sequence.step(&request, None, &mut WriteBuf::new()).unwrap();
    }
}

/// Steps `sequence` through the whole connection finalization: the client's four PDUs, then the server's four
/// confirmation sends.
fn finish_finalization(sequence: &mut impl Sequence, user_channel_id: u16, io_channel_id: u16) {
    send_client_finalization_pdus(sequence, user_channel_id, io_channel_id, client_finalization_pdus());
    for _ in 0..4 {
        sequence.step(&[], None, &mut WriteBuf::new()).unwrap();
    }
}

/// Returns the monitors the acceptor hands back in its result after [`accept`] with `monitors`.
fn client_monitors_after_accepting(monitors: Option<Vec<Monitor>>) -> Vec<Monitor> {
    accepted(client_blocks_with_monitors(monitors), &CLIENT_INFO_PDU_BUFFER)
        .1
        .client_monitors
}

/// The client's GCC blocks with no optional ones but `monitors` as its Client Monitor Data. `None` leaves the block out.
fn client_blocks_with_monitors(monitors: Option<Vec<Monitor>>) -> ironrdp_pdu::gcc::ClientGccBlocks {
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    client_blocks.monitor = monitors.map(|monitors| ClientMonitorData { monitors });
    client_blocks
}

/// The client's monitors reach `AcceptorResult::client_monitors` as sent,
/// order included: the primary monitor comes second here.
#[test]
fn client_monitor_data_is_kept_in_the_order_sent() {
    let monitors = vec![
        Monitor {
            left: 1280,
            top: 0,
            right: 2559,
            bottom: 799,
            flags: MonitorFlags::empty(),
        },
        Monitor {
            left: 0,
            top: 0,
            right: 1279,
            bottom: 799,
            flags: MonitorFlags::PRIMARY,
        },
    ];

    assert_eq!(client_monitors_after_accepting(Some(monitors.clone())), monitors);
}

#[test]
fn a_client_without_monitor_data_announces_no_monitors() {
    assert!(client_monitors_after_accepting(None).is_empty());
}

/// The size the client asked for in its Client Core Data reaches the result as sent, although the acceptor announces
/// its own, and a reactivation keeps it.
// oracle: spec MS-RDPBCGR §2.2.1.3.2 (desktopWidth, desktopHeight)
#[test]
fn the_requested_desktop_size_is_kept_beside_the_servers() {
    let requested = DesktopSize {
        width: 1170,
        height: 2532,
    };
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    client_blocks.core.desktop_width = requested.width;
    client_blocks.core.desktop_height = requested.height;

    let (acceptor, result, user_channel_id, io_channel_id) = accepted(client_blocks, &CLIENT_INFO_PDU_BUFFER);
    assert_eq!(result.client_desktop_size, requested);

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let reactivated = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);
    assert_eq!(reactivated.client_desktop_size, requested);
}

/// `count` entries of Client Monitor Extended Data, each with its own physical width.
fn monitors_ex(count: u32) -> Vec<ExtendedMonitorInfo> {
    (0..count)
        .map(|index| ExtendedMonitorInfo {
            physical_width: 300 + index,
            physical_height: 200,
            orientation: MonitorOrientation::Landscape,
            desktop_scale_factor: 150,
            device_scale_factor: 140,
        })
        .collect()
}

/// The client's GCC blocks with `monitors` monitors in its Client Monitor Data and `extended` entries in its Client
/// Monitor Extended Data. `None` leaves the block out.
fn client_blocks_with_monitor_counts(
    monitors: Option<usize>,
    extended: Option<u32>,
) -> ironrdp_pdu::gcc::ClientGccBlocks {
    let monitor = Monitor {
        left: 0,
        top: 0,
        right: 1279,
        bottom: 799,
        flags: MonitorFlags::empty(),
    };
    let mut client_blocks = client_blocks_with_monitors(monitors.map(|count| vec![monitor; count]));
    client_blocks.monitor_extended = extended.map(|count| ClientMonitorExtendedData {
        extended_monitors_info: monitors_ex(count),
    });
    client_blocks
}

/// MS-RDPBCGR [2.2.1.3.10] Client Monitor Extended Data (TS_UD_CS_MONITOR_EX): `monitorCount` MUST be the same as in
/// the Client Monitor Data, whose monitors the entries describe. The acceptor hands the entries back as sent when it
/// is, and none when it is not.
///
/// [2.2.1.3.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfaf8842-c20c-4626-bd3b-8b7d0463bc0f
#[rstest::rstest]
// oracle: spec MS-RDPBCGR §2.2.1.3.10
#[case::one_entry_per_monitor(Some(2), Some(2), 2)]
// oracle: mutant reporting entries the client did not send, or sent with another count than its monitors
#[case::no_extended_data(Some(2), None, 0)]
#[case::fewer_entries_than_monitors(Some(2), Some(1), 0)]
#[case::more_entries_than_monitors(Some(1), Some(2), 0)]
#[case::no_monitor_data(None, Some(1), 0)]
fn client_monitors_ex_are_reported_only_with_one_entry_per_monitor(
    #[case] monitors: Option<usize>,
    #[case] extended: Option<u32>,
    #[case] expected: u32,
) {
    let client_blocks = client_blocks_with_monitor_counts(monitors, extended);
    let (_, result, ..) = accepted(client_blocks, &CLIENT_INFO_PDU_BUFFER);
    assert_eq!(result.client_monitors_ex, monitors_ex(expected));
}

/// An MS-RDPBCGR [1.3.1.3] Deactivation-Reactivation Sequence doesn't resend the GCC blocks, so the reactivated
/// acceptor hands back the Client Monitor Extended Data the client sent the first time.
///
/// [1.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
// oracle: mutant dropping the Client Monitor Extended Data on reactivation
#[test]
fn client_monitors_ex_survive_reactivation() {
    let client_blocks = client_blocks_with_monitor_counts(Some(2), Some(2));
    let (acceptor, _, user_channel_id, io_channel_id) = accepted(client_blocks, &CLIENT_INFO_PDU_BUFFER);

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);

    assert!(result.reactivation);
    assert_eq!(result.client_monitors_ex, monitors_ex(2));
}

fn complete_activation(acceptor: &mut Acceptor, user_channel_id: u16, io_channel_id: u16) {
    let confirm = encode_send_data_request(user_channel_id, io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm, None, &mut WriteBuf::new()).unwrap();
    complete_finalization(acceptor, user_channel_id, io_channel_id);
}

fn complete_finalization(acceptor: &mut Acceptor, user_channel_id: u16, io_channel_id: u16) {
    for pdu in [
        ShareDataPdu::Synchronize(SynchronizePdu { target_user_id: 0 }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::Cooperate,
            grant_id: 0,
            control_id: 0,
        }),
        ShareDataPdu::Control(ControlPdu {
            action: ControlAction::RequestControl,
            grant_id: 0,
            control_id: 0,
        }),
        ShareDataPdu::FontList(Default::default()),
    ] {
        let frame = encode_send_data_request(user_channel_id, io_channel_id, &encode_client_share_data(pdu));
        acceptor.step(&frame, None, &mut WriteBuf::new()).unwrap();
    }
    for _ in 0..4 {
        acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    }
}

fn reactivating_dvc_acceptor() -> (Acceptor, u16, u16, Vec<u8>) {
    let desktop = DesktopSize {
        width: 1280,
        height: 720,
    };
    let mut acceptor = Acceptor::new(SecurityProtocol::SSL, desktop, Vec::new(), None);
    acceptor.attach_static_channel(DrdynvcServer::new().with_dynamic_channel(EchoServer::new()));
    let mut blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.network = Some(ironrdp_pdu::gcc::ClientNetworkData {
        channels: vec![ironrdp_svc::make_channel_definition(&StaticVirtualChannel::new(
            DrdynvcServer::new(),
        ))],
    });
    let (user, io, ..) = drive_to_secure_settings_exchange(&mut acceptor, blocks);
    for _ in 0..3 {
        acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    }
    complete_activation(&mut acceptor, user, io);
    let mut result = acceptor.get_result().unwrap();
    let static_channels = result.static_channels.as_mut().unwrap();
    let channel_id = static_channels.get_channel_id_by_type::<DrdynvcServer>().unwrap();
    let dvc = static_channels
        .get_by_type_mut::<DrdynvcServer>()
        .unwrap()
        .channel_processor_downcast_mut::<DrdynvcServer>()
        .unwrap();
    // oracle: spec MS-RDPEDYC §2.2.1.2: version 2 Capability Response.
    dvc.process(&[0x50, 0x00, 0x02, 0x00]).unwrap();
    let echo_id = dvc.get_channel_id_by_type::<EchoServer>().unwrap();
    let reply = client_encode_svc_messages(
        vec![SvcMessage::from(DrdynvcClientPdu::Create(CreateResponsePdu::new(
            echo_id,
            CreationStatus::OK,
        )))],
        channel_id,
        user,
    )
    .unwrap();
    let mut acceptor = Acceptor::new_deactivation_reactivation(acceptor, desktop).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    (acceptor, user, io, reply)
}

#[test]
fn dvc_create_reply_before_reactivation_confirm_is_preserved() {
    // oracle: spec MS-RDPBCGR §1.3.3: each virtual channel is an independent, lossless stream.
    let (mut acceptor, user, io, reply) = reactivating_dvc_acceptor();
    acceptor.step(&reply, None, &mut WriteBuf::new()).unwrap();
    complete_activation(&mut acceptor, user, io);
    let result = acceptor.get_result().unwrap();
    assert_eq!(result.input_events, vec![reply]);
}

// oracle: spec MS-RDPBCGR §3.3.5.8.1.1: an in-flight slow-path input event reaches the session.
#[test]
fn slow_path_input_before_reactivation_confirm_is_preserved() {
    let (mut acceptor, user, io, _) = reactivating_dvc_acceptor();
    let input = ShareDataPdu::Input(InputEventPdu(vec![InputEvent::ScanCode(ScanCodePdu {
        flags: ScanCodeFlags::DOWN,
        key_code: 0x1e,
    })]));
    let frame = encode_send_data_request(user, io, &encode_client_share_data(input));
    let result = acceptor.step(&frame, None, &mut WriteBuf::new());
    assert!(
        result.is_ok(),
        "in-flight input must not abort reactivation: {result:?}"
    );
    complete_activation(&mut acceptor, user, io);
    assert_eq!(acceptor.get_result().unwrap().input_events, vec![frame]);
}

// oracle: mutant reordering or dropping buffered input and virtual-channel frames during reactivation.
#[test]
fn input_and_virtual_channel_frames_keep_their_order_before_reactivation_confirm() {
    let (mut acceptor, user, io, reply) = reactivating_dvc_acceptor();
    let pressed = encode_vec(&FastPathInput::single(FastPathInputEvent::KeyboardEvent(
        FastPathKeyboardFlags::empty(),
        0x1e,
    )))
    .unwrap();
    let slow = ShareDataPdu::Input(InputEventPdu(vec![InputEvent::ScanCode(ScanCodePdu {
        flags: ScanCodeFlags::DOWN,
        key_code: 0x30,
    })]));
    let slow = encode_send_data_request(user, io, &encode_client_share_data(slow));
    let released = encode_vec(&FastPathInput::single(FastPathInputEvent::KeyboardEvent(
        FastPathKeyboardFlags::RELEASE,
        0x1e,
    )))
    .unwrap();
    let frames = vec![pressed, reply, slow, released];
    for frame in &frames {
        acceptor.step(frame, None, &mut WriteBuf::new()).unwrap();
    }
    complete_activation(&mut acceptor, user, io);
    assert_eq!(acceptor.get_result().unwrap().input_events, frames);
}

#[test]
fn dvc_create_reply_does_not_advance_reactivation_finalization() {
    // oracle: spec MS-RDPBCGR §1.3.3: virtual-channel data is independent of I/O-channel finalization.
    let (mut acceptor, user, io, reply) = reactivating_dvc_acceptor();
    let confirm = encode_send_data_request(user, io, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm, None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&reply, None, &mut WriteBuf::new()).unwrap();
    complete_finalization(&mut acceptor, user, io);
    let result = acceptor.get_result().unwrap();
    assert_eq!(result.input_events, vec![reply]);
}

#[test]
fn reactivation_backlog_rejects_frames_beyond_sixteen_mib() {
    // oracle: mutant accepting virtual-channel frames past the 16 MiB reactivation backlog cap.
    let (mut acceptor, user, _, reply) = reactivating_dvc_acceptor();
    let channel = decode::<X224<mcs::SendDataRequest<'_>>>(&reply).unwrap().0.channel_id;
    let mut payload = vec![0; 1009];
    payload[..4].copy_from_slice(&1001u32.to_le_bytes());
    payload[4..8].copy_from_slice(&3u32.to_le_bytes());
    let frame = encode_send_data_request(user, channel, &payload);
    // oracle: spec MS-RDPBCGR §2.2.6.1: 7-byte TPKT/X.224 + 8-byte MCS + 1009-byte user data.
    assert_eq!(frame.len(), 1024);
    for _ in 0..16 * 1024 {
        acceptor.step(&frame, None, &mut WriteBuf::new()).unwrap();
    }
    let error = acceptor.step(&frame, None, &mut WriteBuf::new()).unwrap_err();
    assert!(error.to_string().contains("backlog"));
}

/// The encoded Client Info PDU that carries `client_info`.
fn client_info_pdu(client_info: ClientInfo) -> Vec<u8> {
    encode_vec(&ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info,
    })
    .unwrap()
}

/// The encoded Client Info PDU of [`CLIENT_INFO_UNICODE`] with `flags` added, and the flags it then carries.
fn client_info_with_flags(flags: ClientInfoFlags) -> (Vec<u8>, ClientInfoFlags) {
    let mut client_info = CLIENT_INFO_UNICODE.clone();
    client_info.flags |= flags;
    let sent = client_info.flags;
    (client_info_pdu(client_info), sent)
}

/// The flags of the client's Info Packet, MS-RDPBCGR [2.2.1.11.1.1] Info Packet (TS_INFO_PACKET), reach
/// `AcceptorResult::client_info_flags` as sent, the audio ones included.
///
/// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1
#[test]
fn client_info_flags_are_kept_as_sent() {
    let (client_info, flags) =
        client_info_with_flags(ClientInfoFlags::NO_AUDIO_PLAYBACK | ClientInfoFlags::AUDIO_CAPTURE);

    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    assert_eq!(accepted(client_blocks, &client_info).1.client_info_flags, flags);
}

/// A client that presents an auto-reconnect cookie leaves its Client Info credentials in the acceptor after the result,
/// for the server to log it on with if the cookie fails, until the server takes them.
///
/// MS-RDPBCGR [3.3.5.3.11] Processing Client Info PDU: "If logon with the cookie fails, the credentials supplied in the
/// Client Info PDU SHOULD be used".
///
/// [3.3.5.3.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/ef9db6a5-36f4-4613-84b3-97501679d210
#[test]
fn a_cookie_attempt_keeps_its_credentials_until_the_server_takes_them() {
    let mut client_info = CLIENT_INFO_UNICODE.clone();
    let timezone = client_info
        .extra_info
        .optional_data
        .timezone()
        .expect("the fixture has a time zone")
        .clone();
    let performance_flags = client_info
        .extra_info
        .optional_data
        .performance_flags()
        .unwrap_or_else(PerformanceFlags::empty);
    let cookie = ServerAutoReconnect {
        logon_id: 1,
        random_bits: [0x77; 16],
    };
    client_info.extra_info.optional_data = ExtendedClientOptionalInfo::builder()
        .timezone(timezone)
        .session_id(0)
        .performance_flags(performance_flags)
        .reconnect_cookie(ClientAutoReconnect::from_server_cookie(&cookie).to_bytes())
        .build();
    let username = client_info.credentials.username.clone();
    let client_info = encode_vec(&ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info,
    })
    .unwrap();

    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let (mut acceptor, ..) = accepted(client_blocks, &client_info);

    // oracle: spec MS-RDPBCGR §3.3.5.3.11 (the server logs on with the Client Info credentials if the cookie fails)
    assert_eq!(
        acceptor
            .received_credentials()
            .map(|received| received.credentials.username.as_str()),
        Some(username.as_str())
    );
    // oracle: mutant take_received_credentials returning nothing
    assert_eq!(
        acceptor
            .take_received_credentials()
            .map(|received| received.credentials.username.clone()),
        Some(username)
    );
    // oracle: mutant take_received_credentials leaving the credentials in the acceptor
    assert!(acceptor.received_credentials().is_none());
}

/// An MS-RDPBCGR [1.3.1.3] Deactivation-Reactivation Sequence re-runs only the Capability Exchange and Connection
/// Finalization phases, so the client doesn't send its Client Info PDU again, and the reactivated acceptor hands back
/// the flags it sent the first time.
///
/// [1.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
// oracle: spec MS-RDPBCGR §1.3.1.3
#[test]
fn client_info_flags_survive_reactivation() {
    let (client_info, flags) =
        client_info_with_flags(ClientInfoFlags::NO_AUDIO_PLAYBACK | ClientInfoFlags::AUDIO_CAPTURE);

    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let (acceptor, _, user_channel_id, io_channel_id) = accepted(client_blocks, &client_info);

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);

    assert!(result.reactivation);
    assert_eq!(result.client_info_flags, flags);
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1.1 and §1.3.1.3: client time zone is read from Extended Client Info and kept across reactivation.
#[test]
fn timezone_info_is_kept_and_survives_reactivation() {
    let expected = CLIENT_INFO_UNICODE
        .extra_info
        .optional_data
        .timezone()
        .expect("fixture includes client timezone")
        .clone();
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let (acceptor, result, user_channel_id, io_channel_id) = accepted(client_blocks, &CLIENT_INFO_PDU_BUFFER);
    assert_eq!(result.timezone_info.as_ref(), Some(&expected));

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);

    assert!(result.reactivation);
    assert_eq!(result.timezone_info, Some(expected));
}

/// [`CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS`], without a network block, announcing `RNS_UD_CS_SUPPORT_DYNAMIC_TIME_ZONE`
/// when `dynamic_time_zone` is set.
fn client_blocks_with_dynamic_time_zone_support(dynamic_time_zone: bool) -> ironrdp_pdu::gcc::ClientGccBlocks {
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let early_capability_flags = client_blocks
        .core
        .optional_data
        .early_capability_flags
        .get_or_insert_with(ClientEarlyCapabilityFlags::empty);
    early_capability_flags.set(ClientEarlyCapabilityFlags::SUPPORT_DYNAMIC_TIME_ZONE, dynamic_time_zone);
    client_blocks
}

/// The early capability flags of the acceptor's Server Core Data in answer to `client_blocks`.
fn server_early_capability_flags(
    client_blocks: ironrdp_pdu::gcc::ClientGccBlocks,
) -> Option<ironrdp_pdu::gcc::ServerEarlyCapabilityFlags> {
    let mut acceptor = tls_acceptor();
    let request_bytes = encode_connection_request(SecurityProtocol::SSL);
    acceptor.step(&request_bytes, None, &mut WriteBuf::new()).unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.mark_security_upgrade_as_done();

    let mut initial = WriteBuf::new();
    encode_x224_packet(&ConnectInitial::with_gcc_blocks(client_blocks).unwrap(), &mut initial).unwrap();
    acceptor.step(initial.filled(), None, &mut WriteBuf::new()).unwrap();

    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap();
    let payload = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let response = decode::<mcs::ConnectResponse>(payload.data.as_ref()).unwrap();
    response
        .conference_create_response
        .gcc_blocks()
        .core
        .optional_data
        .early_capability_flags
}

/// The acceptor takes the Dynamic DST fields from any client that announces it can send them.
// oracle: spec MS-RDPBCGR §2.2.1.4.2 (RNS_UD_SC_DYNAMIC_DST_SUPPORTED: the server supports Dynamic DST)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/gcc.c (a server announces it only to a client that announces RNS_UD_CS_SUPPORT_DYNAMIC_TIME_ZONE)
#[test]
fn server_core_data_announces_dynamic_dst_to_a_client_that_supports_it() {
    let flag = ironrdp_pdu::gcc::ServerEarlyCapabilityFlags::DYNAMIC_DST_SUPPORTED;

    let with = server_early_capability_flags(client_blocks_with_dynamic_time_zone_support(true));
    let without = server_early_capability_flags(client_blocks_with_dynamic_time_zone_support(false));

    assert!(with.is_some_and(|flags| flags.contains(flag)));
    assert!(!without.is_some_and(|flags| flags.contains(flag)));
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (the client sends its Dynamic DST time zone in the Extended Info Packet)
#[test]
fn dynamic_time_zone_is_kept_as_sent() {
    let sent = DynamicTimeZone {
        key_name: "Eastern Standard Time".to_owned(),
        daylight_time_disabled: true,
    };
    let mut client_info = CLIENT_INFO_UNICODE.clone();
    client_info.extra_info.optional_data = ExtendedClientOptionalInfo::builder()
        .timezone(Default::default())
        .session_id(0)
        .performance_flags(PerformanceFlags::empty())
        .dynamic_time_zone(sent.clone())
        .build();

    let (_, result, ..) = accepted(
        client_blocks_with_dynamic_time_zone_support(true),
        &client_info_pdu(client_info),
    );

    assert_eq!(result.dynamic_time_zone, Some(sent));
}

/// The encoded Client Info PDU of [`CLIENT_INFO_UNICODE`] with an `AlternateShell` and a `WorkingDir`.
fn client_info_with_shell_and_work_dir() -> Vec<u8> {
    let mut client_info = CLIENT_INFO_UNICODE.clone();
    client_info.alternate_shell = "curtain".to_owned();
    client_info.work_dir = "C:\\work".to_owned();
    client_info_pdu(client_info)
}

/// The `AlternateShell` and `WorkingDir` of the client's Info Packet, MS-RDPBCGR [2.2.1.11.1.1], reach the
/// `AcceptorResult` as sent.
///
/// [2.2.1.11.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/732394f5-e2b5-4ac5-8a0a-35345386b0d1
// oracle: spec MS-RDPBCGR §2.2.1.11.1.1
#[test]
fn alternate_shell_and_work_dir_are_kept_as_sent() {
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let (_, result, _, _) = accepted(client_blocks, &client_info_with_shell_and_work_dir());

    assert_eq!(result.alternate_shell, "curtain");
    assert_eq!(result.work_dir, "C:\\work");
}

/// An MS-RDPBCGR [1.3.1.3] Deactivation-Reactivation Sequence doesn't resend the Client Info PDU, so the reactivated
/// acceptor hands back the `AlternateShell` and `WorkingDir` the client sent the first time.
///
/// [1.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
// oracle: spec MS-RDPBCGR §1.3.1.3
#[test]
fn alternate_shell_and_work_dir_survive_reactivation() {
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let (acceptor, _, user_channel_id, io_channel_id) = accepted(client_blocks, &client_info_with_shell_and_work_dir());

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);

    assert!(result.reactivation);
    assert_eq!(result.alternate_shell, "curtain");
    assert_eq!(result.work_dir, "C:\\work");
}

/// The client's GCC blocks with `desktop` and `device` as the `desktopScaleFactor` and `deviceScaleFactor` of its
/// Client Core Data, and the optional fields that precede them filled in so that they are encoded.
fn client_blocks_with_scale_factors(desktop: Option<u32>, device: Option<u32>) -> ironrdp_pdu::gcc::ClientGccBlocks {
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;
    let optional_data = &mut client_blocks.core.optional_data;
    optional_data.desktop_physical_width = Some(0);
    optional_data.desktop_physical_height = Some(0);
    optional_data.desktop_orientation = Some(0);
    optional_data.desktop_scale_factor = desktop;
    optional_data.device_scale_factor = device;
    client_blocks
}

/// MS-RDPBCGR [2.2.1.3.2] Client Core Data (TS_UD_CS_CORE): `desktopScaleFactor` is valid in 100..=500 and
/// `deviceScaleFactor` is 100, 140 or 180, and each MUST be ignored when it is out of range, when the other is out of
/// range, or when the other is absent. Neither half of a pair reaches the acceptor alone: a `deviceScaleFactor` can't
/// be sent without the `desktopScaleFactor` that precedes it, and the decoder rejects a `desktopScaleFactor` without a
/// `deviceScaleFactor`.
///
/// [2.2.1.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/00f1da4a-ee9c-421a-852f-c19f92343d73
// oracle: spec MS-RDPBCGR §2.2.1.3.2
#[rstest::rstest]
#[case::retina_pair(Some(200), Some(100), (Some(200), Some(100)))]
#[case::lowest_desktop_highest_device(Some(100), Some(180), (Some(100), Some(180)))]
#[case::highest_desktop(Some(500), Some(140), (Some(500), Some(140)))]
#[case::invalid_device_drops_both(Some(200), Some(250), (None, None))]
#[case::desktop_below_range_drops_both(Some(50), Some(140), (None, None))]
#[case::desktop_above_range_drops_both(Some(501), Some(100), (None, None))]
#[case::both_absent(None, None, (None, None))]
fn scale_factors_are_reported_only_as_a_valid_pair(
    #[case] desktop: Option<u32>,
    #[case] device: Option<u32>,
    #[case] expected: (Option<u32>, Option<u32>),
) {
    let (_, result, ..) = accepted(
        client_blocks_with_scale_factors(desktop, device),
        &CLIENT_INFO_PDU_BUFFER,
    );
    assert_eq!((result.desktop_scale_factor, result.device_scale_factor), expected);
}

/// An MS-RDPBCGR [1.3.1.3] Deactivation-Reactivation Sequence doesn't resend the GCC Client Core Data, so the
/// reactivated acceptor hands back the scale factors the client sent the first time.
///
/// [1.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
// oracle: spec MS-RDPBCGR §1.3.1.3
#[test]
fn scale_factors_survive_reactivation() {
    let client_blocks = client_blocks_with_scale_factors(Some(200), Some(140));
    let (acceptor, _, user_channel_id, io_channel_id) = accepted(client_blocks, &CLIENT_INFO_PDU_BUFFER);

    let mut acceptor =
        Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).expect("rebuild the acceptor for reactivation");
    let result = result_after_activation(&mut acceptor, user_channel_id, io_channel_id);

    assert!(result.reactivation);
    assert_eq!(
        (result.desktop_scale_factor, result.device_scale_factor),
        (Some(200), Some(140))
    );
}

#[derive(Default)]
struct HandshakeStream {
    incoming: VecDeque<Vec<u8>>,
    outgoing: Rc<RefCell<Vec<Vec<u8>>>>,
    credssp_client: Option<CredsspSequence>,
    /// Applied to each answer of `credssp_client`.
    alteration: Alteration,
    fail_writes: bool,
    spnego_credssp_client: Option<Box<CredSspClient>>,
}

impl StreamWrapper for HandshakeStream {
    type InnerStream = Self;

    fn from_inner(stream: Self) -> Self {
        stream
    }

    fn into_inner(self) -> Self {
        self
    }

    fn get_inner(&self) -> &Self {
        self
    }

    fn get_inner_mut(&mut self) -> &mut Self {
        self
    }
}

impl FramedRead for HandshakeStream {
    type ReadFut<'read> = Ready<io::Result<usize>>;

    fn read<'a>(&'a mut self, buf: &'a mut BytesMut) -> Self::ReadFut<'a> {
        let chunk = self.incoming.pop_front().unwrap_or_default();
        buf.extend_from_slice(&chunk);
        ready(Ok(chunk.len()))
    }
}

impl FramedWrite for HandshakeStream {
    type WriteAllFut<'write> = Ready<io::Result<()>>;

    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
        if self.fail_writes {
            return ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
        }
        self.outgoing.borrow_mut().push(buf.to_vec());
        if let Some(client) = self.credssp_client.as_mut()
            && buf.len() != 4
        {
            let request = client.decode_server_message(buf).unwrap().unwrap();
            // A request with an error code ends the exchange; the client does not answer it.
            if request.error_code.is_none() {
                let mut message = client_credssp_message(client, request);
                self.alteration.apply(&mut message, &[]);
                self.incoming.push_back(message);
            }
        }
        if let Some(client) = self.spnego_credssp_client.as_mut()
            && buf.len() != 4
        {
            let request = TsRequest::from_buffer(buf).unwrap();
            if request.error_code.is_none() {
                self.incoming.push_back(spnego_credssp_message(client, request));
            }
        }
        ready(Ok(()))
    }
}

fn client_credssp_message(client: &mut CredsspSequence, request: TsRequest) -> Vec<u8> {
    let result = {
        let mut generator = client.process_ts_request(request);
        let GeneratorState::Completed(result) = generator.start() else {
            panic!("NTLM should not make network requests");
        };
        result.unwrap()
    };
    let mut buf = WriteBuf::new();
    client.handle_process_result(result, &mut buf).unwrap();
    buf.filled().to_vec()
}

/// Builds the connector's CredSSP client, which sends bare NTLM, and returns it with its first message.
fn bare_credssp_client(
    username: &str,
    password: &str,
    protocol: SecurityProtocol,
    public_key: &[u8],
) -> (CredsspSequence, Vec<u8>) {
    let (mut client, request) = CredsspSequence::init(
        ironrdp_connector::Credentials::UsernamePassword {
            username: username.to_owned(),
            password: password.to_owned(),
        },
        None,
        protocol,
        "server.example.com".to_owned().into(),
        public_key.to_vec(),
        CredsspAuth::Ntlm,
    )
    .unwrap();
    let message = client_credssp_message(&mut client, request);
    (client, message)
}

/// Builds a CredSSP client that wraps NTLM in SPNEGO, as mstsc does.
/// The connector's client sends bare NTLM instead.
fn spnego_credssp_client(username: &str, password: &str, public_key: &[u8]) -> CredSspClient {
    CredSspClient::new(
        public_key.to_vec(),
        AuthIdentity {
            username: Username::new(username, None).unwrap(),
            password: password.to_owned().into(),
        }
        .into(),
        CredSspMode::WithCredentials,
        ClientMode::Negotiate(NegotiateConfig::new(
            Box::new(NtlmConfig::default()),
            Some("!kerberos,!pku2u".to_owned()),
            "client.example.com".to_owned(),
        )),
        "TERMSRV/server.example.com".to_owned(),
    )
    .unwrap()
}

fn spnego_credssp_message(client: &mut CredSspClient, request: TsRequest) -> Vec<u8> {
    let state = {
        let mut generator = client.process(request);
        let GeneratorState::Completed(state) = generator.start() else {
            panic!("NTLM should not make network requests");
        };
        state.unwrap()
    };
    let (ClientState::ReplyNeeded(reply) | ClientState::FinalMessage(reply)) = state;
    let mut message = Vec::new();
    reply.encode_ts_request(&mut message).unwrap();
    message
}

struct NoNetwork;

impl NetworkClient for NoNetwork {
    async fn send(&mut self, _: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        Err(ConnectorError::general("unexpected network request during NTLM"))
    }
}

#[derive(Default)]
struct SetupHandler {
    received: Vec<ReceivedCredentials>,
    client_info: Option<ClientInfoFlags>,
    client_info_at_capabilities: Option<ClientInfoFlags>,
    reject_credentials: bool,
    reject_capabilities: bool,
    capability_calls: usize,
}

#[async_trait::async_trait(?Send)]
impl ConnectionSetupHandler for SetupHandler {
    async fn handle_client_info(&mut self, flags: ClientInfoFlags) -> ConnectorResult<()> {
        self.client_info = Some(flags);
        Ok(())
    }

    async fn handle_credentials(&mut self, credentials: Option<ReceivedCredentials>) -> ConnectorResult<()> {
        self.received
            .push(credentials.expect("handshake should supply credentials"));
        if self.reject_credentials {
            Err(ConnectorError::general("test credential rejection"))
        } else {
            Ok(())
        }
    }

    async fn prepare_capability_exchange(&mut self, _: DesktopSize) -> ConnectorResult<()> {
        self.capability_calls += 1;
        self.client_info_at_capabilities = self.client_info;
        if self.reject_capabilities {
            Err(ConnectorError::general("test capability rejection"))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn client_info_reaches_setup_before_capability_exchange() {
    // oracle: spec MS-RDPERP §3.3.5.1.3-.4: Client Info selects RemoteApp before Demand Active is constructed.
    let mut acceptor = negotiated_acceptor(SecurityProtocol::SSL);
    let mut handler = SetupHandler {
        reject_capabilities: true,
        ..SetupHandler::default()
    };
    let mut incoming = post_credssp_messages(None);
    let mut info = ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info: CLIENT_INFO_UNICODE.clone(),
    };
    info.client_info.flags |= ClientInfoFlags::RAIL | ClientInfoFlags::HIDEF_RAIL_SUPPORTED;
    *incoming.back_mut().unwrap() = encode_send_data_request(1002, 1003, &encode_vec(&info).unwrap());
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming,
        ..HandshakeStream::default()
    });

    let result = accept_finalize_with(framed, &mut acceptor, &mut handler).await;

    assert!(result.err().unwrap().to_string().contains("test capability rejection"));
    assert_eq!(handler.client_info_at_capabilities, Some(info.client_info.flags));
}

fn negotiated_acceptor(protocol: SecurityProtocol) -> Acceptor {
    negotiated_acceptor_expecting(
        protocol,
        protocol
            .intersects(SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX)
            .then(|| Credentials {
                username: "alice".to_owned(),
                password: "secret".to_owned(),
                domain: None,
            }),
    )
}

/// Returns an acceptor for `protocol` that expects `creds`, past the security upgrade.
fn negotiated_acceptor_expecting(protocol: SecurityProtocol, creds: Option<Credentials>) -> Acceptor {
    let mut acceptor = Acceptor::new(
        protocol,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        Vec::new(),
        creds,
    );
    acceptor
        .step(&encode_connection_request(protocol), None, &mut WriteBuf::new())
        .unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.mark_security_upgrade_as_done();
    acceptor
}

fn post_credssp_messages(error_info: Option<ClientEarlyCapabilityFlags>) -> VecDeque<Vec<u8>> {
    let mut gcc = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    gcc.network = None;
    gcc.core.optional_data = ClientCoreOptionalData {
        post_beta2_color_depth: gcc.core.optional_data.post_beta2_color_depth,
        client_product_id: gcc.core.optional_data.client_product_id,
        serial_number: gcc.core.optional_data.serial_number,
        high_color_depth: gcc.core.optional_data.high_color_depth,
        supported_color_depths: gcc.core.optional_data.supported_color_depths,
        early_capability_flags: error_info,
        ..ClientCoreOptionalData::default()
    };
    let mut initial = WriteBuf::new();
    encode_x224_packet(&ConnectInitial::with_gcc_blocks(gcc).unwrap(), &mut initial).unwrap();

    let info = ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info: CLIENT_INFO_UNICODE.clone(),
    };
    [
        initial.filled().to_vec(),
        encode_vec(&X224(mcs::ErectDomainPdu {
            sub_height: 0,
            sub_interval: 0,
        }))
        .unwrap(),
        encode_vec(&X224(mcs::AttachUserRequest)).unwrap(),
        encode_vec(&X224(mcs::ChannelJoinRequest {
            initiator_id: 1002,
            channel_id: 1002,
        }))
        .unwrap(),
        encode_vec(&X224(mcs::ChannelJoinRequest {
            initiator_id: 1002,
            channel_id: 1003,
        }))
        .unwrap(),
        encode_vec(&X224(mcs::SendDataRequest {
            initiator_id: 1002,
            channel_id: 1003,
            user_data: encode_vec(&info).unwrap().into(),
        }))
        .unwrap(),
    ]
    .into()
}

fn assert_access_denied(bytes: &[u8]) {
    let data = decode::<X224<mcs::SendDataIndication<'_>>>(bytes).unwrap().0;
    assert_eq!(data.initiator_id, 1002);
    assert_eq!(data.channel_id, 1003);
    assert_eq!(data.user_data.len(), 22);
    let header = decode::<ShareControlHeader>(data.user_data.as_ref()).unwrap();
    assert_eq!(header.pdu_source, 0);
    let ShareControlPdu::Data(data) = header.share_control_pdu else {
        panic!("expected a Share Data PDU");
    };
    assert!(data.compression_flags.is_empty());
    assert_eq!(
        data.share_data_pdu,
        ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(ErrorInfo::ProtocolIndependentCode(
            ProtocolIndependentCode::ServerInsufficientPrivileges,
        )))
    );
}

#[rstest::rstest]
#[case(None)]
#[case(Some(ClientEarlyCapabilityFlags::empty()))]
#[case(Some(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU))]
#[tokio::test]
async fn tls_hook_rejection_respects_error_info_support(
    #[case] error_info: Option<ClientEarlyCapabilityFlags>,
    #[values(false, true)] reject_credentials: bool,
) {
    let mut acceptor = negotiated_acceptor(SecurityProtocol::SSL);
    let mut handler = SetupHandler {
        reject_credentials,
        reject_capabilities: !reject_credentials,
        ..SetupHandler::default()
    };
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: post_credssp_messages(error_info),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let result = accept_finalize_with(framed, &mut acceptor, &mut handler).await;
    let error = result.err().expect("hook rejection should fail the handshake");
    assert!(error.to_string().contains(if reject_credentials {
        "test credential rejection"
    } else {
        "test capability rejection"
    }));
    assert_eq!(handler.received.len(), 1);
    assert_eq!(
        handler.received[0].origin,
        ironrdp_acceptor::CredentialOrigin::ClientInfo
    );
    assert_eq!(handler.capability_calls, usize::from(!reject_credentials));

    let outgoing = outgoing.borrow();
    let supports_error_info =
        error_info.is_some_and(|flags| flags.contains(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU));
    assert_eq!(
        outgoing.len(),
        4 + usize::from(!reject_credentials) + usize::from(supports_error_info)
    );
    assert_eq!(
        decode::<X224<mcs::ChannelJoinConfirm>>(&outgoing[3])
            .unwrap()
            .0
            .channel_id,
        1003
    );
    let mut denied = WriteBuf::new();
    let written = acceptor.encode_access_denied(&mut denied).unwrap();
    if supports_error_info {
        assert_eq!(written, denied.filled_len());
        assert_access_denied(denied.filled());
        assert_eq!(outgoing.last().unwrap(), denied.filled());
    } else {
        assert_eq!(written, 0);
        assert!(denied.filled().is_empty());
    }
}

// oracle: spec MS-RDPBCGR §2.2.1.2.2 (the server informs the client of a security negotiation failure with an RDP
// Negotiation Failure)
// oracle: mutant driver dropping what a failing step wrote
#[tokio::test]
async fn accept_begin_sends_the_negotiation_failure() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        Vec::new(),
        None,
    );
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [encode_connection_request(SecurityProtocol::HYBRID)].into(),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);

    let result = accept_begin(framed, &mut acceptor).await;
    assert!(
        result.is_err(),
        "a security protocol mismatch should fail the handshake"
    );

    let outgoing = outgoing.borrow();
    let [failure] = outgoing.as_slice() else {
        panic!("expected only the RDP Negotiation Failure, got {} PDUs", outgoing.len());
    };
    assert_eq!(
        decode::<X224<nego::ConnectionConfirm>>(failure).unwrap().0,
        nego::ConnectionConfirm::Failure {
            code: nego::FailureCode::SSL_REQUIRED_BY_SERVER,
        }
    );
}

// oracle: spec MS-RDPBCGR §2.2.5.1.1 (the fields of the Set Error Info PDU that `assert_access_denied` checks)
// oracle: mutant driver dropping what a failing step wrote
#[tokio::test]
async fn accept_finalize_sends_the_error_info_for_other_credentials() {
    let mut acceptor = negotiated_acceptor_expecting(
        SecurityProtocol::SSL,
        Some(Credentials {
            username: "mallory".to_owned(),
            password: "secret".to_owned(),
            domain: None,
        }),
    );
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: post_credssp_messages(Some(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU)),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);

    let error = accept_finalize(framed, &mut acceptor)
        .await
        .err()
        .expect("other credentials should fail the handshake");
    assert!(
        matches!(error.kind(), ConnectorErrorKind::General),
        "expected the credentials rejection, got {error}"
    );

    // The Connect Response, the Attach User Confirm and two Channel Join Confirms come first.
    let outgoing = outgoing.borrow();
    assert_eq!(outgoing.len(), 5);
    assert_access_denied(&outgoing[4]);
}

// oracle: spec MS-RDPBCGR §2.2.5.1 (the Set Error Info PDU is only sent to clients that set
// RNS_UD_CS_SUPPORT_ERRINFO_PDU)
// oracle: mutant Client Info step writing the Set Error Info PDU without checking the client supports it
#[rstest::rstest]
#[case::no_early_capability_flags(None)]
#[case::no_error_info_flag(Some(ClientEarlyCapabilityFlags::empty()))]
#[tokio::test]
async fn accept_finalize_sends_no_error_info_to_a_client_without_support(
    #[case] error_info: Option<ClientEarlyCapabilityFlags>,
) {
    let mut acceptor = negotiated_acceptor_expecting(
        SecurityProtocol::SSL,
        Some(Credentials {
            username: "mallory".to_owned(),
            password: "secret".to_owned(),
            domain: None,
        }),
    );
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: post_credssp_messages(error_info),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);

    let error = accept_finalize(framed, &mut acceptor)
        .await
        .err()
        .expect("other credentials should fail the handshake");
    assert!(
        matches!(error.kind(), ConnectorErrorKind::General),
        "expected the credentials rejection, got {error}"
    );

    // Only the Connect Response, the Attach User Confirm and two Channel Join Confirms.
    assert_eq!(outgoing.borrow().len(), 4);
}

fn step_client_info_credentials(
    expected_username: &str,
    expected_domain: Option<&str>,
    actual_username: &str,
    actual_domain: Option<&str>,
) -> ConnectorResult<Acceptor> {
    let mut acceptor = negotiated_acceptor_expecting(
        SecurityProtocol::SSL,
        Some(Credentials {
            username: expected_username.to_owned(),
            password: "secret".to_owned(),
            domain: expected_domain.map(str::to_owned),
        }),
    );
    let mut incoming = post_credssp_messages(None);
    let mut info = ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info: CLIENT_INFO_UNICODE.clone(),
    };
    info.client_info.credentials = Credentials {
        username: actual_username.to_owned(),
        password: "secret".to_owned(),
        domain: actual_domain.map(str::to_owned),
    };
    *incoming.back_mut().unwrap() = encode_send_data_request(1002, 1003, &encode_vec(&info).unwrap());

    while let Some(message) = incoming.pop_front() {
        while acceptor.next_pdu_hint().is_none() {
            acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
        }
        acceptor.step(&message, None, &mut WriteBuf::new())?;
    }
    Ok(acceptor)
}

// oracle: mutant rejecting a Client Info UPN or Down-Level Logon Name that matches the configured domain.
#[rstest::rstest]
#[case::upn("alice@corp")]
#[case::down_level("CORP\\alice")]
fn client_info_matches_qualified_username_against_expected_domain(#[case] username: &str) {
    let acceptor = step_client_info_credentials("alice", Some("CORP"), username, None).unwrap();
    assert_eq!(acceptor.received_credentials().unwrap().credentials.username, username);
}

// oracle: mutant accepting a Client Info username whose domain is missing or does not match the configured domain.
#[rstest::rstest]
#[case::different_upn_realm("alice@evil.example")]
#[case::different_down_level_domain("OTHER\\alice")]
#[case::unqualified("alice")]
fn client_info_rejects_username_with_mismatched_or_missing_domain(#[case] username: &str) {
    assert!(step_client_info_credentials("alice", Some("CORP"), username, None).is_err());
}

// oracle: issue #2934 (data after the Connection Request is an error rather than a panic or silently dropped)
#[tokio::test]
async fn accept_begin_rejects_data_before_the_security_upgrade() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        Vec::new(),
        None,
    );
    // The client starts its TLS handshake without waiting for the Connection Confirm.
    let mut request = encode_connection_request(SecurityProtocol::SSL);
    request.push(0x16);
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [request].into(),
        ..HandshakeStream::default()
    });

    let error = accept_begin(framed, &mut acceptor)
        .await
        .err()
        .expect("data before the security upgrade should fail the handshake");
    assert!(
        matches!(error.kind(), ConnectorErrorKind::Reason(_)),
        "expected the unexpected data to be reported, got {error}"
    );
}

// oracle: mutant driver returning the error of sending the failing step's PDU instead of the step error
#[tokio::test]
async fn accept_begin_reports_the_step_error_when_sending_its_pdu_fails() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        Vec::new(),
        None,
    );
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [encode_connection_request(SecurityProtocol::HYBRID)].into(),
        fail_writes: true,
        ..HandshakeStream::default()
    });

    let error = accept_begin(framed, &mut acceptor)
        .await
        .err()
        .expect("a security protocol mismatch should fail the handshake");
    assert!(
        matches!(error.kind(), ConnectorErrorKind::Reason(_)),
        "expected the security protocol mismatch, got {error}"
    );
}

#[rstest::rstest]
#[case(SecurityProtocol::HYBRID, None)]
#[case(SecurityProtocol::HYBRID, Some(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU))]
#[case(SecurityProtocol::HYBRID_EX, None)]
#[tokio::test]
async fn credssp_authorization_uses_selected_protocol(
    #[case] protocol: SecurityProtocol,
    #[case] error_info: Option<ClientEarlyCapabilityFlags>,
    #[values("alice@corp.example.com", "CORP\\alice", "alice")] username: &str,
    #[values(false, true)] reject_credentials: bool,
) {
    let mut acceptor = negotiated_acceptor(protocol);
    let public_key = vec![0x42; 32];
    let (client, first_message) = bare_credssp_client(username, "secret", protocol, &public_key);
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut handler = SetupHandler {
        reject_credentials,
        reject_capabilities: !reject_credentials,
        ..SetupHandler::default()
    };
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await;

    if protocol == SecurityProtocol::HYBRID_EX && reject_credentials {
        assert!(result.unwrap_err().to_string().contains("test credential rejection"));
        assert_eq!(outgoing.borrow().last().unwrap(), &5u32.to_le_bytes());
    } else {
        result.unwrap();
        if protocol == SecurityProtocol::HYBRID {
            assert!(handler.received.is_empty(), "plain HYBRID must defer authorization");
        } else {
            assert_eq!(handler.received.len(), 1);
            assert_eq!(outgoing.borrow().last().unwrap(), &0u32.to_le_bytes());
        }
        let credssp_write_count = outgoing.borrow().len();
        let (stream, _) = framed.get_inner_mut();
        stream.credssp_client = None;
        stream.incoming = post_credssp_messages(error_info);
        let error = accept_finalize_with(framed, &mut acceptor, &mut handler)
            .await
            .err()
            .expect("hook rejection should fail the handshake");
        assert!(error.to_string().contains(if reject_credentials {
            "test credential rejection"
        } else {
            "test capability rejection"
        }));
        let outgoing = outgoing.borrow();
        let handshake_writes = &outgoing[credssp_write_count..];
        let supports_error_info =
            error_info.is_some_and(|flags| flags.contains(ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU));
        assert_eq!(
            handshake_writes.len(),
            4 + usize::from(!reject_credentials) + usize::from(supports_error_info)
        );
        assert_eq!(
            decode::<X224<mcs::ChannelJoinConfirm>>(&handshake_writes[3])
                .unwrap()
                .0
                .channel_id,
            1003
        );
        if supports_error_info {
            assert_access_denied(handshake_writes.last().unwrap());
        }
    }

    assert_eq!(handler.received.len(), 1);
    assert_eq!(
        handler.received[0].origin,
        ironrdp_acceptor::CredentialOrigin::CredSspDelegated
    );
    let (expected_username, expected_domain) = match username {
        "CORP\\alice" => ("alice", Some("CORP")),
        _ => (username, None),
    };
    assert_eq!(handler.received[0].credentials.username, expected_username);
    assert_eq!(handler.received[0].credentials.domain.as_deref(), expected_domain);
    assert_eq!(handler.received[0].credentials.password, "secret");
    assert_eq!(handler.capability_calls, usize::from(!reject_credentials));
}

/// A failed NLA logon is reported with STATUS_LOGON_FAILURE ([MS-CSSP] 2.2.1, [MS-ERREF] 2.3.1),
/// so that the client can ask for new credentials.
#[rstest::rstest]
#[case::wrong_password("alice", "wrong")]
#[case::unknown_user("bob", "secret")]
#[tokio::test]
async fn credssp_failed_logon_is_reported_as_logon_failure(
    #[case] username: &str,
    #[case] password: &str,
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor(protocol);
    let public_key = vec![0x42; 32];
    let (client, first_message) = bare_credssp_client(username, password, protocol, &public_key);
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await;

    assert!(result.is_err(), "the logon should fail");
    assert!(handler.received.is_empty());

    let outgoing = outgoing.borrow();
    let mut writes = outgoing.iter().rev();
    if protocol == SecurityProtocol::HYBRID_EX {
        assert_eq!(writes.next().unwrap(), &5u32.to_le_bytes());
    }
    let ts_request = TsRequest::from_buffer(writes.next().unwrap()).unwrap();
    assert_eq!(ts_request.error_code, Some(NStatusCode::LOGON_FAILURE));
}

/// A refused logon reports the refusal status in errorCode, also for credentials that are correct,
/// so that the client can tell the user why.
// oracle: spec MS-CSSP §2.2.1 (errorCode carries the NTSTATUS failure code for versions 3, 4 and 6)
// oracle: reference mstsc on Windows 10 22H2 shows "the user account has been locked" for STATUS_ACCOUNT_LOCKED_OUT
#[rstest::rstest]
#[tokio::test]
async fn credssp_refused_logon_reports_the_refusal_status(
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor(protocol);
    acceptor.refuse_logon(NStatusCode::ACCOUNT_LOCKED_OUT);
    let public_key = vec![0x42; 32];
    let (client, first_message) = bare_credssp_client("alice", "secret", protocol, &public_key);
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await;

    assert!(result.is_err(), "the logon should be refused");
    assert!(handler.received.is_empty());

    let outgoing = outgoing.borrow();
    let mut writes = outgoing.iter().rev();
    if protocol == SecurityProtocol::HYBRID_EX {
        // oracle: spec MS-RDPBCGR §2.2.10.2 (Early User Authorization Result PDU, AUTHZ_ACCESS_DENIED)
        assert_eq!(writes.next().unwrap(), &5u32.to_le_bytes());
    }
    let ts_request = TsRequest::from_buffer(writes.next().unwrap()).unwrap();
    assert_eq!(ts_request.error_code, Some(NStatusCode::ACCOUNT_LOCKED_OUT));
}

/// Alice and Bob, the accounts the several-credentials tests accept.
fn two_accounts() -> Vec<Credentials> {
    vec![
        Credentials {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
            domain: None,
        },
        Credentials {
            username: "bob".to_owned(),
            password: "hunter2".to_owned(),
            domain: None,
        },
    ]
}

/// Runs a CredSSP logon as `username` / `password` against an acceptor that accepts `accounts`, and returns the
/// result with the setup handler that saw it.
async fn credssp_logon(
    protocol: SecurityProtocol,
    accounts: Vec<Credentials>,
    username: &str,
    password: &str,
) -> (ConnectorResult<()>, SetupHandler) {
    let mut acceptor = negotiated_acceptor_expecting(protocol, None);
    acceptor.set_credential_list(accounts);
    credssp_logon_on(&mut acceptor, protocol, username, password).await
}

/// Like [`credssp_logon`], against an acceptor the caller set up and keeps.
async fn credssp_logon_on(
    acceptor: &mut Acceptor,
    protocol: SecurityProtocol,
    username: &str,
    password: &str,
) -> (ConnectorResult<()>, SetupHandler) {
    let public_key = vec![0x42; 32];
    let (client, first_message) = bare_credssp_client(username, password, protocol, &public_key);
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await;
    (result, handler)
}

/// With several accepted credentials, CredSSP checks the password against the entry with the
/// client's user name, and only that one.
// oracle: mutant CredSSP checking only the first entry, or checking the password against any entry
#[rstest::rstest]
#[case::first_user("alice", "secret", true)]
#[case::second_user("bob", "hunter2", true)]
#[case::other_users_password("bob", "secret", false)]
#[case::unknown_user("carol", "secret", false)]
#[tokio::test]
async fn credssp_accepts_any_of_several_credentials(
    #[case] username: &str,
    #[case] password: &str,
    #[case] accepted: bool,
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let (result, _) = credssp_logon(protocol, two_accounts(), username, password).await;
    assert_eq!(result.is_ok(), accepted, "{result:?}");
}

/// With HYBRID_EX the credentials CredSSP delegates reach the setup handler, and they are those of the account the
/// client logged on as, not the first one listed.
// oracle: mutant CredSSP delegating the first entry instead of the one the client logged on as
#[tokio::test]
async fn credssp_hands_the_matching_account_to_the_handler() {
    let (result, handler) = credssp_logon(SecurityProtocol::HYBRID_EX, two_accounts(), "bob", "hunter2").await;

    result.unwrap();
    assert_eq!(handler.received.len(), 1);
    assert_eq!(handler.received[0].credentials.username, "bob");
    assert_eq!(handler.received[0].credentials.password, "hunter2");
}

/// A logon refused against several accounts hands nothing to the setup handler.
// oracle: mutant a refused CredSSP logon still reaching the setup handler
#[rstest::rstest]
#[tokio::test]
async fn refused_credssp_logon_hands_nothing_to_the_handler(
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let (result, handler) = credssp_logon(protocol, two_accounts(), "bob", "secret").await;

    assert!(result.is_err());
    assert!(handler.received.is_empty());
}

/// An empty credential list leaves CredSSP nothing to check a password against, so the logon fails, as it does with
/// no credentials at all.
// oracle: mutant an empty list falling back to the unchecked `None` behaviour, or CredSSP accepting anyone
#[rstest::rstest]
#[tokio::test]
async fn an_empty_credential_list_fails_credssp(
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let (result, handler) = credssp_logon(protocol, Vec::new(), "alice", "secret").await;

    assert!(result.is_err());
    assert!(handler.received.is_empty());
}

/// Steps an acceptor that accepts `accounts` through a TLS connection up to its Client Info PDU, sent with
/// `credentials`, and returns the result of the step that reads it.
fn client_info_logon(accounts: Vec<Credentials>, credentials: Credentials) -> ConnectorResult<()> {
    client_info_logon_with(Some(accounts), false, credentials)
}

/// Like [`client_info_logon`], with `accounts` left unset when `None`, and ClientInfo credentials handed to an
/// external validator when `unverified`.
fn client_info_logon_with(
    accounts: Option<Vec<Credentials>>,
    unverified: bool,
    credentials: Credentials,
) -> ConnectorResult<()> {
    let mut acceptor = Acceptor::new(SecurityProtocol::SSL, DESKTOP_SIZE, Vec::new(), None);
    if let Some(accounts) = accounts {
        acceptor.set_credential_list(accounts);
    }
    acceptor.set_allow_unverified_credentials(unverified);
    client_info_logon_on(&mut acceptor, credentials)
}

/// Steps a TLS `acceptor` the caller set up through its Client Info PDU, sent with `credentials`.
fn client_info_logon_on(acceptor: &mut Acceptor, credentials: Credentials) -> ConnectorResult<()> {
    let mut client_info = CLIENT_INFO_UNICODE.clone();
    client_info.credentials = credentials;
    let client_info = encode_vec(&ClientInfoPdu {
        security_header: BasicSecurityHeader {
            flags: BasicSecurityHeaderFlags::INFO_PKT,
        },
        client_info,
    })
    .unwrap();
    let mut client_blocks = CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    client_blocks.network = None;

    let (user_channel_id, io_channel_id, ..) = drive_to_client_info(acceptor, client_blocks);
    let client_info = encode_send_data_request(user_channel_id, io_channel_id, &client_info);
    acceptor.step(&client_info, None, &mut WriteBuf::new()).map(|_| ())
}

/// Without CredSSP, the Client Info credentials must equal one of the accepted accounts.
// oracle: mutant ClientInfo matching only the first entry, or matching the user name without the password
#[rstest::rstest]
#[case::second_user("bob", "hunter2", true)]
#[case::other_users_password("bob", "secret", false)]
#[case::unknown_user("carol", "secret", false)]
fn client_info_credentials_must_match_an_accepted_account(
    #[case] username: &str,
    #[case] password: &str,
    #[case] accepted: bool,
) {
    let result = client_info_logon(
        two_accounts(),
        Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
            domain: None,
        },
    );

    assert_eq!(result.is_ok(), accepted, "{result:?}");
}

/// Two entries for one user name, as `set_credential_list` documents them: CredSSP checks only the first entry's
/// password, while a Client Info logon matches either.
fn one_user_twice() -> Vec<Credentials> {
    ["alpha", "beta"]
        .into_iter()
        .map(|password| Credentials {
            username: "user".to_owned(),
            password: password.to_owned(),
            domain: None,
        })
        .collect()
}

// oracle: mutant CredSSP picking the last entry for a user name, or trying every entry with it
#[rstest::rstest]
#[case::first_entry("alpha", true)]
#[case::second_entry("beta", false)]
#[tokio::test]
async fn credssp_checks_the_first_entry_of_a_repeated_user_name(#[case] password: &str, #[case] accepted: bool) {
    let (result, _) = credssp_logon(SecurityProtocol::HYBRID_EX, one_user_twice(), "user", password).await;
    assert_eq!(result.is_ok(), accepted, "{result:?}");
}

// oracle: mutant ClientInfo matching only the first entry for a user name
#[rstest::rstest]
#[case::first_entry("alpha")]
#[case::second_entry("beta")]
fn client_info_matches_any_entry_of_a_repeated_user_name(#[case] password: &str) {
    client_info_logon(
        one_user_twice(),
        Credentials {
            username: "user".to_owned(),
            password: password.to_owned(),
            domain: None,
        },
    )
    .unwrap();
}

/// An empty credential list refuses every Client Info logon: a list that has emptied, say after an account store
/// reloads with no rows, must not open the server to anyone.
// oracle: mutant an empty list treated like no credentials at all, leaving ClientInfo logons unchecked
#[test]
fn an_empty_credential_list_refuses_client_info_credentials() {
    client_info_logon(Vec::new(), anyone()).unwrap_err();
}

fn anyone() -> Credentials {
    Credentials {
        username: "anyone".to_owned(),
        password: "anything".to_owned(),
        domain: None,
    }
}

/// With no credentials configured at all, Client Info credentials stay unchecked, as since
/// Devolutions/IronRDP#1150; only a configured list, empty or not, requires a match.
// oracle: regression Devolutions/IronRDP#1150 (an acceptor without credentials refused every TLS logon)
#[test]
fn no_credentials_leave_client_info_credentials_unchecked() {
    client_info_logon_with(None, false, anyone()).unwrap();
}

/// When an external validator decides ClientInfo logons, an empty list does not refuse them first: the Client Info
/// credentials reach the setup handler, which stands in for the validator.
// oracle: mutant an empty list refusing ClientInfo logons before the validator, or accepting them without handing the
// credentials over
#[tokio::test]
async fn an_empty_credential_list_leaves_client_info_credentials_to_the_validator() {
    let mut acceptor = negotiated_acceptor_expecting(SecurityProtocol::SSL, None);
    acceptor.set_credential_list(Vec::new());
    acceptor.set_allow_unverified_credentials(true);
    // Stop the handshake once the credentials are handled, at the capability exchange.
    let mut handler = SetupHandler {
        reject_capabilities: true,
        ..SetupHandler::default()
    };
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: post_credssp_messages(None),
        ..HandshakeStream::default()
    });

    let error = accept_finalize_with(framed, &mut acceptor, &mut handler)
        .await
        .err()
        .expect("the handler stops the handshake at the capability exchange");
    assert!(error.to_string().contains("test capability rejection"), "{error}");
    assert_eq!(handler.received.len(), 1);
    let received = &handler.received[0];
    assert_eq!(received.origin, ironrdp_acceptor::CredentialOrigin::ClientInfo);
    assert_eq!(received.credentials, CLIENT_INFO_UNICODE.credentials);
}

/// The acceptor drops the credential list, and the passwords with it, once CredSSP ends, whether the logon succeeds or
/// fails.
// oracle: mutant keeping the list for the acceptor's lifetime, or dropping it only after a successful logon
#[rstest::rstest]
#[case::accepted("bob", "hunter2", true)]
#[case::refused("bob", "secret", false)]
#[tokio::test]
async fn credssp_drops_the_credential_list_when_it_ends(
    #[case] username: &str,
    #[case] password: &str,
    #[case] accepted: bool,
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor_expecting(protocol, None);
    acceptor.set_credential_list(two_accounts());
    assert!(acceptor.__test_holds_credential_list());

    let (result, _) = credssp_logon_on(&mut acceptor, protocol, username, password).await;

    assert_eq!(result.is_ok(), accepted, "{result:?}");
    assert!(!acceptor.__test_holds_credential_list());
}

/// Without CredSSP, the acceptor drops the credential list once it has checked the Client Info credentials.
// oracle: mutant keeping the list for the acceptor's lifetime, or dropping it only after a successful logon
#[rstest::rstest]
#[case::accepted("bob", "hunter2", true)]
#[case::refused("bob", "secret", false)]
fn client_info_check_drops_the_credential_list(#[case] username: &str, #[case] password: &str, #[case] accepted: bool) {
    let mut acceptor = Acceptor::new(SecurityProtocol::SSL, DESKTOP_SIZE, Vec::new(), None);
    acceptor.set_credential_list(two_accounts());
    assert!(acceptor.__test_holds_credential_list());

    let result = client_info_logon_on(
        &mut acceptor,
        Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
            domain: None,
        },
    );

    assert_eq!(result.is_ok(), accepted, "{result:?}");
    assert!(!acceptor.__test_holds_credential_list());
}

/// Which framing a hand-driven CredSSP client puts its NTLM messages in.
#[derive(Clone, Copy, Debug)]
enum Wrapping {
    /// Bare NTLM, as the connector's client sends it.
    Bare,
    /// NTLM wrapped in SPNEGO, as mstsc sends it.
    Spnego,
}

enum HandClient {
    Bare(Box<CredsspSequence>),
    Spnego(Box<CredSspClient>),
}

impl HandClient {
    /// Returns the client and its first message.
    fn start(wrapping: Wrapping, username: &str, password: &str, public_key: &[u8]) -> (Self, Vec<u8>) {
        match wrapping {
            Wrapping::Bare => {
                let (client, message) = bare_credssp_client(username, password, SecurityProtocol::HYBRID, public_key);
                (Self::Bare(Box::new(client)), message)
            }
            Wrapping::Spnego => {
                let mut client = spnego_credssp_client(username, password, public_key);
                let message = spnego_credssp_message(&mut client, TsRequest::default());
                (Self::Spnego(Box::new(client)), message)
            }
        }
    }

    fn answer(&mut self, reply: &[u8]) -> Vec<u8> {
        match self {
            Self::Bare(client) => {
                let request = client.decode_server_message(reply).unwrap().unwrap();
                client_credssp_message(client, request)
            }
            Self::Spnego(client) => spnego_credssp_message(client, TsRequest::from_buffer(reply).unwrap()),
        }
    }
}

enum Exchange {
    Accepted,
    /// The server's last answer and the error its sequence ended on.
    Refused {
        reply: Vec<u8>,
        error: ConnectorError,
    },
}

/// Runs CredSSP between a client logging on as `username`/`password` and the acceptor's sequence for alice/secret,
/// outside the panic guard of `accept_credssp_with`.
fn hand_driven_credssp(
    wrapping: Wrapping,
    username: &str,
    password: &str,
    alteration: Alteration,
    require_ntlm_mic: bool,
) -> Exchange {
    let public_key = vec![0x42; 32];
    let identity = AuthIdentity {
        username: Username::new("alice", None).unwrap(),
        password: "secret".to_owned().into(),
    };
    let mut server = ironrdp_acceptor::credssp::CredsspSequence::init(
        &identity,
        "client.example.com".to_owned().into(),
        public_key.clone(),
        None,
    )
    .unwrap();
    if require_ntlm_mic {
        server.set_require_ntlm_mic(true);
    }
    let (mut client, mut message) = HandClient::start(wrapping, username, password, &public_key);

    let mut exchanged = Vec::new();
    loop {
        alteration.apply(&mut message, &exchanged);
        exchanged.push(message.clone());
        let request = match server.decode_client_message(&message) {
            Ok(request) => request.expect("the server reads every client message"),
            Err(error) => {
                return Exchange::Refused {
                    reply: Vec::new(),
                    error,
                };
            }
        };
        let result = {
            let mut generator = server.process_ts_request(request);
            let GeneratorState::Completed(result) = generator.start() else {
                panic!("NTLM should not make network requests");
            };
            result
        };
        let mut buf = WriteBuf::new();
        server.handle_process_result(result, &mut buf).unwrap();
        let reply = buf.filled().to_vec();
        match server.next_pdu_hint() {
            Err(error) => return Exchange::Refused { reply, error },
            Ok(None) => return Exchange::Accepted,
            Ok(Some(_)) => message = client.answer(&reply),
        }
        exchanged.push(reply);
    }
}

/// The sspi error kind somewhere in `error`'s source chain.
fn sspi_error_kind(error: &ConnectorError) -> Option<sspi::ErrorKind> {
    let error: &dyn core::error::Error = error;
    core::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref::<sspi::Error>())
        .map(|error| error.error_type)
}

/// The answer to a failed logon: a TsRequest that carries STATUS_LOGON_FAILURE and nothing else.
fn logon_failure_answer() -> Vec<u8> {
    let mut answer = Vec::new();
    TsRequest {
        error_code: Some(NStatusCode::LOGON_FAILURE),
        ..TsRequest::default()
    }
    .encode_ts_request(&mut answer)
    .unwrap();
    answer
}

fn edit_ts_request(message: &mut Vec<u8>, edit: impl FnOnce(&mut TsRequest)) {
    let mut request = TsRequest::from_buffer(message).unwrap();
    edit(&mut request);
    message.clear();
    request.encode_ts_request(message).unwrap();
}

/// Start of a bare NTLM NEGOTIATE: its Signature and a MessageType of 1 ([\[MS-NLMP\] 2.2.1.1] NEGOTIATE_MESSAGE).
///
/// [\[MS-NLMP\] 2.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/b34032e5-3aae-4bc6-84c3-c6d80eadf7f2
const NTLM_NEGOTIATE_HEADER: &[u8] = b"NTLMSSP\0\x01\0\0\0";

/// Start of an NTLM AUTHENTICATE: its Signature and a MessageType of 3 ([\[MS-NLMP\] 2.2.1.3] AUTHENTICATE_MESSAGE).
///
/// [\[MS-NLMP\] 2.2.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/033d32cc-88f9-4483-9bf2-b273055038ce
const NTLM_AUTHENTICATE_HEADER: &[u8] = b"NTLMSSP\0\x03\0\0\0";

/// The MIC of an AUTHENTICATE that carries a Version ([\[MS-NLMP\] 2.2.1.3]), as sspi's client sends it.
///
/// [\[MS-NLMP\] 2.2.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/033d32cc-88f9-4483-9bf2-b273055038ce
const NTLM_MIC: core::ops::Range<usize> = 72..88;

/// The MsvAvFlags in `token`, which sspi's client sends with the MIC bit alone ([\[MS-NLMP\] 2.2.2.1]).
///
/// [\[MS-NLMP\] 2.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/83f5e789-660d-4781-8491-5f8c6641f75e
fn av_flags_mut(token: &mut [u8]) -> Option<&mut [u8]> {
    const AV_FLAGS_WITH_MIC: &[u8] = &[6, 0, 4, 0, 2, 0, 0, 0];
    let pair = token
        .windows(AV_FLAGS_WITH_MIC.len())
        .position(|pair| pair == AV_FLAGS_WITH_MIC)?;
    Some(&mut token[pair + 4..pair + 8])
}

/// Sets the MsvAvFlags of a bare AUTHENTICATE from alice/secret and signs it again, as a client that sends `flags` does
/// ([\[MS-NLMP\] 3.1.5.1.2] and [3.3.2]).
///
/// The exported session key stays the same, so the client's later messages still match.
/// `exchanged` holds the NEGOTIATE and the CHALLENGE.
///
/// [\[MS-NLMP\] 3.1.5.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/c0250a97-2940-40c7-82fb-20d208c71e96
/// [3.3.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/5e550938-91d4-459f-b67d-75d70009e3f3
fn sign_with_av_flags(authenticate: &mut [u8], exchanged: &[Vec<u8>], flags: u32) {
    let [negotiate, challenge] = exchanged else {
        panic!("the AUTHENTICATE should follow the NEGOTIATE and the CHALLENGE");
    };
    let ntlm_message = |message: &[u8]| TsRequest::from_buffer(message).unwrap().nego_tokens.unwrap();
    let (negotiate, challenge) = (ntlm_message(negotiate), ntlm_message(challenge));

    // NTOWFv2, from the MD4 hash of "secret" in UTF-16.
    let nt_hash = hex::decode("878d8014606cda29677a44efa1353fc7").unwrap();
    let user: Vec<u8> = "ALICE".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let domain = authenticate[field(authenticate, 28)].to_vec();
    let response_key = hmac_md5(&nt_hash, &[&user, &domain]);

    let response = field(authenticate, 20);
    let proof = response.start..response.start + 16;
    let session_key = field(authenticate, 52);
    let old_key = hmac_md5(&response_key, &[&authenticate[proof.clone()]]);
    av_flags_mut(authenticate)
        .unwrap()
        .copy_from_slice(&flags.to_le_bytes());
    let new_proof = hmac_md5(
        &response_key,
        &[&challenge[24..32], &authenticate[proof.end..response.end]],
    );
    let new_key = hmac_md5(&response_key, &[&new_proof]);
    authenticate[proof].copy_from_slice(&new_proof);

    let session_key = &mut authenticate[session_key];
    Rc4::new_from_slice(&old_key).unwrap().apply_keystream(session_key);
    let exported_session_key = session_key.to_vec();
    Rc4::new_from_slice(&new_key).unwrap().apply_keystream(session_key);

    authenticate[NTLM_MIC].fill(0);
    let mic = hmac_md5(&exported_session_key, &[&negotiate, &challenge, authenticate]);
    authenticate[NTLM_MIC].copy_from_slice(&mic);
    return;

    fn hmac_md5(key: &[u8], parts: &[&[u8]]) -> [u8; 16] {
        let mut mac = Hmac::<Md5>::new_from_slice(key).unwrap();
        parts.iter().for_each(|part| mac.update(part));
        mac.finalize().into_bytes().into()
    }

    /// The payload field whose Len, MaxLen and BufferOffset start at `at`.
    fn field(message: &[u8], at: usize) -> core::ops::Range<usize> {
        let length = u16::from_le_bytes(message[at..at + 2].try_into().unwrap());
        let offset = u32::from_le_bytes(message[at + 4..at + 8].try_into().unwrap());
        let offset = usize::try_from(offset).unwrap();
        offset..offset + usize::from(length)
    }
}

/// A change to the client's messages, made before the server reads them.
#[derive(Clone, Copy, Debug, Default)]
enum Alteration {
    #[default]
    None,
    /// Cuts a bare NTLM NEGOTIATE to 12 bytes. An SPNEGO NegTokenInit stays whole.
    NegotiateCutTo12Bytes,
    /// Sets the MessageType of the NTLM AUTHENTICATE, bare or inside SPNEGO, to that of a NEGOTIATE.
    AuthenticateRetypedAsNegotiate,
    /// Clears the MIC bit of the MsvAvFlags in the AUTHENTICATE, bare or inside SPNEGO, without signing it again.
    MicBitCleared,
    /// Sends these MsvAvFlags in a bare AUTHENTICATE, signed for them.
    SignedAvFlags(u32),
    /// Like `SignedAvFlags`, with one bit of the MIC flipped.
    SignedAvFlagsWithWrongMic(u32),
    PublicKeyProofEmpty,
    PublicKeyProofCutTo15Bytes,
    PublicKeyProofAltered,
    CredentialsAltered,
}

impl Alteration {
    /// Rewrites a client message before the server reads it.
    /// Each alteration applies to the message that carries its field, which depends on the framing.
    /// `exchanged` holds the messages of both sides before it.
    fn apply(self, message: &mut Vec<u8>, exchanged: &[Vec<u8>]) {
        if matches!(self, Self::None) {
            return;
        }
        edit_ts_request(message, |request| match self {
            Self::None => {}
            Self::NegotiateCutTo12Bytes => {
                if let Some(token) = request
                    .nego_tokens
                    .as_mut()
                    .filter(|token| token.starts_with(NTLM_NEGOTIATE_HEADER))
                {
                    token.truncate(12);
                }
            }
            Self::AuthenticateRetypedAsNegotiate => {
                if let Some(token) = request.nego_tokens.as_mut()
                    && let Some(start) = token
                        .windows(NTLM_AUTHENTICATE_HEADER.len())
                        .position(|header| header == NTLM_AUTHENTICATE_HEADER)
                {
                    token[start + 8] = 1;
                }
            }
            Self::MicBitCleared => {
                if let Some(flags) = request.nego_tokens.as_deref_mut().and_then(av_flags_mut) {
                    flags[0] = 0;
                }
            }
            Self::SignedAvFlags(flags) | Self::SignedAvFlagsWithWrongMic(flags) => {
                if let Some(token) = request
                    .nego_tokens
                    .as_mut()
                    .filter(|token| token.starts_with(NTLM_AUTHENTICATE_HEADER))
                {
                    sign_with_av_flags(token, exchanged, flags);
                    if matches!(self, Self::SignedAvFlagsWithWrongMic(_)) {
                        token[NTLM_MIC.start] ^= 1;
                    }
                }
            }
            Self::PublicKeyProofEmpty => request.pub_key_auth.iter_mut().for_each(Vec::clear),
            Self::PublicKeyProofCutTo15Bytes => request.pub_key_auth.iter_mut().for_each(|proof| proof.truncate(15)),
            Self::PublicKeyProofAltered => {
                if let Some(byte) = request.pub_key_auth.as_mut().and_then(|proof| proof.last_mut()) {
                    *byte ^= 1;
                }
            }
            Self::CredentialsAltered => {
                if let Some(byte) = request
                    .auth_info
                    .as_mut()
                    .and_then(|credentials| credentials.last_mut())
                {
                    *byte ^= 1;
                }
            }
        });
    }
}

/// Once the client has sent its NTLM AUTHENTICATE, every failure gets the same answer, so that it tells neither
/// whether the account exists nor which check refused the logon. The server's own error keeps the reason.
#[rstest::rstest]
#[case::wrong_password(Wrapping::Bare, "alice", "wrong", Alteration::None, sspi::ErrorKind::LogonDenied)]
#[case::unknown_user(Wrapping::Bare, "bob", "secret", Alteration::None, sspi::ErrorKind::LogonDenied)]
#[case::spnego_wrong_password(Wrapping::Spnego, "alice", "wrong", Alteration::None, sspi::ErrorKind::LogonDenied)]
#[case::spnego_unknown_user(Wrapping::Spnego, "bob", "secret", Alteration::None, sspi::ErrorKind::NoCredentials)]
// oracle: mutant the acceptor's refusal of a pubKeyAuth shorter than a message signature dropped, or giving another kind than InvalidToken
#[case::public_key_proof_empty(
    Wrapping::Bare,
    "alice",
    "secret",
    Alteration::PublicKeyProofEmpty,
    sspi::ErrorKind::InvalidToken
)]
// oracle: regression Devolutions/sspi-rs#834 (sspi panicked on a pubKeyAuth shorter than a message signature)
// oracle: mutant the acceptor's refusal of a pubKeyAuth shorter than a message signature dropped, or giving another kind than InvalidToken
#[case::public_key_proof_shorter_than_a_signature(
    Wrapping::Bare,
    "alice",
    "secret",
    Alteration::PublicKeyProofCutTo15Bytes,
    sspi::ErrorKind::InvalidToken
)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/ntlm/mod.rs (decrypt_message fails in check_signature with MessageAltered when a sealed message does not verify)
#[case::public_key_proof_altered(
    Wrapping::Bare,
    "alice",
    "secret",
    Alteration::PublicKeyProofAltered,
    sspi::ErrorKind::MessageAltered
)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/ntlm/mod.rs (decrypt_message fails in check_signature with MessageAltered when a sealed message does not verify)
#[case::credentials_altered(
    Wrapping::Bare,
    "alice",
    "secret",
    Alteration::CredentialsAltered,
    sspi::ErrorKind::MessageAltered
)]
// oracle: mutant the acceptor's refusal of a pubKeyAuth shorter than a message signature dropped, or giving another kind than InvalidToken
#[case::spnego_public_key_proof_empty(
    Wrapping::Spnego,
    "alice",
    "secret",
    Alteration::PublicKeyProofEmpty,
    sspi::ErrorKind::InvalidToken
)]
// oracle: regression Devolutions/sspi-rs#834 (sspi panicked on a pubKeyAuth shorter than a message signature)
// oracle: mutant the acceptor's refusal of a pubKeyAuth shorter than a message signature dropped, or giving another kind than InvalidToken
#[case::spnego_public_key_proof_shorter_than_a_signature(
    Wrapping::Spnego,
    "alice",
    "secret",
    Alteration::PublicKeyProofCutTo15Bytes,
    sspi::ErrorKind::InvalidToken
)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/negotiate/mod.rs (decrypt_message goes to NTLM) and Devolutions/sspi-rs@53467dabcd4c:src/ntlm/mod.rs (decrypt_message fails in check_signature with MessageAltered when a sealed message does not verify)
#[case::spnego_public_key_proof_altered(
    Wrapping::Spnego,
    "alice",
    "secret",
    Alteration::PublicKeyProofAltered,
    sspi::ErrorKind::MessageAltered
)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/negotiate/mod.rs (decrypt_message goes to NTLM) and Devolutions/sspi-rs@53467dabcd4c:src/ntlm/mod.rs (decrypt_message fails in check_signature with MessageAltered when a sealed message does not verify)
#[case::spnego_credentials_altered(
    Wrapping::Spnego,
    "alice",
    "secret",
    Alteration::CredentialsAltered,
    sspi::ErrorKind::MessageAltered
)]
fn credssp_answers_every_failure_after_the_authenticate_alike(
    #[case] wrapping: Wrapping,
    #[case] username: &str,
    #[case] password: &str,
    #[case] alteration: Alteration,
    #[case] reason: sspi::ErrorKind,
) {
    let Exchange::Refused { reply, error } = hand_driven_credssp(wrapping, username, password, alteration, false)
    else {
        panic!("the logon should fail");
    };

    // oracle: spec MS-CSSP §2.2.1 and MS-ERREF §2.3.1: errorCode carries STATUS_LOGON_FAILURE for bad authentication information.
    assert_eq!(
        TsRequest::from_buffer(&reply).unwrap().error_code,
        Some(NStatusCode::LOGON_FAILURE)
    );
    // oracle: mutant an answer that echoes the client's tokens or says which check refused the logon.
    assert_eq!(reply, logon_failure_answer());
    // oracle: mutant answering every failure alike and losing the server's reason with it.
    assert_eq!(sspi_error_kind(&error), Some(reason));
}

/// A failure before the client's NTLM AUTHENTICATE keeps the answer it had before.
/// A token whose MessageType is not AUTHENTICATE is no AUTHENTICATE, bare or as the responseToken of a NegTokenResp.
#[rstest::rstest]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/ntlm/messages/server/negotiate.rs (read_header reads NegotiateFlags past the 12 bytes) and Devolutions/sspi-rs@53467dabcd4c:src/lib.rs (From<io::Error> gives InternalError)
#[case::negotiate_cut_to_12_bytes(Wrapping::Bare, Alteration::NegotiateCutTo12Bytes, sspi::ErrorKind::InternalError)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/ntlm/messages/mod.rs (read_ntlm_header refuses an unexpected MessageType with InvalidToken)
#[case::authenticate_retyped_as_negotiate(
    Wrapping::Bare,
    Alteration::AuthenticateRetypedAsNegotiate,
    sspi::ErrorKind::InvalidToken
)]
// oracle: reference Devolutions/sspi-rs@53467dabcd4c:src/negotiate/server.rs (the responseToken goes to NTLM) and Devolutions/sspi-rs@53467dabcd4c:src/ntlm/messages/mod.rs (read_ntlm_header refuses an unexpected MessageType with InvalidToken)
#[case::spnego_authenticate_retyped_as_negotiate(
    Wrapping::Spnego,
    Alteration::AuthenticateRetypedAsNegotiate,
    sspi::ErrorKind::InvalidToken
)]
fn credssp_answers_a_failure_before_the_authenticate_as_before(
    #[case] wrapping: Wrapping,
    #[case] alteration: Alteration,
    #[case] reason: sspi::ErrorKind,
) {
    let Exchange::Refused { reply, error } = hand_driven_credssp(wrapping, "alice", "secret", alteration, false) else {
        panic!("the logon should fail");
    };

    // oracle: mutant a message other than the AUTHENTICATE taken for it.
    assert_ne!(reply, logon_failure_answer());
    // oracle: mutant a failure that loses the server's reason.
    assert_eq!(sspi_error_kind(&error), Some(reason));
}

/// A negoToken that panics the parser counts as the AUTHENTICATE, so the failure it leads to gets the uniform answer.
/// A request without a negoToken never reaches the parser.
// The parser has no known panicking input, so the test hands the guard one that panics.
#[test]
fn credssp_takes_a_token_that_panics_the_parser_for_the_authenticate() {
    // oracle: mutant a panicking parser taken for a message before the AUTHENTICATE, whose failure then tells the client more.
    assert!(ironrdp_acceptor::credssp::__test_counts_as_authenticate(
        Some(b"NTLMSSP\0"),
        |_| panic!("the parser panics")
    ));
    // oracle: mutant a request without a negoToken, such as the one carrying authInfo, handed to the parser or taken for the AUTHENTICATE.
    assert!(!ironrdp_acceptor::credssp::__test_counts_as_authenticate(
        None,
        |_| panic!("the parser panics")
    ));
}

/// The right password over either framing still logs on.
/// An SPNEGO exchange carries no bare NEGOTIATE, so the NEGOTIATE cut leaves it whole.
#[rstest::rstest]
#[case::bare(Wrapping::Bare, Alteration::None)]
#[case::spnego(Wrapping::Spnego, Alteration::None)]
// oracle: mutant the NEGOTIATE cut applied to an SPNEGO NegTokenInit, which the bare case before the AUTHENTICATE would not notice.
#[case::spnego_with_the_bare_negotiate_cut(Wrapping::Spnego, Alteration::NegotiateCutTo12Bytes)]
// oracle: mutant requiring the MIC by default.
#[case::without_a_mic(Wrapping::Bare, Alteration::SignedAvFlags(0))]
fn credssp_accepts_the_right_password_by_hand(#[case] wrapping: Wrapping, #[case] alteration: Alteration) {
    // oracle: mutant a hand-driven harness that refuses every logon, which the refusal cases above would not notice.
    assert!(matches!(
        hand_driven_credssp(wrapping, "alice", "secret", alteration, false),
        Exchange::Accepted
    ));
}

/// The other bits of MsvAvFlags, 0x1 for constrained authentication and 0x4 for an SPN from an untrusted source, may
/// come with the MIC bit 0x2.
// oracle: spec MS-NLMP §2.2.2.1 (0x2 alone says that the client provides a MIC)
#[rstest::rstest]
#[case::bare(Wrapping::Bare, Alteration::None)]
#[case::spnego(Wrapping::Spnego, Alteration::None)]
#[case::constrained(Wrapping::Bare, Alteration::SignedAvFlags(0x3))]
#[case::untrusted_spn(Wrapping::Bare, Alteration::SignedAvFlags(0x6))]
#[case::constrained_and_untrusted_spn(Wrapping::Bare, Alteration::SignedAvFlags(0x7))]
fn a_client_with_a_mic_logs_on_when_the_mic_is_required(#[case] wrapping: Wrapping, #[case] alteration: Alteration) {
    assert!(matches!(
        hand_driven_credssp(wrapping, "alice", "secret", alteration, true),
        Exchange::Accepted
    ));
}

/// The right password does not help a client without a MIC, or with a wrong one.
///
/// sspi refuses a wrong MIC with `LogonDenied`, so `InvalidToken` shows that the acceptor refused the message itself.
#[rstest::rstest]
// oracle: spec MS-NLMP §2.2.2.1 (0x2 alone says that the client provides a MIC)
#[case::no_mic(Wrapping::Bare, Alteration::SignedAvFlags(0), sspi::ErrorKind::InvalidToken)]
#[case::no_mic_but_other_flags(Wrapping::Bare, Alteration::SignedAvFlags(0x5), sspi::ErrorKind::InvalidToken)]
#[case::spnego_no_mic(Wrapping::Spnego, Alteration::MicBitCleared, sspi::ErrorKind::InvalidToken)]
// oracle: spec MS-NLMP §3.2.5.1.2 (the server checks the MIC that the client provides)
#[case::wrong_mic(
    Wrapping::Bare,
    Alteration::SignedAvFlagsWithWrongMic(0x2),
    sspi::ErrorKind::LogonDenied
)]
#[case::wrong_mic_and_other_flags(
    Wrapping::Bare,
    Alteration::SignedAvFlagsWithWrongMic(0x7),
    sspi::ErrorKind::LogonDenied
)]
fn a_client_without_a_valid_mic_is_refused_when_the_mic_is_required(
    #[case] wrapping: Wrapping,
    #[case] alteration: Alteration,
    #[case] reason: sspi::ErrorKind,
) {
    let Exchange::Refused { reply, error } = hand_driven_credssp(wrapping, "alice", "secret", alteration, true) else {
        panic!("the logon should fail");
    };

    // oracle: mutant an answer that says which check refused the logon.
    assert_eq!(reply, logon_failure_answer());
    // oracle: mutant leaving a message without a MIC to sspi, which the reply alone would not notice.
    assert_eq!(sspi_error_kind(&error), Some(reason));
}

/// The acceptor hands its setting to the CredSSP exchange it runs.
/// Clearing the MIC bit breaks the client's proof of the password too, so the logon fails either way, and the reason
/// shows who refused it.
#[rstest::rstest]
// oracle: mutant dropping the acceptor's setting on the way to the CredSSP sequence.
#[case::required(true, sspi::ErrorKind::InvalidToken)]
// oracle: mutant requiring the MIC by default.
#[case::by_default(false, sspi::ErrorKind::LogonDenied)]
#[tokio::test]
async fn the_acceptor_passes_the_mic_requirement_to_credssp(#[case] require: bool, #[case] reason: sspi::ErrorKind) {
    let protocol = SecurityProtocol::HYBRID;
    let mut acceptor = negotiated_acceptor(protocol);
    if require {
        acceptor.set_require_ntlm_mic(true);
    }
    let public_key = vec![0x42; 32];
    let (client, first_message) = bare_credssp_client("alice", "secret", protocol, &public_key);
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        credssp_client: Some(client),
        alteration: Alteration::MicBitCleared,
        ..HandshakeStream::default()
    });

    let error = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut SetupHandler::default(),
    )
    .await
    .unwrap_err();

    assert_eq!(sspi_error_kind(&error), Some(reason));
}

/// An embedder that runs CredSSP itself hands the acceptor the user it authenticated. That user reaches the setup
/// handler as delegated CredSSP credentials, and the Client Info PDU, which carries other credentials, does not
/// replace it.
// oracle: mutant dropping the given credentials, or tagging them with the ClientInfo origin
#[rstest::rstest]
#[tokio::test]
async fn credssp_run_by_the_embedder_hands_its_user_to_the_handler(
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor_expecting(protocol, None);
    let user = Credentials {
        username: "alice".to_owned(),
        password: String::new(),
        domain: Some("CORP".to_owned()),
    };
    acceptor.mark_credssp_as_done_with_credentials(user.clone());
    // Stop the handshake once the credentials are handled, at the capability exchange.
    let mut handler = SetupHandler {
        reject_capabilities: true,
        ..SetupHandler::default()
    };
    let framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: post_credssp_messages(None),
        ..HandshakeStream::default()
    });

    let error = accept_finalize_with(framed, &mut acceptor, &mut handler)
        .await
        .err()
        .expect("the handler stops the handshake at the capability exchange");

    assert!(error.to_string().contains("test capability rejection"), "{error}");
    assert_eq!(handler.received.len(), 1);
    let received = &handler.received[0];
    assert_eq!(received.origin, ironrdp_acceptor::CredentialOrigin::CredSspDelegated);
    assert_eq!(received.credentials, user);
}

/// The user an embedder-run CredSSP authenticated stays out of `AcceptorResult::credentials`, which holds Client Info
/// credentials only, so the result never carries a delegated password.
// oracle: mutant handing delegated CredSSP credentials out in the acceptor result
#[rstest::rstest]
fn delegated_user_stays_out_of_the_acceptor_result(
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor_expecting(protocol, None);
    acceptor.mark_credssp_as_done_with_credentials(Credentials {
        username: "alice".to_owned(),
        password: "secret".to_owned(),
        domain: Some("CORP".to_owned()),
    });
    for message in post_credssp_messages(None) {
        while acceptor.next_pdu_hint().is_none() {
            acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
        }
        acceptor.step(&message, None, &mut WriteBuf::new()).unwrap();
    }
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping

    let result = result_after_activation(&mut acceptor, 1002, 1003);

    assert_eq!(result.credentials, None);
}

/// An embedder that runs CredSSP itself never reaches the acceptor's CredSSP, so marking it done drops the list.
#[rstest::rstest]
#[case::without_user(|acceptor: &mut Acceptor| acceptor.mark_credssp_as_done())]
#[case::with_user(|acceptor: &mut Acceptor| acceptor.mark_credssp_as_done_with_credentials(two_accounts().remove(0)))]
fn credssp_marked_done_drops_the_credential_list(
    #[case] mark_done: fn(&mut Acceptor),
    #[values(SecurityProtocol::HYBRID, SecurityProtocol::HYBRID_EX)] protocol: SecurityProtocol,
) {
    let mut acceptor = negotiated_acceptor_expecting(protocol, None);
    acceptor.set_credential_list(two_accounts());
    assert!(acceptor.should_perform_credssp());

    mark_done(&mut acceptor);

    assert!(!acceptor.__test_holds_credential_list());
}

/// The server Demand Active carries `RDP` as its source descriptor, as the FreeRDP
/// server does; some clients (Jump Desktop) refuse an empty one.
#[test]
fn demand_active_uses_rdp_source_descriptor() {
    let mut acceptor = multitransport_acceptor(None);
    drive_to_secure_settings_exchange(&mut acceptor, client_gcc_with_message_channel_and_multitransport(None));

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap(); // CapabilitiesSendServer: sends Demand Active

    let indication = mcs::decode_send_data_indication(output.filled()).unwrap();
    let ShareControlPdu::ServerDemandActive(demand_active) = decode_share_control(indication).unwrap().pdu else {
        panic!("expected a Server Demand Active PDU");
    };
    assert_eq!(demand_active.pdu.source_descriptor, "RDP");
}

// oracle: regression Devolutions/IronRDP#1325 (stepping an acceptor after a failed step panicked instead of returning
// an error, https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_a_failed_acceptor_returns_an_error() {
    let mut acceptor = multitransport_acceptor(None);
    acceptor
        .step(b"not a connection request", None, &mut WriteBuf::new())
        .unwrap_err();

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap_err();
}

// oracle: regression Devolutions/IronRDP#1325 (stepping an accepted acceptor panicked instead of returning an error,
// and after its result was taken, https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_an_accepted_acceptor_returns_an_error() {
    let mut acceptor = accept(None);

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap_err();
    // oracle: mutant the Accepted arm of `Acceptor::step` not putting the state back, losing the accepted result
    assert!(acceptor.get_result().is_some());

    // Taking the result leaves the acceptor consumed, and a step then errors as after a failed step.
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap_err();
}

// oracle: regression Devolutions/IronRDP#1325 (the fix of the reported acceptor panic was requested to cover
// channel_connection.rs, whose sequence reached the same unreachable!() after a failed step,
// https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_a_failed_channel_connection_returns_an_error() {
    let mut sequence = ChannelConnectionSequence::skip_channel_join(USER_CHANNEL_ID);
    sequence
        .step(b"not an erect domain request", None, &mut WriteBuf::new())
        .unwrap_err();

    sequence.step(&[], None, &mut WriteBuf::new()).unwrap_err();
}

// oracle: regression Devolutions/IronRDP#1325 (the fix of the reported acceptor panic was requested to cover
// channel_connection.rs, whose sequence reached the same unreachable!() once every channel was joined,
// https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_a_finished_channel_connection_returns_an_error() {
    // A channel connection that skips the channel joins ends with the Attach User Confirm.
    let mut sequence = ChannelConnectionSequence::skip_channel_join(USER_CHANNEL_ID);
    let erect_domain = encode_vec(&X224(mcs::ErectDomainPdu {
        sub_height: 0,
        sub_interval: 0,
    }))
    .unwrap();
    sequence.step(&erect_domain, None, &mut WriteBuf::new()).unwrap();
    let attach_user = encode_vec(&X224(mcs::AttachUserRequest)).unwrap();
    sequence.step(&attach_user, None, &mut WriteBuf::new()).unwrap();
    sequence.step(&[], None, &mut WriteBuf::new()).unwrap(); // Attach User Confirm
    assert!(sequence.is_done());

    sequence.step(&[], None, &mut WriteBuf::new()).unwrap_err();
    // oracle: mutant the AllJoined arm of `ChannelConnectionSequence::step` not putting the state back
    assert!(sequence.is_done());
}

// oracle: regression Devolutions/IronRDP#1325 (the fix of the reported acceptor panic was requested to cover
// finalization.rs, whose sequence reached the same unreachable!() once it finished,
// https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_a_finished_finalization_returns_an_error() {
    // The client's four PDUs and the server's four answers finish the finalization.
    let mut sequence = FinalizationSequence::new(USER_CHANNEL_ID, IO_CHANNEL_ID);
    finish_finalization(&mut sequence, USER_CHANNEL_ID, IO_CHANNEL_ID);
    assert!(sequence.is_done());

    sequence.step(&[], None, &mut WriteBuf::new()).unwrap_err();
    let vc_frame = encode_send_data_request(USER_CHANNEL_ID, IO_CHANNEL_ID + 1, b"vc");
    // oracle: mutant buffering non-I/O-channel frames after finalization has already finished.
    sequence.step(&vc_frame, None, &mut WriteBuf::new()).unwrap_err();
    // oracle: mutant the Finished arm of `FinalizationSequence::step` not putting the state back
    assert!(sequence.is_done());
}

// oracle: regression Devolutions/IronRDP#1325 (the fix of the reported acceptor panic was requested to cover
// finalization.rs, whose sequence reached the same unreachable!() after a failed step,
// https://github.com/Devolutions/IronRDP/issues/1325#issuecomment-6052032954)
#[test]
fn stepping_a_failed_finalization_returns_an_error() {
    // The Synchronize and Control Cooperate states ignore what they read, so the Request Control state is the first
    // that a bad PDU fails.
    let mut sequence = FinalizationSequence::new(USER_CHANNEL_ID, IO_CHANNEL_ID);
    send_client_finalization_pdus(
        &mut sequence,
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        client_finalization_pdus().into_iter().take(2),
    );
    sequence
        .step(b"not a request control PDU", None, &mut WriteBuf::new())
        .unwrap_err();

    sequence.step(&[], None, &mut WriteBuf::new()).unwrap_err();
    let vc_frame = encode_send_data_request(USER_CHANNEL_ID, IO_CHANNEL_ID + 1, b"vc");
    // oracle: mutant buffering non-I/O-channel frames after finalization has already failed.
    sequence.step(&vc_frame, None, &mut WriteBuf::new()).unwrap_err();
}

/// A Slow-Path and a Fast-Path input frame, as a client sends them once it has sent its Confirm Active PDU.
fn client_input_frames() -> [Vec<u8>; 2] {
    let slow_path = ShareDataPdu::Input(InputEventPdu(vec![InputEvent::ScanCode(ScanCodePdu {
        flags: ScanCodeFlags::DOWN,
        key_code: 0x1e,
    })]));
    let fast_path = FastPathInput::single(FastPathInputEvent::KeyboardEvent(FastPathKeyboardFlags::empty(), 0x30));
    [
        encode_send_data_request(USER_CHANNEL_ID, IO_CHANNEL_ID, &encode_client_share_data(slow_path)),
        encode_vec(&fast_path).unwrap(),
    ]
}

// oracle: spec MS-RDPBCGR §1.3.1.1 (once the client has sent its Confirm Active PDU, it can start sending input)
// oracle: mutant waiting state that takes an input frame for the finalization PDU it waits for, which then shifts every
// later PDU by one state and leaves the input out of the result
#[rstest::rstest]
#[case::wait_synchronize(0)]
#[case::wait_control_cooperate(1)]
#[case::wait_request_control(2)]
#[case::wait_font_list(3)]
fn client_input_during_finalization_is_kept_without_taking_the_place_of_a_pdu(#[case] finalization_pdus_before: usize) {
    for input in client_input_frames() {
        let mut sequence = FinalizationSequence::new(USER_CHANNEL_ID, IO_CHANNEL_ID);
        send_client_finalization_pdus(
            &mut sequence,
            USER_CHANNEL_ID,
            IO_CHANNEL_ID,
            client_finalization_pdus().into_iter().take(finalization_pdus_before),
        );
        sequence.step(&input, None, &mut WriteBuf::new()).unwrap();

        send_client_finalization_pdus(
            &mut sequence,
            USER_CHANNEL_ID,
            IO_CHANNEL_ID,
            client_finalization_pdus().into_iter().skip(finalization_pdus_before),
        );
        for _ in 0..4 {
            sequence.step(&[], None, &mut WriteBuf::new()).unwrap();
        }
        assert!(sequence.is_done());
        assert_eq!(sequence.into_input_events(), vec![input]);
    }
}

// oracle: mutant waiting state that hints at X224 frames only, so that the driver reads a Fast-Path input frame and
// drops it before the sequence sees it
#[rstest::rstest]
#[case::wait_synchronize(0)]
#[case::wait_control_cooperate(1)]
#[case::wait_request_control(2)]
#[case::wait_font_list(3)]
fn finalization_reads_both_frame_kinds_in_every_state_that_waits_for_the_client(
    #[case] finalization_pdus_before: usize,
) {
    let mut sequence = FinalizationSequence::new(USER_CHANNEL_ID, IO_CHANNEL_ID);
    send_client_finalization_pdus(
        &mut sequence,
        USER_CHANNEL_ID,
        IO_CHANNEL_ID,
        client_finalization_pdus().into_iter().take(finalization_pdus_before),
    );
    let hint = sequence
        .next_pdu_hint()
        .expect("a state that waits for the client has a hint");

    for frame in client_input_frames() {
        assert_eq!(hint.find_size(&frame).unwrap(), Some((true, frame.len())));
    }
}

// oracle: spec MS-RDPBCGR §1.3.1.1 (once the client has sent its Confirm Active PDU, it can start sending input)
#[test]
fn client_input_during_finalization_reaches_the_acceptor_result_in_order() {
    let mut acceptor = Acceptor::new(SecurityProtocol::SSL, DESKTOP_SIZE, Vec::new(), None);
    let (user_channel_id, io_channel_id, ..) =
        drive_to_secure_settings_exchange(&mut acceptor, CLIENT_GCC_WITHOUT_OPTIONAL_FIELDS.clone());
    for _ in 0..3 {
        acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // Licensing, Multitransport, Capabilities send
    }
    let confirm_active = encode_send_data_request(user_channel_id, io_channel_id, &CLIENT_DEMAND_ACTIVE_PDU_BUFFER);
    acceptor.step(&confirm_active, None, &mut WriteBuf::new()).unwrap();

    // The input arrives between the finalization PDUs, as the client sent it.
    let [slow_path, fast_path] = client_input_frames();
    let [synchronize, cooperate, request_control, font_list] = client_finalization_pdus()
        .map(|pdu| encode_send_data_request(user_channel_id, io_channel_id, &encode_client_share_data(pdu)));
    for frame in [
        &slow_path,
        &synchronize,
        &fast_path,
        &cooperate,
        &request_control,
        &font_list,
    ] {
        acceptor.step(frame, None, &mut WriteBuf::new()).unwrap();
    }
    for _ in 0..4 {
        acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    }

    assert_eq!(acceptor.state().name(), "Connected");
    assert_eq!(
        acceptor
            .get_result()
            .expect("a connected acceptor has a result")
            .input_events,
        vec![slow_path, fast_path]
    );
}

fn one_primary() -> Monitor {
    Monitor {
        left: 0,
        top: 0,
        right: i32::from(DESKTOP_SIZE.width) - 1,
        bottom: i32::from(DESKTOP_SIZE.height) - 1,
        flags: MonitorFlags::PRIMARY,
    }
}

pub(super) fn dual_monitors() -> Vec<Monitor> {
    vec![
        Monitor {
            left: -800,
            top: -120,
            right: -1,
            bottom: 479,
            flags: MonitorFlags::empty(),
        },
        Monitor {
            left: 0,
            top: 0,
            right: 1119,
            bottom: 959,
            flags: MonitorFlags::PRIMARY,
        },
    ]
}

fn advertised_monitors(acceptor: &mut Acceptor, monitors: Option<Vec<Monitor>>) -> (u16, u16, Vec<Monitor>) {
    let mut client_blocks = client_blocks_with_monitors(monitors);
    client_blocks.core.desktop_width = DESKTOP_SIZE.width;
    client_blocks.core.desktop_height = DESKTOP_SIZE.height;
    client_blocks
        .core
        .optional_data
        .early_capability_flags
        .get_or_insert_with(ClientEarlyCapabilityFlags::empty)
        .insert(ClientEarlyCapabilityFlags::SUPPORT_MONITOR_LAYOUT_PDU);
    let (user, io, ..) = drive_to_secure_settings_exchange(acceptor, client_blocks);

    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // LicensingExchange
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // MultitransportBootstrapping
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap(); // CapabilitiesSendServer: sends Demand Active
    let mut output = WriteBuf::new();
    acceptor.step(&[], None, &mut output).unwrap(); // MonitorLayoutSend

    let indication = mcs::decode_send_data_indication(output.filled()).unwrap();
    let share_control = decode_share_control(indication).unwrap();
    let ShareControlPdu::Data(ShareDataHeader {
        share_data_pdu: ShareDataPdu::MonitorLayout(layout),
        ..
    }) = share_control.pdu
    else {
        panic!("expected a Monitor Layout PDU");
    };
    // oracle: spec MS-RDPBCGR §2.2.12.1 (the pduSource field of the Monitor Layout PDU MUST be set to zero)
    assert_eq!(share_control.pdu_source, 0);
    (user, io, layout.monitors)
}

// oracle: mutant a server that does not honor the client layout announces the client's two monitors.
#[test]
fn monitor_layout_defaults_to_one_primary() {
    let (_, _, monitors) = advertised_monitors(&mut tls_acceptor(), Some(dual_monitors()));
    assert_eq!(monitors, [one_primary()]);
}

// oracle: mutant honoring client monitor layouts announces zero monitors when the client omitted Client Monitor Data.
#[test]
fn monitor_layout_falls_back_to_one_primary_without_client_monitor_data() {
    let mut acceptor = tls_acceptor();
    acceptor.set_honor_client_monitor_layout(true);
    let (_, _, monitors) = advertised_monitors(&mut acceptor, None);
    assert_eq!(monitors, [one_primary()]);
}

// oracle: spec MS-RDPBCGR §2.2.12.1 and §2.2.1.3.6.1 (the session's monitors in primary-relative coordinates).
#[test]
fn monitor_layout_preserves_the_accepted_desktop() {
    let mut acceptor = Acceptor::new(
        SecurityProtocol::SSL,
        DesktopSize {
            width: 1280,
            height: 720,
        },
        Vec::new(),
        None,
    );
    acceptor.set_honor_client_desktop_size(Some(DESKTOP_SIZE));
    acceptor.set_honor_client_monitor_layout(true);
    let (_, _, monitors) = advertised_monitors(&mut acceptor, Some(dual_monitors()));
    assert_eq!(monitors, dual_monitors());
}

// oracle: spec MS-RDPEDISP §3.1.5.2 (monitors adjacent only at a corner are valid).
#[test]
fn monitor_layout_accepts_corner_adjacent_monitors() {
    let mut acceptor = tls_acceptor();
    acceptor.set_honor_client_monitor_layout(true);
    let corner_adjacent = vec![
        Monitor {
            left: -800,
            top: -120,
            right: -1,
            bottom: -1,
            flags: MonitorFlags::empty(),
        },
        Monitor {
            left: 0,
            top: 0,
            right: 1119,
            bottom: 959,
            flags: MonitorFlags::PRIMARY,
        },
    ];
    let (_, _, monitors) = advertised_monitors(&mut acceptor, Some(corner_adjacent.clone()));
    assert_eq!(monitors, corner_adjacent);
}

// oracle: mutant a reactivation replays the GCC layout after a live layout change, or replaces it with one primary.
#[test]
fn monitor_layout_is_not_replayed_on_reactivation() {
    let mut acceptor = tls_acceptor();
    acceptor.set_honor_client_monitor_layout(true);
    let (user, io, _) = advertised_monitors(&mut acceptor, Some(dual_monitors()));
    complete_activation(&mut acceptor, user, io);
    let mut reactivation = Acceptor::new_deactivation_reactivation(acceptor, DESKTOP_SIZE).unwrap();

    // Stepping CapabilitiesSendServer emits Demand Active and skips MonitorLayoutSend directly.
    let mut output = WriteBuf::new();
    reactivation.step(&[], None, &mut output).unwrap();
    let indication = mcs::decode_send_data_indication(output.filled()).unwrap();
    let share_control = decode_share_control(indication).unwrap();
    assert!(matches!(share_control.pdu, ShareControlPdu::ServerDemandActive(_)));
    assert_eq!(reactivation.state().name(), "CapabilitiesWaitConfirm");

    complete_activation(&mut reactivation, user, io);
    let result = reactivation.get_result().expect("a connected acceptor has a result");
    assert_eq!(result.client_monitors, dual_monitors());
}

#[rstest::rstest]
// oracle: spec MS-RDPBCGR §2.2.1.3.6 (the minimum virtual desktop is 200 x 200 pixels).
#[case::empty(Vec::clear)]
// oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (one primary monitor whose upper-left corner is (0, 0)).
#[case::no_primary(|m: &mut Vec<Monitor>| m[1].flags = MonitorFlags::empty())]
// oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (only one monitor may carry TS_MONITOR_PRIMARY).
#[case::two_primaries(|m: &mut Vec<Monitor>| m[0].flags = MonitorFlags::PRIMARY)]
// oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (the primary monitor upper-left corner MUST be (0, 0)).
#[case::displaced_primary(|m: &mut Vec<Monitor>| m[1].top = 1)]
// oracle: spec MS-RDPEDISP §3.1.5.2 (monitors must not overlap).
#[case::overlap(|m: &mut Vec<Monitor>| m[0].right = 0)]
// oracle: spec MS-RDPEDISP §3.1.5.2 (each monitor must be adjacent to another, even at a corner).
#[case::gap(|m: &mut Vec<Monitor>| m[0].right = -2)]
// oracle: spec MS-RDPBCGR §2.2.1.3.6.1 (inclusive edges require right >= left and bottom >= top).
#[case::inverted(|m: &mut Vec<Monitor>| m[0].bottom = -121)]
// oracle: mutant announcing monitors whose inclusive bounding height exceeds the negotiated desktop.
#[case::too_tall(|m: &mut Vec<Monitor>| m[0].top = -121)]
// oracle: mutant announcing monitors whose inclusive bounding width falls short of the negotiated desktop.
#[case::too_narrow(|m: &mut Vec<Monitor>| m[0].left = -799)]
// oracle: mutant subtracting signed i32 monitor edges without widening before computing spans.
#[case::extreme_coordinate(|m: &mut Vec<Monitor>| m[0].left = i32::MIN)]
fn monitor_layout_rejects_invalid_geometry(#[case] change: fn(&mut Vec<Monitor>)) {
    let mut monitors = dual_monitors();
    change(&mut monitors);
    assert_layout_rejected(monitors, DESKTOP_SIZE);
}

// oracle: mutant validating the monitors against the client's request before applying the operator ceiling.
#[test]
fn monitor_layout_cannot_exceed_the_clamped_desktop() {
    assert_layout_rejected(
        dual_monitors(),
        DesktopSize {
            width: 1600,
            height: 1080,
        },
    );
}

fn assert_layout_rejected(monitors: Vec<Monitor>, maximum: DesktopSize) {
    let mut acceptor = tls_acceptor();
    acceptor.set_honor_client_desktop_size(Some(maximum));
    acceptor.set_honor_client_monitor_layout(true);
    connection_confirm_flags(&mut acceptor);
    acceptor.mark_security_upgrade_as_done();
    let mut blocks = client_blocks_with_monitors(Some(monitors));
    blocks.core.desktop_width = DESKTOP_SIZE.width;
    blocks.core.desktop_height = DESKTOP_SIZE.height;
    let mut request = WriteBuf::new();
    encode_x224_packet(&ConnectInitial::with_gcc_blocks(blocks).unwrap(), &mut request).unwrap();
    acceptor.step(request.filled(), None, &mut WriteBuf::new()).unwrap_err();
}

async fn accept_spnego_credssp(
    protocol: SecurityProtocol,
    username: &str,
    password: &str,
) -> (ConnectorResult<()>, SetupHandler, Vec<Vec<u8>>) {
    accept_spnego_credssp_with(negotiated_acceptor(protocol), username, password).await
}

/// Like [`accept_spnego_credssp`], against `acceptor`.
async fn accept_spnego_credssp_with(
    mut acceptor: Acceptor,
    username: &str,
    password: &str,
) -> (ConnectorResult<()>, SetupHandler, Vec<Vec<u8>>) {
    let public_key = vec![0x42; 32];
    let mut client = spnego_credssp_client(username, password, &public_key);
    let first_message = spnego_credssp_message(&mut client, TsRequest::default());
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [first_message].into(),
        spnego_credssp_client: Some(Box::new(client)),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await;
    let outgoing = outgoing.borrow().clone();
    (result, handler, outgoing)
}

/// The mstsc client wraps NTLM in SPNEGO.
/// An acceptor that sent every client to the bare-NTLM server would fail this exchange.
#[tokio::test]
async fn credssp_authenticates_ntlm_wrapped_in_spnego() {
    // oracle: spec MS-CSSP §2.2.1.1, §2.2.1 and MS-RDPBCGR §2.2.10.2:
    // SPNEGO-wrapped NTLM delegates the client's credentials and ends with AUTHZ_SUCCESS (0).
    let (result, handler, outgoing) = accept_spnego_credssp(SecurityProtocol::HYBRID_EX, "alice", "secret").await;

    result.unwrap();
    assert_eq!(outgoing.last().unwrap(), &0u32.to_le_bytes());
    assert_eq!(handler.received.len(), 1);
    let received = &handler.received[0];
    assert_eq!(received.origin, ironrdp_acceptor::CredentialOrigin::CredSspDelegated);
    assert_eq!(received.credentials.username, "alice");
    assert_eq!(received.credentials.domain, None);
    assert_eq!(received.credentials.password, "secret");
}

/// Runs an SPNEGO-wrapped NTLM logon, as mstsc sends it, as `username` / `password` against an acceptor that accepts
/// `accounts`.
async fn spnego_logon(
    accounts: Vec<Credentials>,
    username: &str,
    password: &str,
) -> (ConnectorResult<()>, SetupHandler) {
    let mut acceptor = negotiated_acceptor_expecting(SecurityProtocol::HYBRID_EX, None);
    acceptor.set_credential_list(accounts);
    let (result, handler, _) = accept_spnego_credssp_with(acceptor, username, password).await;
    (result, handler)
}

/// SPNEGO-wrapped NTLM is checked against every accepted account, not only the first.
// oracle: mutant SPNEGO authenticating only against the first entry of the list
#[rstest::rstest]
#[case::first_user("alice", "secret", true)]
#[case::second_user("bob", "hunter2", true)]
#[case::other_users_password("bob", "secret", false)]
#[tokio::test]
async fn spnego_credssp_accepts_any_of_several_credentials(
    #[case] username: &str,
    #[case] password: &str,
    #[case] accepted: bool,
) {
    let (result, _) = spnego_logon(two_accounts(), username, password).await;
    assert_eq!(result.is_ok(), accepted, "{result:?}");
}

/// The credentials SPNEGO delegates are those of the account the client logged on as, not the first one listed.
// oracle: mutant SPNEGO delegating the first entry instead of the one the client logged on as
#[tokio::test]
async fn spnego_credssp_hands_the_matching_account_to_the_handler() {
    let (result, handler) = spnego_logon(two_accounts(), "bob", "hunter2").await;

    result.unwrap();
    assert_eq!(handler.received.len(), 1);
    assert_eq!(handler.received[0].credentials.username, "bob");
    assert_eq!(handler.received[0].credentials.password, "hunter2");
}

/// An SPNEGO logon refused against several accounts hands nothing to the setup handler.
// oracle: mutant a refused SPNEGO logon still reaching the setup handler
#[tokio::test]
async fn refused_spnego_credssp_logon_hands_nothing_to_the_handler() {
    let (result, handler) = spnego_logon(two_accounts(), "bob", "secret").await;

    assert!(result.is_err());
    assert!(handler.received.is_empty());
}

#[tokio::test]
async fn credssp_preserves_explicit_domain_when_username_contains_at_sign() {
    // oracle: mutant discarding an explicit domain when the configured username contains '@'.
    let protocol = SecurityProtocol::HYBRID_EX;
    let mut acceptor = negotiated_acceptor_expecting(
        protocol,
        Some(Credentials {
            username: "alice@example.com".to_owned(),
            password: "secret".to_owned(),
            domain: Some("MicrosoftAccount".to_owned()),
        }),
    );
    let public_key = vec![0x42; 32];
    let (mut client, request) = CredsspSequence::init(
        ironrdp_connector::Credentials::UsernamePassword {
            username: "alice@example.com".to_owned(),
            password: "secret".to_owned(),
        },
        Some("MicrosoftAccount"),
        protocol,
        "server.example.com".to_owned().into(),
        public_key.clone(),
        CredsspAuth::Ntlm,
    )
    .unwrap();
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [client_credssp_message(&mut client, request)].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let mut handler = SetupHandler::default();
    accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "client.example.com".to_owned().into(),
        public_key,
        None,
        &mut handler,
    )
    .await
    .unwrap();

    assert_eq!(handler.received.len(), 1);
    assert_eq!(handler.received[0].credentials.username, "alice@example.com");
    assert_eq!(
        handler.received[0].credentials.domain.as_deref(),
        Some("MicrosoftAccount")
    );
}

/// The sspi crate rejects an unknown user in the SPNEGO exchange with a different error than a wrong password.
/// Both must reach the client as STATUS_LOGON_FAILURE, so that it asks for new credentials
/// instead of reporting an internal error.
#[rstest::rstest]
#[case::wrong_password("alice", "wrong")]
#[case::unknown_user("bob", "secret")]
#[tokio::test]
async fn credssp_failed_spnego_logon_is_reported_as_logon_failure(#[case] username: &str, #[case] password: &str) {
    // oracle: spec MS-CSSP §2.2.1 and MS-ERREF §2.3.1: errorCode carries STATUS_LOGON_FAILURE for bad authentication information.
    // oracle: mutant reporting sspi's NoCredentials instead of STATUS_LOGON_FAILURE for an unknown SPNEGO user.
    let (result, handler, outgoing) = accept_spnego_credssp(SecurityProtocol::HYBRID, username, password).await;

    assert!(result.is_err(), "the logon should fail");
    assert!(handler.received.is_empty());
    let ts_request = TsRequest::from_buffer(outgoing.last().unwrap()).unwrap();
    assert_eq!(ts_request.error_code, Some(NStatusCode::LOGON_FAILURE));
}

#[cfg(windows)]
fn native_acceptor() -> Acceptor {
    let protocol = SecurityProtocol::HYBRID_EX;
    let mut acceptor = Acceptor::new(
        protocol,
        DesktopSize {
            width: 1024,
            height: 768,
        },
        Vec::new(),
        None,
    );
    acceptor.set_credssp_backend(ironrdp_acceptor::CredsspBackend::Windows);
    acceptor
        .step(&encode_connection_request(protocol), None, &mut WriteBuf::new())
        .unwrap();
    acceptor.step(&[], None, &mut WriteBuf::new()).unwrap();
    acceptor.mark_security_upgrade_as_done();
    acceptor
}

#[cfg(windows)]
fn native_negotiate_message() -> Vec<u8> {
    let (mut client, request) = CredsspSequence::init(
        ironrdp_connector::Credentials::UsernamePassword {
            username: "unused-before-authentication".to_owned(),
            password: "unused-before-authentication".to_owned(),
        },
        None,
        SecurityProtocol::HYBRID_EX,
        "localhost".to_owned().into(),
        vec![0x42; 32],
        CredsspAuth::Ntlm,
    )
    .unwrap();
    client_credssp_message(&mut client, request)
}

#[cfg(windows)]
#[tokio::test]
async fn native_credssp_challenges_without_a_configured_identity() {
    // oracle: mutant requiring the fixed-credential identity before dispatching to Windows.
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [native_negotiate_message()].into(),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut acceptor = native_acceptor();
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "localhost".to_owned().into(),
        vec![0x42; 32],
        None,
        &mut handler,
    )
    .await;

    assert!(result.is_err(), "the client never answered the challenge");
    assert!(handler.received.is_empty());
    assert!(acceptor.received_credentials().is_none());
    let outgoing = outgoing.borrow();
    let challenge = TsRequest::from_buffer(outgoing.first().expect("Windows must issue a challenge")).unwrap();
    assert!(challenge.nego_tokens.is_some());
    assert_eq!(challenge.error_code, None);
    assert_eq!(outgoing.last().unwrap(), &5u32.to_le_bytes());
}

#[cfg(windows)]
#[rstest::rstest]
#[case::legacy_version(4, None)]
#[case::credentials_before_authentication(6, Some(vec![0; 32]))]
#[tokio::test]
async fn native_credssp_rejects_invalid_initial_requests(#[case] version: u32, #[case] auth_info: Option<Vec<u8>>) {
    // oracle: mutant accepting obsolete binding versions or credentials before Negotiate completes.
    let mut request = TsRequest::from_buffer(&native_negotiate_message()).unwrap();
    request.version = version;
    request.auth_info = auth_info;
    let mut message = Vec::new();
    request.encode_ts_request(&mut message).unwrap();
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [message].into(),
        ..HandshakeStream::default()
    });
    let outgoing = Rc::clone(&framed.get_inner().0.outgoing);
    let mut acceptor = native_acceptor();
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut acceptor,
        &mut NoNetwork,
        "localhost".to_owned().into(),
        vec![0x42; 32],
        None,
        &mut handler,
    )
    .await;

    assert!(result.is_err());
    assert!(handler.received.is_empty());
    assert!(acceptor.received_credentials().is_none());
    assert!(
        outgoing
            .borrow()
            .iter()
            .filter(|message| message.len() != 4)
            .all(|message| TsRequest::from_buffer(message).unwrap().nego_tokens.is_none()),
        "invalid initial requests must not advance Negotiate"
    );
    if version == 4 {
        // oracle: spec MS-CSSP §3.1.5: unsupported version returns STATUS_NOT_SUPPORTED (0xC00000BB).
        let rejection = TsRequest::from_buffer(outgoing.borrow().first().unwrap()).unwrap();
        assert_eq!(rejection.error_code, Some(NStatusCode(0xc000_00bb)));
    }
    assert_eq!(outgoing.borrow().last().unwrap(), &5u32.to_le_bytes());
}

#[cfg(windows)]
fn native_test_identity() -> (String, String) {
    (
        std::env::var("IRONRDP_NATIVE_TEST_USERNAME").expect("a disposable local test account is required"),
        std::env::var("IRONRDP_NATIVE_TEST_PASSWORD").expect("the disposable account password is required"),
    )
}

#[cfg(windows)]
async fn native_test_exchange(
    username: String,
    password: String,
    client_public_key: Vec<u8>,
) -> (ConnectorResult<()>, SetupHandler) {
    let (mut client, request) = CredsspSequence::init(
        ironrdp_connector::Credentials::UsernamePassword { username, password },
        None,
        SecurityProtocol::HYBRID_EX,
        "localhost".to_owned().into(),
        client_public_key,
        CredsspAuth::Ntlm,
    )
    .unwrap();
    let mut framed = Framed::<HandshakeStream>::new(HandshakeStream {
        incoming: [client_credssp_message(&mut client, request)].into(),
        credssp_client: Some(client),
        ..HandshakeStream::default()
    });
    let mut handler = SetupHandler::default();
    let result = accept_credssp_with(
        &mut framed,
        &mut native_acceptor(),
        &mut NoNetwork,
        "localhost".to_owned().into(),
        vec![0x42; 32],
        None,
        &mut handler,
    )
    .await;
    (result, handler)
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires a disposable local Windows account in IRONRDP_NATIVE_TEST_USERNAME/PASSWORD"]
async fn native_credssp_delegates_authenticated_local_credentials() {
    // oracle: spec MS-CSSP §3.1.5, steps 4-5: verify the binding before accepting delegated credentials.
    let (username, password) = native_test_identity();
    let (result, handler) = native_test_exchange(username.clone(), password.clone(), vec![0x42; 32]).await;
    result.unwrap();
    assert_eq!(handler.received.len(), 1);
    assert_eq!(
        handler.received[0].origin,
        ironrdp_acceptor::CredentialOrigin::CredSspDelegated
    );
    let expected = Username::parse(&username).unwrap();
    let sspi::UsernameParts::DownLevelLogonName(parts) = expected.parts() else {
        panic!("the fixture must use a local account");
    };
    assert_eq!(handler.received[0].credentials.username, parts.account_name());
    assert_eq!(
        handler.received[0].credentials.domain.as_deref(),
        parts.netbios_domain()
    );
    assert!(
        handler.received[0].credentials.password == password,
        "the delegated password changed"
    );
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires a disposable local Windows account in IRONRDP_NATIVE_TEST_USERNAME/PASSWORD"]
async fn native_credssp_rejects_wrong_local_password() {
    // oracle: spec MS-CSSP §3.1.5: authentication must complete successfully before delegation.
    let (username, password) = native_test_identity();
    let (result, handler) = native_test_exchange(username, format!("{password}-incorrect"), vec![0x42; 32]).await;
    assert!(result.is_err());
    assert!(handler.received.is_empty());
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires a disposable local Windows account in IRONRDP_NATIVE_TEST_USERNAME/PASSWORD"]
async fn native_credssp_rejects_a_different_tls_public_key() {
    // oracle: spec MS-CSSP §3.1.5, step 4: reject a mismatched Client-To-Server binding hash.
    let (username, password) = native_test_identity();
    let (result, handler) = native_test_exchange(username, password, vec![0x24; 32]).await;
    assert!(result.is_err());
    assert!(handler.received.is_empty());
}
