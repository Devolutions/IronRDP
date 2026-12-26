use ironrdp_core::{Decode as _, Encode as _, ReadCursor, decode, encode, encode_vec};
use ironrdp_pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};
use ironrdp_pdu::rdp::server_license::cert::{CertificateType, ProprietaryCertificate, RsaPublicKey};
use ironrdp_pdu::rdp::server_license::{
    ClientLicenseInfo, ClientNewLicenseRequest, LicenseHeader, LicenseInformation, LicensePdu, PreambleFlags,
    PreambleType, PreambleVersion, ProductInfo, ServerCertificate, ServerLicenseRequest,
};
use ironrdp_str::InvalidUtf16;
use proptest::prelude::*;
use rstest::rstest;

/// The annotated Client License Information of [MS-RDPELE] 4.3, from its preamble to its MAC.
const ANNOTATED_LICENSE_INFO: &[u8] = include_bytes!("../../test_data/pdu/rdp/client_license_info.pdu");

/// The Server License Request that xrdp 0.9 sends, from its TS_SECURITY_HEADER on.
///
/// Its proprietary certificate declares a 512-bit key whose modulus has 511 significant bits.
const XRDP_LICENSE_REQUEST: &[u8] = include_bytes!("../../test_data/pdu/rdp/xrdp_license_request.pdu");

/// The zero padding that follows the modulus bytes of a proprietary certificate's public key.
const MODULUS_PADDING: [u8; 8] = [0; 8];

/// The 512-bit modulus of the proprietary certificate in MS-RDPBCGR 4.1.4, in little-endian order without its padding.
const SPEC_EXAMPLE_MODULUS: [u8; 64] = [
    0xcb, 0x81, 0xfe, 0xba, 0x6d, 0x61, 0xc3, 0x55, 0x05, 0xd5, 0x5f, 0x2e, 0x87, 0xf8, 0x71, 0x94, 0xd6, 0xf1, 0xa5,
    0xcb, 0xf1, 0x5f, 0x0c, 0x3d, 0xf8, 0x70, 0x02, 0x96, 0xc4, 0xfb, 0x9b, 0xc8, 0x3c, 0x2d, 0x55, 0xae, 0xe8, 0xff,
    0x32, 0x75, 0xea, 0x68, 0x79, 0xe5, 0xa2, 0x01, 0xfd, 0x31, 0xa0, 0xb1, 0x1f, 0x55, 0xa6, 0x1f, 0xc1, 0xf6, 0xd1,
    0x83, 0x88, 0x63, 0x26, 0x56, 0x12, 0xbc,
];

#[derive(Debug, Clone, Copy)]
enum LicenseResponse {
    NewLicenseRequest,
    LicenseInfo,
}

impl LicenseResponse {
    /// Builds the response, which encrypts the premaster secret with the server's public key.
    fn build(self, license_request: &ServerLicenseRequest) -> bool {
        let client_random = [0x11; 32];
        let premaster_secret = [0x22; 48];
        match self {
            Self::NewLicenseRequest => ClientNewLicenseRequest::from_server_license_request(
                license_request,
                &client_random,
                &premaster_secret,
                "user",
                "machine",
            )
            .is_ok(),
            Self::LicenseInfo => ClientLicenseInfo::from_server_license_request(
                license_request,
                &client_random,
                &premaster_secret,
                [0; 4],
                vec![0x33; 16],
            )
            .is_ok(),
        }
    }
}

#[rstest]
// oracle: regression crates/ironrdp-testsuite-core/test_data/fuzz_regression/pdu_decode/crash-3639648ab6730a3d8617bc39badcc741c56bdc4f
#[case::zero_modulus(vec![0; 64], false)]
// oracle: mutant a guard that rejects only a zero modulus, accepting a 256-bit key
#[case::modulus_below_512_bits(vec![0xff; 32], false)]
// oracle: mutant a guard that only compares the modulus with the premaster secret, accepting a 448-bit key
#[case::modulus_larger_than_the_premaster_secret_below_512_bits(vec![0xff; 56], false)]
// oracle: spec MS-RDPBCGR §4.1.4
#[case::modulus_of_512_bits(SPEC_EXAMPLE_MODULUS.to_vec(), true)]
fn licensing_accepts_only_moduli_of_at_least_512_bits(
    #[case] modulus: Vec<u8>,
    #[case] accepted: bool,
    #[values(LicenseResponse::NewLicenseRequest, LicenseResponse::LicenseInfo)] response: LicenseResponse,
) {
    // The certificate carries `modulus` in little-endian order, followed by its padding.
    let license_request = ServerLicenseRequest {
        license_header: LicenseHeader {
            security_header: BasicSecurityHeader {
                flags: BasicSecurityHeaderFlags::LICENSE_PKT,
            },
            preamble_message_type: PreambleType::LicenseRequest,
            preamble_flags: PreambleFlags::empty(),
            preamble_version: PreambleVersion::V3,
            preamble_message_size: 0,
        },
        server_random: vec![0x44; 32],
        product_info: ProductInfo {
            version: 0x60000,
            company_name: "Microsoft Corporation".into(),
            product_id: "A02".into(),
        },
        server_certificate: Some(ServerCertificate {
            issued_permanently: true,
            certificate: CertificateType::Proprietary(ProprietaryCertificate {
                public_key: RsaPublicKey {
                    public_exponent: 0x0001_0001,
                    modulus: [modulus.as_slice(), &MODULUS_PADDING].concat(),
                },
                signature: vec![0; 72],
            }),
        }),
        scope_list: Vec::new(),
    };

    assert_eq!(response.build(&license_request), accepted);
}

