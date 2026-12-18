use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use ironrdp_connector::{
    ClientConnector, ClientConnectorState, Config, ConnectorErrorKind, ConnectorResult, LicenseCache,
    LicenseExchangeState, LicenseRng, Sequence as _,
};
use ironrdp_core::{Decode as _, DecodeErrorKind, ReadCursor, WriteBuf, decode, decode_cursor, encode_vec};
use ironrdp_pdu::gcc::{ConferenceCreateResponse, EncryptionLevel, EncryptionMethod, ServerSecurityData};
use ironrdp_pdu::mcs::{ConnectInitial, ConnectResponse, McsMessage, SendDataIndication, SendDataRequest};
use ironrdp_pdu::nego::{ConnectionConfirm, ResponseFlags, SecurityProtocol};
use ironrdp_pdu::rdp::capability_sets::{CapabilitySet, GeneralExtraFlags};
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::headers::{
    BasicSecurityHeader, BasicSecurityHeaderFlags, CompressionFlags, ShareControlHeader, ShareControlPdu,
    ShareDataHeader, ShareDataPdu, StreamPriority,
};
use ironrdp_pdu::rdp::server_license::cert::{
    CertificateType, ProprietaryCertificate, RsaPublicKey, X509CertificateChain,
};
use ironrdp_pdu::rdp::server_license::{
    ClientNewLicenseRequest, LicenseEncryptionData, LicenseHeader, LicenseInformation, LicensePdu,
    PREMASTER_SECRET_SIZE, PreambleFlags, PreambleType, PreambleVersion, ProductInfo, RANDOM_NUMBER_SIZE, Scope,
    ServerCertificate, ServerLicenseRequest,
};
use ironrdp_pdu::x224::{X224, X224Data};
use ironrdp_rdpsec::{SecurityError, encrypt_client_random};
use ironrdp_session::ActiveStageBuilder;
use ironrdp_str::prefixed::CbU32StringNullIncluded;
use ironrdp_testsuite_core::capsets::SERVER_DEMAND_ACTIVE;
use ironrdp_testsuite_core::gcc::SERVER_GCC_WITHOUT_OPTIONAL_FIELDS;
use ironrdp_testsuite_core::mcs::CONNECT_RESPONSE;
use proptest::prelude::*;

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;

#[derive(Debug)]
struct FixedRng {
    client_random: [u8; RANDOM_NUMBER_SIZE],
    premaster_secret: Vec<u8>,
}

impl LicenseRng for FixedRng {
    fn fill_secrets(
        &self,
        client_random: &mut [u8; RANDOM_NUMBER_SIZE],
        premaster_secret: &mut [u8; PREMASTER_SECRET_SIZE],
    ) {
        *client_random = self.client_random;
        premaster_secret.copy_from_slice(&self.premaster_secret);
    }
}

/// A license store that holds a matching license for every lookup.
#[derive(Debug)]
struct StoredLicense(Vec<u8>);

impl LicenseCache for StoredLicense {
    fn get_license(&self, _license_info: LicenseInformation) -> ConnectorResult<Option<Vec<u8>>> {
        Ok(Some(self.0.clone()))
    }

    fn store_license(&self, _license_info: LicenseInformation) -> ConnectorResult<()> {
        Ok(())
    }
}

fn certificate() -> ServerCertificate {
    ServerCertificate {
        issued_permanently: true,
        certificate: CertificateType::Proprietary(ProprietaryCertificate {
            public_key: RsaPublicKey {
                public_exponent: 0x0001_0001,
                modulus: [vec![0xff; 64], vec![0; 8]].concat(),
            },
            signature: vec![0; 72],
        }),
    }
}

fn standard_config() -> Config {
    Config {
        enable_standard_rdp_security: true,
        enable_credssp: false,
        enable_tls: false,
        ..super::test_config()
    }
}

fn offered_methods(mut connector: ClientConnector, selected_protocol: SecurityProtocol) -> EncryptionMethod {
    connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial { selected_protocol };
    let mut output = WriteBuf::new();
    connector.step_no_input(&mut output).unwrap();
    let X224(payload) = decode::<X224<X224Data<'_>>>(output.filled()).unwrap();
    let initial = decode::<ConnectInitial>(&payload.data).unwrap();
    initial
        .conference_create_request
        .gcc_blocks()
        .security
        .encryption_methods
}

