//! Tests for resilient capability-set decoding, per the
//! "Enumeration-like types should allow resilient parsing" section of
//! `crates/ironrdp-pdu/README.md`.
//!
//! Two properties matter:
//!
//! - an unrecognized `CapabilityVersion` decodes into a
//!   `RawCapabilitySet` whose `.parsed()` returns `None`, instead of
//!   failing the whole PDU;
//! - the original wire bytes (including the version value) are preserved so
//!   that `encode(decode(m)) == m`.

use ironrdp_core::{ReadCursor, decode, decode_cursor, encode_vec};
use ironrdp_egfx::pdu::{
    CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitiesV11Flags, CapabilitySet, CapabilityVersion, GfxPdu,
    Guid, RawCapabilitySet,
};
use proptest::{prelude::*, sample::select};

/// The default encoder global context of Windows App is `{69754bc2-6052-4a43-9261-bc80310fa829}`.
pub(super) const GLOBAL_CONTEXT: Guid = Guid::from_fields(
    0x6975_4bc2,
    0x6052,
    0x4a43,
    [0x92, 0x61, 0xbc, 0x80, 0x31, 0x0f, 0xa8, 0x29],
);
/// The DirectStream encoder local context is `{1b2ac62b-8902-4341-9f34-c72c0ab8993e}`.
pub(super) const LOCAL_CONTEXT: Guid = Guid::from_fields(
    0x1b2a_c62b,
    0x8902,
    0x4341,
    [0x9f, 0x34, 0xc7, 0x2c, 0x0a, 0xb8, 0x99, 0x3e],
);

/// Wire form of a version 12.1 set carrying [`GLOBAL_CONTEXT`] and [`LOCAL_CONTEXT`].
#[rustfmt::skip]
const V12_1_WIRE: [u8; 40] = [
    0x00, 0x01, 0x0c, 0x00, // version: 0x000C0100
    0x20, 0x00, 0x00, 0x00, // capsDataLength: 32
    // EncoderGlobalContext: Data1 and Data2 and Data3 little-endian, then Data4.
    0xc2, 0x4b, 0x75, 0x69, 0x52, 0x60, 0x43, 0x4a, 0x92, 0x61, 0xbc, 0x80, 0x31, 0x0f, 0xa8, 0x29,
    // EncoderLocalContext
    0x2b, 0xc6, 0x2a, 0x1b, 0x02, 0x89, 0x41, 0x43, 0x9f, 0x34, 0xc7, 0x2c, 0x0a, 0xb8, 0x99, 0x3e,
];

/// Build a raw `RDPGFX_CAPS_ADVERTISE_PDU` carrying a single capset:
/// `capsSetCount=1` then `version`, `dataLength`, `data`.
fn raw_advertise_one(version: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(2 + 8 + data.len());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&version.to_le_bytes());
    let len = u32::try_from(data.len()).expect("test data length fits u32");
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

/// Choose a random version with a bias towards well-known ones.
fn version() -> impl Strategy<Value = u32> {
    prop_oneof![
        select::<u32>(&[
            CapabilityVersion::V8.0,
            CapabilityVersion::V8_1.0,
            CapabilityVersion::V10.0,
            CapabilityVersion::V10_1.0,
            CapabilityVersion::V10_2.0,
            CapabilityVersion::V10_3.0,
            CapabilityVersion::V10_4.0,
            CapabilityVersion::V10_5.0,
            CapabilityVersion::V10_6.0,
            CapabilityVersion::V10_6_ERR.0,
            CapabilityVersion::V10_7.0,
            CapabilityVersion::V11_1.0,
            CapabilityVersion::V11_2.0,
            CapabilityVersion::V11_3.0,
            CapabilityVersion::V11_5.0,
            CapabilityVersion::V12_1.0,
            CapabilityVersion::V12_2.0,
            CapabilityVersion::V12_3.0,
        ]),
        any::<u32>(),
    ]
}

