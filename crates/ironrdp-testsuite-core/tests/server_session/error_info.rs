//! The Set Error Info PDU that tells the client why the server disconnects it ([MS-RDPBCGR] 2.2.5.1).
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_core::decode;
use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_pdu::mcs::SendDataIndication;
use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_server_session::ServerActiveStageBuilder;

use super::{IO_CHANNEL_ID, USER_CHANNEL_ID, builder};

const ERROR_INFO: ErrorInfo =
    ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::DisconnectedByOtherconnection);

/// A client that did not set RNS_UD_CS_SUPPORT_ERRINFO_PDU is not sent a Set Error Info PDU.
// oracle: spec MS-RDPBCGR §3.3.5.7.1
#[test]
fn a_client_that_does_not_support_error_info_gets_none() {
    let stage = builder(Default::default()).build();

    assert_eq!(stage.encode_error_info(ERROR_INFO).expect("encode"), None);
}

/// A client that set RNS_UD_CS_SUPPORT_ERRINFO_PDU gets the code in a Share Data PDU whose pduSource is zero.
// oracle: spec MS-RDPBCGR §2.2.5.1.1 requires pduSource to be zero for TS_SET_ERROR_INFO_PDU, and §3.3.5.7.1
#[test]
fn a_client_that_supports_error_info_gets_the_code_from_pdu_source_zero() {
    let stage = ServerActiveStageBuilder {
        client_early_capability_flags: ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU,
        ..builder(Default::default())
    }
    .build();

    let bytes = stage
        .encode_error_info(ERROR_INFO)
        .expect("encode")
        .expect("the client supports the PDU");

    let indication = decode::<X224<SendDataIndication<'_>>>(&bytes)
        .expect("an MCS Send Data Indication")
        .0;
    assert_eq!(indication.initiator_id, USER_CHANNEL_ID);
    assert_eq!(indication.channel_id, IO_CHANNEL_ID);
    let control = decode::<ShareControlHeader>(indication.user_data.as_ref()).expect("a Share Control PDU");
    assert_eq!(control.pdu_source, 0);
    let ShareControlPdu::Data(header) = control.share_control_pdu else {
        panic!("expected a Share Data PDU, got {:?}", control.share_control_pdu);
    };
    assert_eq!(
        header.share_data_pdu,
        ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(ERROR_INFO))
    );
}