// oracle: mutant advertising RC4 to existing Standard Security callers without their explicit opt-in.
#[test]
fn standard_security_without_rc4_opt_in_offers_no_encryption_methods() {
    let connector = ClientConnector::new(standard_config(), "127.0.0.1:12345".parse().unwrap());
    assert!(offered_methods(connector, SecurityProtocol::empty()).is_empty());
}

// oracle: mutant advertising RC4 after TLS negotiation when the caller opted in to RC4.
#[test]
fn rc4_opt_in_does_not_change_the_tls_offer() {
    assert!(offered_methods(connector().with_rc4_encryption(), SecurityProtocol::SSL).is_empty());
}

// oracle: spec MS-RDPBCGR §2.2.1.3.3 (40-bit, 128-bit and 56-bit RC4 flags)
#[test]
fn rc4_opt_in_offers_all_three_key_lengths_without_fips() {
    let connector = ClientConnector::new(standard_config(), "127.0.0.1:12345".parse().unwrap()).with_rc4_encryption();
    assert_eq!(offered_methods(connector, SecurityProtocol::empty()).bits(), 0x0b);
}

fn standard_connector(method: EncryptionMethod) -> ConnectorResult<ClientConnector> {
    let mut connector =
        ClientConnector::new(standard_config(), "127.0.0.1:12345".parse().unwrap()).with_rc4_encryption();
    connector.initiate_with_security_protocol(SecurityProtocol::empty(), &mut WriteBuf::new())?;
    let confirm = encode_vec(&X224(ConnectionConfirm::Response {
        protocol: SecurityProtocol::empty(),
        flags: ResponseFlags::empty(),
    }))
    .unwrap();
    connector.step(&confirm, None, &mut WriteBuf::new())?;
    connector.mark_security_upgrade_as_done();
    connector.step_no_input(&mut WriteBuf::new())?;
    let mut blocks = SERVER_GCC_WITHOUT_OPTIONAL_FIELDS.clone();
    blocks.security = ServerSecurityData {
        encryption_method: method,
        encryption_level: EncryptionLevel::Low,
        server_random: Some([0x22; 32]),
        server_cert: encode_vec(&certificate()).unwrap(),
    };
    let response = ConnectResponse {
        conference_create_response: ConferenceCreateResponse::new(0x79f3, blocks).unwrap(),
        ..CONNECT_RESPONSE.clone()
    };
    let frame = encode_vec(&X224(X224Data {
        data: Cow::Owned(encode_vec(&response).unwrap()),
    }))
    .unwrap();
    connector.step(&frame, None, &mut WriteBuf::new())?;
    // Channel joins do not change the negotiated encryption settings.
    connector.state = ClientConnectorState::SecureSettingsExchange {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
    };
    Ok(connector)
}

