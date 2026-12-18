use ironrdp_connector::{ClientConnector, ClientConnectorState, Config, Sequence as _};
use ironrdp_core::{WriteBuf, decode};
use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_pdu::mcs::ConnectInitial;
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_pdu::x224::{X224, X224Data};

fn early_capability_flags(config: Config) -> ClientEarlyCapabilityFlags {
    let mut connector = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial {
        selected_protocol: SecurityProtocol::SSL,
    };

    let mut output = WriteBuf::new();
    connector.step(&[], None, &mut output).unwrap();

    let x224 = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let connect_initial = decode::<ConnectInitial>(x224.data.as_ref()).unwrap();

    connect_initial
        .conference_create_request
        .into_gcc_blocks()
        .core
        .optional_data
        .early_capability_flags
        .expect("the connector emits early capability flags")
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL tells the server the client supports the
// Graphics Pipeline Extension Protocol, which the configuration decides)
#[test]
fn dyn_vc_gfx_protocol_flag_matches_config() {
    let flags = |enabled| {
        let mut config = super::test_config();
        config.support_dyn_vc_gfx_protocol = enabled;
        early_capability_flags(config)
    };

    let flag = ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL;
    let without = flags(false);
    let with = flags(true);

    assert!(!without.contains(flag));
    assert_eq!(with, without | flag);
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (RNS_UD_CS_SUPPORT_STATUSINFO_PDU in Client Core Data)
// oracle: spec MS-RDPBCGR §2.2.5.2 (the server sends a Server Status Info PDU only to clients that set the flag)
// The connector and the session both accept the PDU, so the client always sets it.
#[test]
fn status_info_pdu_support_is_announced() {
    let flags = early_capability_flags(super::test_config());

    assert!(flags.contains(ClientEarlyCapabilityFlags::SUPPORT_STATUS_INFO_PDU));
}
