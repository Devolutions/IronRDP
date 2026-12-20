use ironrdp_connector::{ClientConnector, ClientConnectorState, Sequence as _};
use ironrdp_core::{WriteBuf, decode};
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::x224::X224;

/// The `flags` field of the Client Info PDU the connector sends, without the compression type.
fn client_info_flag_bits(redirect_multiple_audio_devices: bool) -> u32 {
    let mut config = super::test_config();
    config.redirect_multiple_audio_devices = redirect_multiple_audio_devices;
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
        .bits()
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview
#[test]
fn multiple_audio_devices_sets_client_info_bit_26() {
    assert_ne!(client_info_flag_bits(true) & 0x0400_0000, 0);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview
#[test]
fn client_info_bit_26_is_clear_without_multiple_audio_devices() {
    assert_eq!(client_info_flag_bits(false) & 0x0400_0000, 0);
}