// oracle: spec MS-RDPBCGR §2.2.1.4.3.1.1 and §5.3.4.1
#[test]
fn security_exchange_rejects_inconsistent_rsa_certificates() {
    let cert = encode_vec(&certificate()).unwrap();
    let mut one = [0; 32];
    one[0] = 1;
    let mut expected = vec![0; 64];
    expected[0] = 1;
    assert_eq!(encrypt_client_random(&cert, &one).unwrap(), expected);
    for (offset, bytes) in [
        (14, &[20, 0][..]),  // wPublicKeyBlobLen
        (20, &[7, 0, 0, 0]), // keylen
        (24, &[1, 2, 0, 0]), // bitlen
        (32, &[0; 4]),       // pubExp
        (36, &[0; 64]),      // modulus
    ] {
        let mut broken = cert.clone();
        broken[offset..offset + bytes.len()].copy_from_slice(bytes);
        assert_eq!(
            encrypt_client_random(&broken, &one),
            Err(SecurityError::InvalidCertificate),
            "offset {offset}"
        );
    }
    assert_eq!(
        encrypt_client_random(&cert[..35], &one),
        Err(SecurityError::InvalidCertificate)
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.4.3.1 (CERT_CHAIN_VERSION_2 is not a proprietary RSA key)
#[test]
fn security_exchange_does_not_scan_x509_blobs_for_rsa_magic() {
    let chain = ServerCertificate {
        issued_permanently: true,
        certificate: CertificateType::X509(X509CertificateChain {
            certificate_array: vec![vec![1], encode_vec(&certificate()).unwrap()],
        }),
    };
    assert_eq!(
        encrypt_client_random(&encode_vec(&chain).unwrap(), &[1; 32]),
        Err(SecurityError::UnsupportedCertificate)
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.1.1 (zero selects PROTOCOL_RDP, not a subset of TLS)
#[test]
fn an_explicit_empty_protocol_does_not_enable_standard_security_for_a_tls_client() {
    let mut output = WriteBuf::new();
    assert!(
        connector()
            .initiate_with_security_protocol(SecurityProtocol::empty(), &mut output)
            .is_err()
    );
    assert_eq!(output.filled_len(), 0);
}

// oracle: spec MS-RDPBCGR §2.2.1.3.3
#[test]
fn server_cannot_select_unoffered_fips() {
    assert!(standard_connector(EncryptionMethod::FIPS).is_err());
}

// oracle: spec MS-RDPBCGR §2.2.1.10 and §2.2.1.11
#[test]
fn standard_security_exchange_precedes_encrypted_client_info() {
    let mut connector = standard_connector(EncryptionMethod::BIT_128).unwrap();
    let mut output = WriteBuf::new();
    let written = connector.step_no_input(&mut output).unwrap();
    assert_eq!(written.size(), Some(output.filled_len()));
    let mut src = ReadCursor::new(output.filled());
    let X224(exchange) = decode_cursor::<X224<SendDataRequest<'_>>>(&mut src).unwrap();
    assert_eq!(&exchange.user_data[..8], &[1, 2, 0, 0, 72, 0, 0, 0]);
    assert_eq!(&exchange.user_data[72..], &[0; 8]);
    let X224(info) = decode_cursor::<X224<SendDataRequest<'_>>>(&mut src).unwrap();
    assert_eq!(&info.user_data[..4], &[0x48, 0, 0, 0]);
    assert!(src.is_empty());
}

// oracle: mutant discarding the action bits or reporting the wrong byte offset in the connector.
#[test]
fn invalid_frame_action_reports_the_header_offset() {
    let mut connector = standard_connector(EncryptionMethod::BIT_128).unwrap();
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    let error = connector.step(&[0x82], None, &mut WriteBuf::new()).unwrap_err();
    let ConnectorErrorKind::Decode(source) = error.kind() else {
        panic!("expected a frame decode error, got {error}");
    };
    assert!(matches!(
        source.kind(),
        DecodeErrorKind::UnexpectedMessageType {
            got: 2,
            offset: Some(0)
        }
    ));
}

// oracle: spec MS-RDPBCGR §3.2.1.10 and §3.2.5.3.12
#[rstest::rstest]
#[case::plaintext(0, 0x80)]
#[case::encrypted(0x0200, 0x88)]
fn licensing_encryption_requires_the_server_capability(#[case] advertised: u16, #[case] expected: u8) {
    let mut connector = standard_connector(EncryptionMethod::BIT_128).unwrap();
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    let (response, _) = answer_license_request(connector, advertised, Some(certificate()));
    assert_eq!(&response[..4], &[expected, 0, 0, 0]);
}

// oracle: spec MS-RDPELE §2.2.2.1 and §5.1.1.1
#[test]
fn licensing_uses_the_gcc_certificate_when_windows_omits_the_license_certificate() {
    let mut secret = vec![0; PREMASTER_SECRET_SIZE];
    secret[0] = 2;
    let mut connector = standard_connector(EncryptionMethod::BIT_128)
        .unwrap()
        .with_license_rng(Arc::new(FixedRng {
            client_random: [0x11; RANDOM_NUMBER_SIZE],
            premaster_secret: secret,
        }));
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    let (response, _) = answer_license_request(connector, 0, None);
    let LicensePdu::ClientNewLicenseRequest(request) = decode(&response).unwrap() else {
        panic!("expected a Client New License Request");
    };
    // For the GCC fixture, 2^65537 mod (2^512 - 1) = 2, padded to 64 key bytes plus eight zero bytes.
    let mut expected = [0; 72];
    expected[0] = 2;
    assert_eq!(request.encrypted_premaster_secret, expected);
}

// oracle: spec MS-RDPELE §2.2.2.1, §2.2.2.3 and §5.1.1.1
#[test]
fn cached_license_uses_the_explicit_license_key_in_preference_to_the_gcc_key() {
    let mut secret = vec![0; PREMASTER_SECRET_SIZE];
    secret[24] = 1;
    let mut connector = standard_connector(EncryptionMethod::BIT_128)
        .unwrap()
        .with_license_rng(Arc::new(FixedRng {
            client_random: [0x11; RANDOM_NUMBER_SIZE],
            premaster_secret: secret,
        }));
    connector.config.license_cache = Some(Arc::new(StoredLicense(vec![1])));
    connector.step_no_input(&mut WriteBuf::new()).unwrap();

    let mut cert = certificate();
    let CertificateType::Proprietary(ref mut proprietary) = cert.certificate else {
        unreachable!();
    };
    proprietary.public_key.public_exponent = 3;
    proprietary.public_key.modulus[..2].copy_from_slice(&[0xc7, 0xfd]);
    let (response, _) = answer_license_request(connector, 0, Some(cert));
    let mut src = ReadCursor::new(&response);
    let header = LicenseHeader::decode(&mut src).unwrap();
    let info = ironrdp_pdu::rdp::server_license::ClientLicenseInfo::decode(header, &mut src).unwrap();
    // (2^192)^3 mod (2^512 - 569) = 569 * 2^64.
    let mut expected = [0; 72];
    expected[8..10].copy_from_slice(&569u16.to_le_bytes());
    assert_eq!(info.encrypted_premaster_secret, expected);
}

fn low_security_frame(pdu: ShareControlPdu) -> Vec<u8> {
    let header = ShareControlHeader {
        share_control_pdu: pdu,
        pdu_source: USER_CHANNEL_ID,
        share_id: 0x10000,
    };
    let mut user_data = vec![0; 4];
    user_data.extend(encode_vec(&header).unwrap());
    encode_vec(&X224(SendDataIndication {
        initiator_id: USER_CHANNEL_ID,
        channel_id: IO_CHANNEL_ID,
        user_data: Cow::Owned(user_data),
    }))
    .unwrap()
}

// oracle: spec MS-RDPBCGR §1.3.1.3, §2.2.7.1.1 and §5.3.6.1.1
#[test]
fn reactivation_retains_the_negotiated_checksum_and_security_context() {
    let mut connector = standard_connector(EncryptionMethod::BIT_128).unwrap();
    connector.step_no_input(&mut WriteBuf::new()).unwrap();
    connector.state = ClientConnectorState::MultitransportBootstrapping {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
        message_channel_id: None,
        requests_seen: 0,
    };
    let mut demand = SERVER_DEMAND_ACTIVE.clone();
    for capability in &mut demand.pdu.capability_sets {
        if let CapabilitySet::General(general) = capability {
            general.extra_flags.insert(GeneralExtraFlags::ENC_SALTED_CHECKSUM);
        }
    }
    let frame = low_security_frame(ShareControlPdu::ServerDemandActive(demand));
    let mut output = WriteBuf::new();
    connector.step(&frame, None, &mut output).unwrap();
    let X224(confirm) = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap();
    assert_eq!(&confirm.user_data[..4], &[8, 0, 0, 0]);
    for _ in 0..4 {
        let mut output = WriteBuf::new();
        connector.step_no_input(&mut output).unwrap();
        let X224(request) = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap();
        assert_eq!(&request.user_data[..4], &[8, 8, 0, 0]);
    }
    let font_map = low_security_frame(ShareControlPdu::Data(ShareDataHeader {
        share_data_pdu: ShareDataPdu::FontMap(Default::default()),
        stream_priority: StreamPriority::Medium,
        compression_flags: CompressionFlags::empty(),
        compression_type: CompressionType::K8,
    }));
    connector.step(&font_map, None, &mut WriteBuf::new()).unwrap();
    let ClientConnectorState::Connected { result } = connector.state else {
        panic!("expected a finalized connection");
    };
    let stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    let redraw = stage.request_full_redraw(800, 600, true, false).unwrap();
    let X224(request) = decode::<X224<SendDataRequest<'_>>>(&redraw[0]).unwrap();
    assert_eq!(&request.user_data[..4], &[8, 8, 0, 0]);

    let mut sequence = result.activation_factory.create();
    let mut output = WriteBuf::new();
    sequence.step(&frame, None, &mut output).unwrap();
    let X224(confirm) = decode::<X224<SendDataRequest<'_>>>(output.filled()).unwrap();
    assert_eq!(&confirm.user_data[..4], &[8, 8, 0, 0]);
}

/// Enters the licensing exchange and answers a Server License Request.
fn answer_license_request(
    connector: ClientConnector,
    advertised: u16,
    server_certificate: Option<ServerCertificate>,
) -> (Vec<u8>, LicenseEncryptionData) {
    let product_info = ProductInfo {
        version: 0x60000,
        company_name: "Microsoft Corporation".into(),
        product_id: "A02".into(),
    };
    answer_license_request_for_product(connector, advertised, server_certificate, product_info)
}

fn answer_license_request_for_product(
    mut connector: ClientConnector,
    advertised: u16,
    server_certificate: Option<ServerCertificate>,
    product_info: ProductInfo,
) -> (Vec<u8>, LicenseEncryptionData) {
    let server_license_request = {
        let license = LicensePdu::ServerLicenseRequest(ServerLicenseRequest {
            license_header: LicenseHeader {
                security_header: BasicSecurityHeader {
                    flags: BasicSecurityHeaderFlags::LICENSE_PKT
                        | BasicSecurityHeaderFlags::from_bits_retain(advertised),
                },
                preamble_message_type: PreambleType::LicenseRequest,
                preamble_flags: PreambleFlags::empty(),
                preamble_version: PreambleVersion::V3,
                preamble_message_size: 0,
            },
            server_random: vec![0x44; RANDOM_NUMBER_SIZE],
            product_info,
            server_certificate,
            // The connector looks a license up once per scope, so a stored license needs one to be found.
            scope_list: vec![Scope("microsoft.com".to_owned())],
        });

        encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: USER_CHANNEL_ID,
            channel_id: IO_CHANNEL_ID,
            user_data: Cow::Owned(encode_vec(&license).unwrap()),
        })))
        .unwrap()
    };

    connector.state = ClientConnectorState::ConnectTimeAutoDetection {
        io_channel_id: IO_CHANNEL_ID,
        user_channel_id: USER_CHANNEL_ID,
    };
    let mut output = WriteBuf::new();
    connector.step(&[], None, &mut output).unwrap();
    connector.step(&server_license_request, None, &mut output).unwrap();

    let X224(McsMessage::SendDataRequest(send_data)) = decode(output.filled()).unwrap() else {
        panic!("expected a SendDataRequest");
    };
    let response = send_data.user_data.into_owned();
    let ClientConnectorState::LicensingExchange { license_exchange, .. } = connector.state else {
        panic!("expected the licensing exchange to continue");
    };
    let LicenseExchangeState::PlatformChallenge { encryption_data } = license_exchange.state else {
        panic!("expected to wait for the platform challenge");
    };

    (response, encryption_data)
}