/// `encode(decode(wire)) == wire` for any version and any payload.
#[test]
fn capability_set_roundtrips() {
    proptest!(|(
        version in version(),
        data in proptest::collection::vec(any::<u8>(), 0..32usize),
    )| {
        let wire = raw_advertise_one(version, &data);
        let pdu: CapabilitiesAdvertisePdu = decode(&wire).expect("decode must tolerate unknown version");

        let cap = &pdu.0[0];
        if cap.version.is_known() {
            // `parsed()` may fail because of invalid data format (length, etc) for known versions.
            if let Ok(parsed) = cap.parsed() {
                prop_assert!(parsed.is_some());
            }
        } else {
            // `parsed()` never fails for unknown versions.
            prop_assert!(cap.parsed().expect("parsed never errors for unknown versions").is_none());
        }

        let re_encoded = encode_vec(&pdu).expect("encode must succeed");
        prop_assert_eq!(re_encoded, wire);
    });
}

// oracle: reference rdclientax.dll 2.0.1747.0 PrepareV12_1 at 0x180743100 (contexts at data offsets 0 and 16,
// parsed with the GUID map at 0x180925F08) and the decoder constructor at 0x180719F30 (capsDataLength 32)
#[test]
fn v12_1_carries_global_then_local_encoder_context() {
    let cap = CapabilitySet::V12_1 {
        global_context: GLOBAL_CONTEXT,
        local_context: LOCAL_CONTEXT,
    };

    let raw = RawCapabilitySet::from(&cap);

    assert_eq!(encode_vec(&raw).expect("encode"), V12_1_WIRE);
    let decoded: RawCapabilitySet = decode(&V12_1_WIRE).expect("decode");
    assert_eq!(decoded.parsed().expect("parse"), Some(cap));
}

// oracle: reference rdclientax.dll 2.0.1747.0 advertise encoder at 0x180755240 (capsSetCount counts only the sets
// before the extended bytes appended at the end)
#[test]
fn advertise_counts_only_the_sets_before_the_extended_ones() {
    let pdu = CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::SMALL_CACHE,
    }])
    .with_extended(&[CapabilitySet::V12_1 {
        global_context: GLOBAL_CONTEXT,
        local_context: LOCAL_CONTEXT,
    }]);

    #[rustfmt::skip]
    let mut expected = vec![
        0x01, 0x00, // capsSetCount
        0x04, 0x00, 0x08, 0x00, // version: RDPGFX_CAPVERSION_8
        0x04, 0x00, 0x00, 0x00, // capsDataLength
        0x02, 0x00, 0x00, 0x00, // flags: RDPGFX_CAPS_FLAG_SMALL_CACHE
    ];
    expected.extend_from_slice(&V12_1_WIRE);
    assert_eq!(encode_vec(&pdu).expect("encode"), expected);
}

// oracle: reference rdclientax.dll 2.0.1747.0 advertise encoder at 0x180755240 (pduLength covers the extended sets)
#[test]
fn graphics_pdu_takes_extended_sets_up_to_its_length() {
    #[rustfmt::skip]
    let mut wire = vec![
        0x12, 0x00, // cmdId: RDPGFX_CMDID_CAPSADVERTISE
        0x00, 0x00, // flags
        0x3e, 0x00, 0x00, 0x00, // pduLength: 8 + 2 + 12 + 40
        0x01, 0x00, // capsSetCount
        0x04, 0x00, 0x08, 0x00, // version: RDPGFX_CAPVERSION_8
        0x04, 0x00, 0x00, 0x00, // capsDataLength
        0x00, 0x00, 0x00, 0x00, // flags
    ];
    wire.extend_from_slice(&V12_1_WIRE);
    // The next PDU in the same buffer must stay unread.
    wire.extend_from_slice(&[0x0d, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00]);

    let mut cursor = ReadCursor::new(&wire);
    let pdu: GfxPdu = decode_cursor(&mut cursor).expect("decode");

    let GfxPdu::CapabilitiesAdvertise(advertise) = pdu else {
        panic!("expected a capabilities advertise, got {pdu:?}");
    };
    assert_eq!(advertise.0.len(), 1);
    assert_eq!(
        advertise.1,
        [RawCapabilitySet::new(
            CapabilityVersion::V12_1,
            V12_1_WIRE[8..].to_vec()
        )]
    );
    assert_eq!(cursor.remaining(), [0x0d, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00]);
}