// oracle: reference neutrinolabs/xrdp@85c863dba6b2:libxrdp/xrdp_sec.c sends these bytes as g_lic1
// oracle: reference FreeRDP/FreeRDP@5998385dcc75:libfreerdp/crypto/crypto.c bounds the key by its width in bytes only
#[rstest]
fn licensing_accepts_the_xrdp_key_with_a_511_bit_modulus(
    #[values(LicenseResponse::NewLicenseRequest, LicenseResponse::LicenseInfo)] response: LicenseResponse,
) {
    let LicensePdu::ServerLicenseRequest(license_request) = decode(XRDP_LICENSE_REQUEST).unwrap() else {
        panic!("xrdp sends a Server License Request");
    };

    assert!(response.build(&license_request));
}

// oracle: spec MS-RDPELE §4.3
#[test]
fn client_license_info_reencodes_the_annotated_pdu() {
    // The sample starts at the preamble, so the TS_SECURITY_HEADER that carries SEC_LICENSE_PKT is added here.
    let pdu = [&[0x80, 0x00, 0x00, 0x00], ANNOTATED_LICENSE_INFO].concat();
    let mut cursor = ReadCursor::new(&pdu);
    let header = LicenseHeader::decode(&mut cursor).unwrap();
    let license_info = ClientLicenseInfo::decode(header, &mut cursor).unwrap();

    assert_eq!(encode_vec(&LicensePdu::from(license_info)).unwrap(), pdu);
}

// oracle: spec MS-RDPELE §2.2.2.6.1 and §2.2.2.1.1 include the UTF-16LE terminators in both byte counts.
#[rstest]
#[case::company("\u{e9}", "A", b"\x04\0\0\0\xe9\0\0\0", b"\x04\0\0\0A\0\0\0")]
#[case::product("A", "\u{1f600}", b"\x04\0\0\0A\0\0\0", b"\x06\0\0\0\x3d\xd8\0\xde\0\0")]
#[case::both("\u{e9}", "\u{1f600}", b"\x04\0\0\0\xe9\0\0\0", b"\x06\0\0\0\x3d\xd8\0\xde\0\0")]
fn license_information_unicode(
    #[case] company: &str,
    #[case] product: &str,
    #[case] company_field: &[u8],
    #[case] product_field: &[u8],
) {
    let info = LicenseInformation {
        version: 0x0006_0000,
        scope: "microsoft.com".to_owned(),
        company_name: company.into(),
        product_id: product.into(),
        license_info: vec![0xab, 0xcd],
    };
    let expected = [
        b"\0\0\x06\0\x0e\0\0\0microsoft.com\0".as_slice(),
        company_field,
        product_field,
        b"\x02\0\0\0\xab\xcd",
    ]
    .concat();

    let mut buf = vec![0; info.size()];
    let written = encode(&info, &mut buf).unwrap();
    assert_eq!(&buf[..written], expected);
    assert_eq!(info.size(), expected.len());
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn license_information_round_trips(
        company_name in "(?s:.{0,32})",
        product_id in "(?s:.{0,32})",
    ) {
        let info = LicenseInformation {
            version: 0x0006_0000,
            scope: "microsoft.com".to_owned(),
            company_name: company_name.into(),
            product_id: product_id.into(),
            license_info: vec![0xab, 0xcd],
        };

        let buf = encode_vec(&info).unwrap();
        let mut src = ReadCursor::new(&buf);
        prop_assert_eq!(LicenseInformation::decode(&mut src).unwrap(), info);
        prop_assert_eq!(src.pos(), buf.len());
    }
}