fn answer_with_new_license_request(connector: ClientConnector) -> (ClientNewLicenseRequest, LicenseEncryptionData) {
    let (response, encryption_data) = answer_license_request(connector, 0, Some(certificate()));
    let LicensePdu::ClientNewLicenseRequest(request) = decode(&response).unwrap() else {
        panic!("expected a Client New License Request");
    };

    (request, encryption_data)
}

/// Reads a Licensing Binary Blob, MS-RDPBCGR 2.2.1.12.1.2, and returns its data.
fn read_blob<'a>(cursor: &mut ReadCursor<'a>) -> &'a [u8] {
    let _blob_type = cursor.read_u16();
    let blob_length = usize::from(cursor.read_u16());

    cursor.read_slice(blob_length)
}

fn connector() -> ClientConnector {
    ClientConnector::new(super::test_config(), "127.0.0.1:12345".parse().unwrap())
}

// oracle: mutant injected source ignored or dropped
proptest! {
    #[test]
    fn the_license_request_uses_the_injected_rng(
        client_random in prop::array::uniform32(any::<u8>()),
        premaster_secret in prop::collection::vec(any::<u8>(), PREMASTER_SECRET_SIZE),
    ) {
        let rng = FixedRng {
            client_random,
            premaster_secret: premaster_secret.clone(),
        };
        let (request, encryption_data) = answer_with_new_license_request(connector().with_license_rng(Arc::new(rng)));

        prop_assert_eq!(request.client_random, client_random);
        prop_assert_eq!(encryption_data.premaster_secret, premaster_secret);
    }
}

