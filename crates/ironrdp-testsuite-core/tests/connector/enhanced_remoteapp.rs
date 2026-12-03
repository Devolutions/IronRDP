use ironrdp_connector::{ClientConnector, ClientConnectorState, Sequence as _};
use ironrdp_core::{WriteBuf, decode};
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::capability_sets::RailSupportLevel;
use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_pdu::x224::X224;

/// The Client Info flags a RemoteApp client sends, with or without the graphics pipeline.
fn remote_app_client_info_flags(graphics_pipeline: bool) -> ClientInfoFlags {
    let mut config = super::test_config();
    config.remote_application_mode = true;
    config.rail_support_level = RailSupportLevel::SUPPORTED;
    config.support_dyn_vc_gfx_protocol = graphics_pipeline;
    let mut connector = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::SecureSettingsExchange {
        io_channel_id: 1003,
        user_channel_id: 1002,
    };
    let mut output = WriteBuf::new();
    connector.step_no_input(&mut output).unwrap();
    let data = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap().0;
    decode::<ClientInfoPdu>(data.user_data.as_ref())
        .unwrap()
        .client_info
        .flags
}

// oracle: reference microsoft/FreeRDP-mirror@f31f15e7cc3d:libfreerdp/core/info.c
// oracle: reference microsoft/weston-mirror@7fbf69314f8a:libweston/backend-rdp/rdp.c
#[test]
fn remote_application_with_graphics_pipeline_advertises_enhanced_remoteapp() {
    // The WSLg compositor rejects RemoteApp ("HiDef-RAIL is required for RAIL") unless the
    // Client Info flags carry INFO_HIDEF_RAIL_SUPPORTED.
    let flags = remote_app_client_info_flags(true);

    assert!(flags.contains(ClientInfoFlags::RAIL));
    assert!(flags.contains(ClientInfoFlags::HIDEF_RAIL_SUPPORTED));
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1 (INFO_HIDEF_RAIL_SUPPORTED: the client supports Enhanced RemoteApp)
#[test]
fn remote_application_without_graphics_pipeline_does_not_advertise_enhanced_remoteapp() {
    // Enhanced RemoteApp presents windows only through graphics pipeline surfaces.
    let flags = remote_app_client_info_flags(false);

    assert!(flags.contains(ClientInfoFlags::RAIL));
    assert!(!flags.contains(ClientInfoFlags::HIDEF_RAIL_SUPPORTED));
}
