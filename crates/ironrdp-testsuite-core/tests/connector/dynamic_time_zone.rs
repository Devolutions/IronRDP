use std::borrow::Cow;

use ironrdp_connector::{ClientConnector, ClientConnectorState, Sequence as _};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_pdu::gcc::{ClientEarlyCapabilityFlags, ConferenceCreateResponse, ServerEarlyCapabilityFlags};
use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, SendDataRequest};
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_pdu::rdp::ClientInfoPdu;
use ironrdp_pdu::rdp::client_info::DynamicTimeZone;
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_testsuite_core::gcc::SERVER_GCC_WITHOUT_OPTIONAL_FIELDS;
use ironrdp_testsuite_core::mcs::CONNECT_RESPONSE;
use ironrdp_testsuite_core::security_data::SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS;

fn eastern() -> DynamicTimeZone {
    DynamicTimeZone {
        key_name: "Eastern Standard Time".to_owned(),
        daylight_time_disabled: false,
    }
}

/// A connector configured with `dynamic_time_zone` that has sent its MCS Connect Initial, with the client early
/// capability flags it sent.
fn connector_after_connect_initial(
    dynamic_time_zone: Option<DynamicTimeZone>,
) -> (ClientConnector, ClientEarlyCapabilityFlags) {
    let mut config = super::test_config();
    config.dynamic_time_zone = dynamic_time_zone;

    let mut connector = ClientConnector::new(config, "127.0.0.1:3389".parse().unwrap());
    connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial {
        selected_protocol: SecurityProtocol::SSL,
    };

    let mut output = WriteBuf::new();
    connector.step(&[], None, &mut output).unwrap();
    let x224 = decode::<X224<X224Data<'_>>>(output.filled()).unwrap().0;
    let early_capability_flags = decode::<ConnectInitial>(x224.data.as_ref())
        .unwrap()
        .conference_create_request
        .into_gcc_blocks()
        .core
        .optional_data
        .early_capability_flags
        .expect("the connector emits early capability flags");

    (connector, early_capability_flags)
}

/// The Client Info PDU of a connector configured with Eastern Standard Time, after a server answering with
/// `server_flags` in its Server Core Data.
fn client_info_after_server_flags(server_flags: ServerEarlyCapabilityFlags) -> ClientInfoPdu {
    let (mut connector, _) = connector_after_connect_initial(Some(eastern()));

    let connect_response = {
        let mut gcc_blocks = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
        gcc_blocks.core.optional_data.client_requested_protocols = Some(SecurityProtocol::SSL);
        gcc_blocks.core.optional_data.early_capability_flags = Some(server_flags);
        gcc_blocks.security = SERVER_SECURITY_DATA_WITHOUT_OPTIONAL_FIELDS.clone();

        let response = ConnectResponse {
            conference_create_response: ConferenceCreateResponse::new(0x79f3, gcc_blocks).unwrap(),
            ..CONNECT_RESPONSE.clone()
        };
        encode_vec(&X224(X224Data {
            data: Cow::Owned(encode_vec(&response).unwrap()),
        }))
        .unwrap()
    };
    connector.step(&connect_response, None, &mut WriteBuf::new()).unwrap();

    // The channel joins do not involve the time zone.
    connector.state = ClientConnectorState::SecureSettingsExchange {
        io_channel_id: 1003,
        user_channel_id: 1002,
    };
    let mut output = WriteBuf::new();
    connector.step_no_input(&mut output).unwrap();
    let data = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap().0;
    decode::<ClientInfoPdu>(&data.user_data).unwrap()
}

// oracle: spec MS-RDPBCGR §2.2.1.3.2 (RNS_UD_CS_SUPPORT_DYNAMIC_TIME_ZONE: the client supports Dynamic DST)
#[test]
fn support_dynamic_time_zone_flag_follows_the_config() {
    let flag = ClientEarlyCapabilityFlags::SUPPORT_DYNAMIC_TIME_ZONE;
    let (_, without) = connector_after_connect_initial(None);
    let (_, with) = connector_after_connect_initial(Some(eastern()));

    assert!(!without.contains(flag));
    assert_eq!(with, without | flag);
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (product behavior notes 21 and 22: sent only when the server announces RNS_UD_SC_DYNAMIC_DST_SUPPORTED)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/gcc.c (updateEarlyServerCaps)
#[test]
fn dynamic_time_zone_is_sent_to_a_server_that_supports_it() {
    let client_info = client_info_after_server_flags(ServerEarlyCapabilityFlags::DYNAMIC_DST_SUPPORTED);

    assert_eq!(
        client_info.client_info.extra_info.optional_data.dynamic_time_zone(),
        Some(&eastern())
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.11.1.1.1 (product behavior notes 21 and 22: sent only when the server announces RNS_UD_SC_DYNAMIC_DST_SUPPORTED)
// oracle: reference FreeRDP/FreeRDP@16a7c2ec2fd0:libfreerdp/core/gcc.c (updateEarlyServerCaps)
#[test]
fn dynamic_time_zone_is_withheld_from_a_server_without_support() {
    let client_info = client_info_after_server_flags(ServerEarlyCapabilityFlags::SKIP_CHANNELJOIN_SUPPORTED);

    assert!(
        client_info
            .client_info
            .extra_info
            .optional_data
            .dynamic_time_zone()
            .is_none()
    );
}