// oracle: spec MS-RDPELE §3.3.5.3 (the message type)
// oracle: spec MS-RDPELE §2.2.2.3 (the license)
// oracle: mutant injected source ignored or dropped (the client random and the premaster secret)
proptest! {
    #[test]
    fn a_stored_license_is_sent_in_client_license_info(
        license in prop::collection::vec(any::<u8>(), 1..64),
        client_random in prop::array::uniform32(any::<u8>()),
        premaster_secret in prop::collection::vec(any::<u8>(), PREMASTER_SECRET_SIZE),
    ) {
        let config = Config {
            license_cache: Some(Arc::new(StoredLicense(license.clone()))),
            ..super::test_config()
        };
        let rng = FixedRng {
            client_random,
            premaster_secret: premaster_secret.clone(),
        };
        let connector = ClientConnector::new(config, "127.0.0.1:12345".parse().unwrap())
            .with_license_rng(Arc::new(rng));

        let (response, encryption_data) = answer_license_request(connector, 0, Some(certificate()));

        // The message is read by hand against MS-RDPELE 2.2.2.3, because `LicensePdu` doesn't decode it.
        let mut cursor = ReadCursor::new(&response);
        let header = LicenseHeader::decode(&mut cursor).unwrap();
        prop_assert_eq!(header.preamble_message_type, PreambleType::LicenseInfo);

        let _preferred_key_exchange_alg = cursor.read_u32();
        let _platform_id = cursor.read_u32();
        let sent_client_random = cursor.read_slice(RANDOM_NUMBER_SIZE);
        let _encrypted_premaster_secret = read_blob(&mut cursor);
        let sent_license = read_blob(&mut cursor);

        prop_assert_eq!(sent_license, license.as_slice());
        prop_assert_eq!(sent_client_random, client_random.as_slice());
        prop_assert_eq!(encryption_data.premaster_secret, premaster_secret);
    }
}