// The company has an embedded NUL and a lone high surrogate and the product ID ends in a low surrogate and a content NUL.
const UNPAIRED_FIELDS: &[u8] = b"\x0a\0\0\0A\0\0\0\0\xd8B\0\0\0\x06\0\0\0\0\xdc\0\0\0\0";

// oracle: property round-trip
#[test]
fn product_info_preserves_unpaired_surrogates() {
    let wire = [b"\0\0\x06\0".as_slice(), UNPAIRED_FIELDS].concat();
    let info = ProductInfo::decode(&mut ReadCursor::new(&wire)).unwrap();
    assert_eq!(encode_vec(&info).unwrap(), wire);
    // oracle: spec Unicode Standard §3.9, D91
    assert_eq!(info.company_name.to_native(), Err(InvalidUtf16));
    assert_eq!(info.product_id.to_native(), Err(InvalidUtf16));
    // oracle: property round-trip
    assert_eq!(info.company_name.into_wire(), b"A\0\0\0\0\xd8B\0");
}

// oracle: property round-trip
#[test]
fn license_information_preserves_unpaired_surrogates() {
    let wire = [
        b"\0\0\x06\0\x02\0\0\0x\0".as_slice(),
        UNPAIRED_FIELDS,
        b"\x01\0\0\0\xab",
    ]
    .concat();
    let info = LicenseInformation::decode(&mut ReadCursor::new(&wire)).unwrap();
    assert_eq!(encode_vec(&info).unwrap(), wire);
    // oracle: spec Unicode Standard §3.9, D91
    assert_eq!(info.company_name.to_native(), Err(InvalidUtf16));
    assert_eq!(info.product_id.to_native(), Err(InvalidUtf16));
    // oracle: property round-trip
    assert_eq!(info.company_name.into_wire(), b"A\0\0\0\0\xd8B\0");
}

// oracle: spec MS-RDPELE §2.2.2.1.1 and §2.2.2.6.1
#[rstest]
#[case::zero_length(b"\0\0\0\0")]
#[case::odd_length(b"\x05\0\0\0A\0\0\0")]
#[case::missing_terminator(b"\x02\0\0\0A\0")]
fn license_strings_require_counted_terminators(#[case] field: &[u8]) {
    let product = [b"\0\0\x06\0".as_slice(), field, b"\x04\0\0\0B\0\0\0"].concat();
    assert!(ProductInfo::decode(&mut ReadCursor::new(&product)).is_err());

    let license = [
        b"\0\0\x06\0\x02\0\0\0x\0\x04\0\0\0B\0\0\0".as_slice(),
        field,
        b"\x01\0\0\0\xab",
    ]
    .concat();
    assert!(LicenseInformation::decode(&mut ReadCursor::new(&license)).is_err());
}

// oracle: spec MS-RDPELE §2.2.2.1.1 and §2.2.2.6.1
#[test]
fn product_info_rejects_truncated_product_id() {
    let wire = b"\0\0\x06\0\x04\0\0\0A\0\0\0\x04\0\0\0B\0";
    assert!(ProductInfo::decode(&mut ReadCursor::new(wire)).is_err());
}

// oracle: spec MS-RDPELE §2.2.2.6.1 requires a four-byte cbLicenseInfo after the product ID.
#[test]
fn license_information_rejects_truncated_payload_length() {
    let wire = b"\0\0\x06\0\x02\0\0\0x\0\x04\0\0\0A\0\0\0\x04\0\0\0B\0\0\0\x01\0\0";
    assert!(LicenseInformation::decode(&mut ReadCursor::new(wire)).is_err());
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn product_info_round_trips(
        company_name in "(?s:.{0,32})",
        product_id in "(?s:.{0,32})",
    ) {
        let product = ProductInfo {
            version: 0x0006_0000,
            company_name: company_name.into(),
            product_id: product_id.into(),
        };
        let buf = encode_vec(&product).unwrap();
        prop_assert_eq!(ProductInfo::decode(&mut ReadCursor::new(&buf)).unwrap(), product);
    }
}

// oracle: mutant reject exactly 1024 bytes or allow either field to exceed that limit.
#[rstest]
#[case::at_limit(511, 511, true)]
#[case::company_over_limit(512, 1, false)]
#[case::product_over_limit(1, 512, false)]
fn product_info_limits_include_terminators(#[case] company: usize, #[case] product: usize, #[case] accepted: bool) {
    let info = ProductInfo {
        version: 0x0006_0000,
        company_name: "A".repeat(company).into(),
        product_id: "B".repeat(product).into(),
    };
    let wire = encode_vec(&info).unwrap();
    assert_eq!(ProductInfo::decode(&mut ReadCursor::new(&wire)).is_ok(), accepted);
}