/// `encode(decode(wire)) == wire` for counted and extended sets of any version.
// oracle: property round-trip
#[test]
fn advertise_with_extended_sets_roundtrips() {
    proptest!(|(
        counted in proptest::collection::vec(set(), 0..4usize),
        extended in proptest::collection::vec(set(), 0..4usize),
    )| {
        let mut wire = u16::try_from(counted.len()).expect("few sets").to_le_bytes().to_vec();
        for (version, data) in counted.iter().chain(&extended) {
            wire.extend_from_slice(&version.to_le_bytes());
            wire.extend_from_slice(&u32::try_from(data.len()).expect("short data").to_le_bytes());
            wire.extend_from_slice(data);
        }

        let pdu: CapabilitiesAdvertisePdu = decode(&wire).expect("decode");

        prop_assert_eq!(pdu.0.len(), counted.len());
        prop_assert_eq!(pdu.1.len(), extended.len());
        prop_assert_eq!(encode_vec(&pdu).expect("encode"), wire);
    });

    fn set() -> impl Strategy<Value = (u32, Vec<u8>)> {
        (version(), proptest::collection::vec(any::<u8>(), 0..40usize))
    }
}

// oracle: reference rdclientax.dll 2.0.1747.0 counted capability table at 0x1809D1F90 (11.1/11.2/11.3/11.5 carry 4-byte flags; 11.4 carries 8 bytes and stays raw)
#[test]
fn v11_capability_sets_roundtrip_and_retain_unknown_bits() {
    let cases = [
        (
            CapabilitySet::V11_1 {
                flags: CapabilitiesV11Flags::SMALL_CACHE | CapabilitiesV11Flags::SCP_DISABLE,
            },
            0x000B_0101u32,
            0x0000_0102u32,
        ),
        (
            CapabilitySet::V11_2 {
                flags: CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::from_bits_retain(0x0200),
            },
            0x000B_0200u32,
            0x0000_0600u32,
        ),
        (
            CapabilitySet::V11_3 {
                flags: CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::AVCMM_ENABLE,
            },
            0x000B_0300u32,
            0x0000_0C00u32,
        ),
        (
            CapabilitySet::V11_5 {
                flags: CapabilitiesV11Flags::HEVC_ENABLE | CapabilitiesV11Flags::HEVC_I444,
            },
            0x000B_0500u32,
            0x0000_2400u32,
        ),
    ];

    for (cap, expected_version, expected_flags) in cases {
        let mut expected_wire = Vec::with_capacity(12);
        expected_wire.extend_from_slice(&expected_version.to_le_bytes());
        expected_wire.extend_from_slice(&4u32.to_le_bytes());
        expected_wire.extend_from_slice(&expected_flags.to_le_bytes());

        let raw = RawCapabilitySet::from(&cap);
        assert_eq!(encode_vec(&raw).expect("encode v11"), expected_wire);

        let decoded: RawCapabilitySet = decode(&expected_wire).expect("decode v11");
        assert_eq!(decoded.parsed().expect("parse v11"), Some(cap));
    }

    // Version 11.4 (0x000B0400, 8 bytes) remains an unparsed RawCapabilitySet.
    let v11_4_wire = raw_advertise_one(0x000B_0400, &[0x00, 0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let pdu: CapabilitiesAdvertisePdu = decode(&v11_4_wire).expect("decode v11.4");
    assert_eq!(pdu.0[0].parsed().expect("parse v11.4"), None);
    assert_eq!(encode_vec(&pdu).expect("re-encode v11.4"), v11_4_wire);
}