/// The client generates both values on receipt of each Server License Request, so two connections don't repeat them.
/// This can't tell a secure generator from a weak one.
// oracle: spec MS-RDPELE §5.1.1
#[test]
fn each_connection_gets_new_values_from_the_default_rng() {
    let (first_request, first_encryption_data) = answer_with_new_license_request(connector());
    let (second_request, second_encryption_data) = answer_with_new_license_request(connector());

    assert_ne!(first_request.client_random, second_request.client_random);
    assert_ne!(
        first_encryption_data.premaster_secret,
        second_encryption_data.premaster_secret
    );
}

#[derive(Debug, Default)]
struct RecordingCache(OnceLock<LicenseInformation>);

impl LicenseCache for RecordingCache {
    fn get_license(&self, license_info: LicenseInformation) -> ConnectorResult<Option<Vec<u8>>> {
        self.0.get_or_init(|| license_info);
        Ok(None)
    }

    fn store_license(&self, _license_info: LicenseInformation) -> ConnectorResult<()> {
        Ok(())
    }
}

// oracle: spec MS-RDPELE §2.2.2.1.1 and §2.2.2.6.1
#[test]
fn license_cache_lookup_preserves_product_code_units() {
    let cache = Arc::new(RecordingCache::default());
    let config = Config {
        license_cache: Some(Arc::<RecordingCache>::clone(&cache)),
        ..super::test_config()
    };
    let connector = ClientConnector::new(config, "127.0.0.1:12345".parse().unwrap());
    let company = [0x0041, 0, 0xd800, 0x0042];
    let product = [0xdc00, 0, 0x0043];
    let product_info = ProductInfo {
        version: 0x60000,
        company_name: CbU32StringNullIncluded::from_wire_units(company.to_vec()),
        product_id: CbU32StringNullIncluded::from_wire_units(product.to_vec()),
    };

    answer_license_request_for_product(connector, 0, Some(certificate()), product_info);

    let lookup = cache.0.get().expect("expected a license cache lookup");
    assert_eq!(lookup.company_name.to_wire_units().as_ref(), company);
    assert_eq!(lookup.product_id.to_wire_units().as_ref(), product);
}
