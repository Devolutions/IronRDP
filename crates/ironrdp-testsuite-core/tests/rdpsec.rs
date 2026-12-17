use std::borrow::Cow;

use ironrdp_core::{ReadCursor, decode, decode_cursor, encode_vec};
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader};
use ironrdp_pdu::gcc::{EncryptionLevel, EncryptionMethod};
use ironrdp_pdu::mcs::{
    DisconnectProviderUltimatum, DisconnectReason, McsMessage, SendDataIndication, SendDataRequest,
};
use ironrdp_pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};
use ironrdp_pdu::x224::X224;
use ironrdp_rdpsec::{SecurityError, SharedSecurity};
use md5::{Digest as _, Md5};
use proptest::prelude::*;
use rc4::{KeyInit as _, Rc4, StreamCipher as _};
use rstest::rstest;
use sha1::{Digest as _, Sha1};

const PAD1: [u8; 40] = [0x36; 40];
const PAD2: [u8; 48] = [0x5c; 48];
const SALT_40: [u8; 3] = [0xd1, 0x26, 0x9e];
const IO_CHANNEL: u16 = 1003;
const SVC_CHANNEL: u16 = 1004;
const MSG_CHANNEL: u16 = 1005;
const USER_CHANNEL: u16 = 1002;
const KEY_UPDATE_INTERVAL: u32 = 4096;

/// Independent server-side Standard RDP Security reference model matching MS-RDPBCGR §5.3.5–§5.3.7.
struct ServerPeer {
    sign_key: Vec<u8>,
    salt_len: usize,
    // Client-to-server stream ("ZZZ") used by the server to decrypt client sends.
    recv_initial: Vec<u8>,
    recv_key: Vec<u8>,
    recv_cipher: Rc4,
    recv_count: u32,
    // Server-to-client stream ("YY") used by the server to encrypt server sends.
    send_initial: Vec<u8>,
    send_key: Vec<u8>,
    send_cipher: Rc4,
    send_count: u32,
}

impl ServerPeer {
    fn new(client_random: &[u8; 32], server_random: &[u8; 32], method: EncryptionMethod) -> Self {
        let salt_len = match method {
            EncryptionMethod::BIT_40 => 3,
            EncryptionMethod::BIT_56 => 1,
            EncryptionMethod::BIT_128 => 0,
            other => panic!("unexpected encryption method: {other:?}"),
        };
        let key_len = if salt_len == 0 { 16 } else { 8 };
        let md5 = |data: &[u8]| -> [u8; 16] {
            let mut hasher = Md5::new();
            hasher.update(data);
            hasher.finalize().into()
        };
        let sha1 = |data: &[u8]| -> [u8; 20] {
            let mut hasher = Sha1::new();
            hasher.update(data);
            hasher.finalize().into()
        };
        let salted_hash = |master: &[u8], tag: &[u8]| -> [u8; 16] {
            let digest = sha1(&[tag, master, client_random, server_random].concat());
            md5(&[master, &digest].concat())
        };
        let reduce = |mut key: [u8; 16]| -> Vec<u8> {
            key[..salt_len].copy_from_slice(&SALT_40[..salt_len]);
            key[..key_len].to_vec()
        };
        let pre = [&client_random[..24], &server_random[..24]].concat();
        let master = [
            salted_hash(&pre, b"A"),
            salted_hash(&pre, b"BB"),
            salted_hash(&pre, b"CCC"),
        ]
        .concat();
        let final_hash = |tag: &[u8]| md5(&[&salted_hash(&master, tag)[..], client_random, server_random].concat());

        let sign_key = reduce(salted_hash(&master, b"X"));
        let recv_key = reduce(final_hash(b"ZZZ"));
        let send_key = reduce(final_hash(b"YY"));
        Self {
            sign_key,
            salt_len,
            recv_cipher: Rc4::new_from_slice(&recv_key).expect("valid RC4 key"),
            recv_initial: recv_key.clone(),
            recv_key,
            recv_count: 0,
            send_cipher: Rc4::new_from_slice(&send_key).expect("valid RC4 key"),
            send_initial: send_key.clone(),
            send_key,
            send_count: 0,
        }
    }

    fn mac(&self, data: &[u8], count: Option<u32>) -> [u8; 8] {
        let mut sha = Sha1::new();
        sha.update(&self.sign_key);
        sha.update(PAD1);
        sha.update(u32::try_from(data.len()).expect("frame fits in u32").to_le_bytes());
        sha.update(data);
        if let Some(count) = count {
            sha.update(count.to_le_bytes());
        }
        let mut md = Md5::new();
        md.update(&self.sign_key);
        md.update(PAD2);
        md.update(sha.finalize());
        md.finalize()[..8].try_into().expect("MD5 digest is 16 bytes")
    }

    fn advance_stream(initial: &[u8], key: &mut [u8], cipher: &mut Rc4, count: &mut u32, salt_len: usize) {
        *count = count.wrapping_add(1);
        if !(*count).is_multiple_of(KEY_UPDATE_INTERVAL) {
            return;
        }
        let mut sha = Sha1::new();
        sha.update(initial);
        sha.update(PAD1);
        sha.update(&*key);
        let mut md = Md5::new();
        md.update(initial);
        md.update(PAD2);
        md.update(sha.finalize());
        let next = md.finalize();
        key.copy_from_slice(&next[..initial.len()]);
        Rc4::new_from_slice(key).expect("valid RC4 key").apply_keystream(key);
        key[..salt_len].copy_from_slice(&SALT_40[..salt_len]);
        *cipher = Rc4::new_from_slice(key).expect("valid RC4 key");
    }

    fn decrypt_from_client(&mut self, wire_mac: &[u8], cipher: &[u8], salted: bool) -> Vec<u8> {
        let mut plain = cipher.to_vec();
        self.recv_cipher.apply_keystream(&mut plain);
        let expected = self.mac(&plain, salted.then_some(self.recv_count));
        assert_eq!(wire_mac, expected, "client MAC did not match reference server");
        Self::advance_stream(
            &self.recv_initial,
            &mut self.recv_key,
            &mut self.recv_cipher,
            &mut self.recv_count,
            self.salt_len,
        );
        plain
    }

    fn encrypt_to_client(&mut self, plain: &[u8], salted: bool) -> ([u8; 8], Vec<u8>) {
        let mac = self.mac(plain, salted.then_some(self.send_count));
        let mut cipher = plain.to_vec();
        self.send_cipher.apply_keystream(&mut cipher);
        Self::advance_stream(
            &self.send_initial,
            &mut self.send_key,
            &mut self.send_cipher,
            &mut self.send_count,
            self.salt_len,
        );
        (mac, cipher)
    }
}

fn enable_salted_checksum(client: &SharedSecurity, server: &mut ServerPeer) {
    // Minimal Share Control Confirm Active PDU (version 1, PDUTYPE_CONFIRMACTIVEPDU = 3 -> [0x13, 0]).
    let confirm = encode_vec(&X224(SendDataRequest {
        initiator_id: USER_CHANNEL,
        channel_id: IO_CHANNEL,
        user_data: Cow::Borrowed(&[6, 0, 0x13, 0, 0, 0]),
    }))
    .expect("encode confirm active");
    let wire = client
        .encrypt_confirm_active(&confirm, IO_CHANNEL, true)
        .expect("encrypt confirm active");
    let X224(req) = decode::<X224<SendDataRequest<'_>>>(&wire).expect("decode confirm active");
    let mut cursor = ReadCursor::new(&req.user_data);
    let header = decode_cursor::<BasicSecurityHeader>(&mut cursor).expect("decode security header");
    assert_eq!(header.flags, BasicSecurityHeaderFlags::ENCRYPT);
    let (mac, cipher) = cursor.remaining().split_at(8);
    assert_eq!(server.decrypt_from_client(mac, cipher, false), &[6, 0, 0x13, 0, 0, 0]);
}

fn valid_config_strategy() -> impl Strategy<Value = (EncryptionMethod, EncryptionLevel)> {
    prop_oneof![
        Just((EncryptionMethod::BIT_40, EncryptionLevel::Low)),
        Just((EncryptionMethod::BIT_40, EncryptionLevel::ClientCompatible)),
        Just((EncryptionMethod::BIT_56, EncryptionLevel::Low)),
        Just((EncryptionMethod::BIT_56, EncryptionLevel::ClientCompatible)),
        Just((EncryptionMethod::BIT_128, EncryptionLevel::Low)),
        Just((EncryptionMethod::BIT_128, EncryptionLevel::ClientCompatible)),
        Just((EncryptionMethod::BIT_128, EncryptionLevel::High)),
    ]
}

fn disconnect_reason_strategy() -> impl Strategy<Value = DisconnectReason> {
    prop_oneof![
        Just(DisconnectReason::DomainDisconnected),
        Just(DisconnectReason::ProviderInitiated),
        Just(DisconnectReason::TokenPurged),
        Just(DisconnectReason::UserRequested),
        Just(DisconnectReason::ChannelPurged),
    ]
}

fn payload_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        Just(Vec::new()),
        prop::collection::vec(any::<u8>(), 1..=32),
        // Span the 127-byte PER short-to-long length transition.
        prop::collection::vec(any::<u8>(), 115..=140),
        prop::collection::vec(any::<u8>(), 256..=1024),
    ]
}

fn non_encrypt_message_flags_strategy() -> impl Strategy<Value = BasicSecurityHeaderFlags> {
    prop_oneof![
        Just(BasicSecurityHeaderFlags::AUTODETECT_RSP),
        Just(BasicSecurityHeaderFlags::TRANSPORT_RSP),
        Just(BasicSecurityHeaderFlags::AUTODETECT_REQ),
        Just(BasicSecurityHeaderFlags::TRANSPORT_REQ),
        Just(BasicSecurityHeaderFlags::HEARTBEAT),
        Just(BasicSecurityHeaderFlags::INFO_PKT),
    ]
}

#[derive(Debug, Clone)]
enum OutboundX224Item {
    Io {
        pdu_type: [u8; 2],
        tail: Vec<u8>,
    },
    StaticChannel {
        channel_id: u16,
        payload: Vec<u8>,
    },
    MessageChannel {
        flags: BasicSecurityHeaderFlags,
        body: Vec<u8>,
    },
}

fn outbound_x224_item_strategy() -> impl Strategy<Value = OutboundX224Item> {
    prop_oneof![
        (
            (1u16..=u16::MAX).prop_map(u16::to_le_bytes),
            prop::collection::vec(any::<u8>(), 0..=160),
        )
            .prop_map(|(pdu_type, tail)| OutboundX224Item::Io { pdu_type, tail }),
        (
            prop_oneof![Just(SVC_CHANNEL), Just(1006u16)],
            prop_oneof![
                // Payloads whose prefix looks like SEC_ENCRYPT or zero flagsHi must still encrypt cleanly.
                Just(vec![0x08, 0x00, 0x00, 0x00, 0x01, 0x02]),
                prop::collection::vec(any::<u8>(), 0..=160),
            ],
        )
            .prop_map(|(channel_id, payload)| OutboundX224Item::StaticChannel { channel_id, payload }),
        (
            non_encrypt_message_flags_strategy(),
            prop::collection::vec(any::<u8>(), 0..=160),
        )
            .prop_map(|(flags, body)| OutboundX224Item::MessageChannel { flags, body }),
    ]
}

#[derive(Debug, Clone)]
enum InboundFrameSpec {
    FastPathEncrypted {
        salted: bool,
        payload: Vec<u8>,
    },
    FastPathPlainLow {
        payload: Vec<u8>,
    },
    X224IoEncrypted {
        salted: bool,
        payload: Vec<u8>,
    },
    X224StaticEncrypted {
        salted: bool,
        payload: Vec<u8>,
    },
    X224MessageEncrypted {
        flags: BasicSecurityHeaderFlags,
        salted: bool,
        payload: Vec<u8>,
    },
    X224MessagePlainOptional {
        flags: BasicSecurityHeaderFlags,
        payload: Vec<u8>,
    },
    X224License {
        encrypted: bool,
        salted: bool,
        payload: Vec<u8>,
    },
    X224Redirection {
        with_encrypt_flag: bool,
        salted: bool,
        payload: Vec<u8>,
    },
    X224PlainLow {
        channel_id: u16,
        payload: Vec<u8>,
    },
    Disconnect(DisconnectReason),
}

fn inbound_frame_spec_strategy() -> impl Strategy<Value = InboundFrameSpec> {
    prop_oneof![
        (any::<bool>(), payload_strategy())
            .prop_map(|(salted, payload)| InboundFrameSpec::FastPathEncrypted { salted, payload }),
        payload_strategy().prop_map(|payload| InboundFrameSpec::FastPathPlainLow { payload }),
        (any::<bool>(), payload_strategy())
            .prop_map(|(salted, payload)| InboundFrameSpec::X224IoEncrypted { salted, payload }),
        (any::<bool>(), payload_strategy())
            .prop_map(|(salted, payload)| InboundFrameSpec::X224StaticEncrypted { salted, payload }),
        (non_encrypt_message_flags_strategy(), any::<bool>(), payload_strategy())
            .prop_map(|(flags, salted, payload)| InboundFrameSpec::X224MessageEncrypted { flags, salted, payload }),
        (
            prop_oneof![
                Just(BasicSecurityHeaderFlags::AUTODETECT_REQ),
                Just(BasicSecurityHeaderFlags::TRANSPORT_REQ),
                Just(BasicSecurityHeaderFlags::HEARTBEAT),
            ],
            payload_strategy(),
        )
            .prop_map(|(flags, payload)| InboundFrameSpec::X224MessagePlainOptional { flags, payload }),
        (any::<bool>(), any::<bool>(), payload_strategy()).prop_map(|(encrypted, salted, payload)| {
            InboundFrameSpec::X224License {
                encrypted,
                salted,
                payload,
            }
        }),
        (any::<bool>(), any::<bool>(), payload_strategy()).prop_map(|(with_encrypt_flag, salted, payload)| {
            InboundFrameSpec::X224Redirection {
                with_encrypt_flag,
                salted,
                payload,
            }
        }),
        (prop_oneof![Just(IO_CHANNEL), Just(SVC_CHANNEL)], payload_strategy())
            .prop_map(|(channel_id, payload)| InboundFrameSpec::X224PlainLow { channel_id, payload }),
        disconnect_reason_strategy().prop_map(InboundFrameSpec::Disconnect),
    ]
}

fn security(method: EncryptionMethod) -> SharedSecurity {
    SharedSecurity::new(&[0x11; 32], &[0x22; 32], method, EncryptionLevel::ClientCompatible).unwrap()
}

// oracle: spec MS-RDPBCGR §5.3.6.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
// oracle: mutant allowing reuse of a clone after authentication failed.
#[test]
fn incorrect_mac_invalidates_every_handle() {
    let receiver = security(EncryptionMethod::BIT_128);
    let other = receiver.clone();
    let mut frame = hex::decode("800d47973a183602ec18954fb4").unwrap();
    frame[2] ^= 1;
    assert_eq!(
        receiver.decrypt_frame(Action::FastPath, &frame, None, None),
        Err(SecurityError::InvalidMac)
    );
    frame[2] ^= 1;
    assert_eq!(
        other.decrypt_frame(Action::FastPath, &frame, None, None),
        Err(SecurityError::InvalidState)
    );
}

// oracle: spec MS-RDPBCGR §2.2.1.4.3 and §5.3.6
#[rstest]
// oracle: mutant accepting FIPS as an RC4 method.
#[case::fips(EncryptionMethod::FIPS, EncryptionLevel::Fips)]
#[case::weak_key_at_high_level(EncryptionMethod::BIT_40, EncryptionLevel::High)]
#[case::unencrypted_level(EncryptionMethod::BIT_128, EncryptionLevel::None)]
#[case::multiple_methods(EncryptionMethod::BIT_40 | EncryptionMethod::BIT_56, EncryptionLevel::ClientCompatible)]
fn rejects_unsupported_server_selections(#[case] method: EncryptionMethod, #[case] level: EncryptionLevel) {
    let result = SharedSecurity::new(&[1; 32], &[2; 32], method, level);
    assert_eq!(result.unwrap_err(), SecurityError::UnsupportedMethod);
}

// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(
    EncryptionMethod::BIT_40,
    "7966996ed0fa7cdcc2931e1f6af814fedebb8d3a6f5843cd9c320a65b5fdf33796b66f8289d0930a04437054885a0dac2b96bb",
    "8a6d00c5c5c3440c09395fcf6a56"
)]
#[case::rc4_56(
    EncryptionMethod::BIT_56,
    "c9ea0b22a9b2459d5e7848160231d5da8420e6404d4f639678f874ccb719e852d53d14c59f8d08efcc4a897ccec7d48c63e388",
    "17a259ad95b855575c1995d3c003"
)]
#[case::rc4_128(
    EncryptionMethod::BIT_128,
    "fd0f1dc6ebd35d7973ad9f310777d0ff56d1458a4f0f669d115f7c2ac2f4b36706f6fd94586a3b0dafb0f1866d663432f10ebf",
    "588df2abacc2a46ab84d7a0405ab"
)]
fn consecutive_client_packets_match_reference(
    #[case] method: EncryptionMethod,
    #[case] first: &str,
    #[case] second: &str,
) {
    let client = security(method);
    let a = client
        .encrypt_with_header(b"\x40\0\0\0The quick brown fox jumps over the lazy dog")
        .unwrap();
    let b = client.encrypt_with_header(b"\x80\0\0\0second").unwrap();
    assert_eq!(&a[4..], hex::decode(first).unwrap());
    assert_eq!(&b[4..], hex::decode(second).unwrap());
}

// oracle: spec MS-RDPBCGR §5.3.7.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(EncryptionMethod::BIT_40, 0xc1, 0xa7)]
#[case::rc4_56(EncryptionMethod::BIT_56, 0xb3, 0x02)]
#[case::rc4_128(EncryptionMethod::BIT_128, 0x3c, 0x91)]
fn client_changes_keys_after_4096_sends(#[case] method: EncryptionMethod, #[case] last: u8, #[case] next: u8) {
    let client = security(method);
    let send = || client.encrypt_frame(&[4, 3, 0x60], 1003, None).unwrap()[10];
    for _ in 0..4095 {
        send();
    }
    assert_eq!(send(), last);
    assert_eq!(send(), next);
}

// oracle: spec MS-RDPBCGR §5.3.6.1.1 and §5.3.7.1
// oracle: reference crates/ironrdp-testsuite-core/tests/rdpsec_vectors.py
#[rstest]
#[case::rc4_40(
    EncryptionMethod::BIT_40,
    "d1269ed7a1eaaae7",
    "c68e820761874bb9",
    "c00dac5ed4da4e18a96a05576b",
    "c00d8f2184c9b0c1df44cb3817"
)]
#[case::rc4_56(
    EncryptionMethod::BIT_56,
    "d177d2d7a1eaaae7",
    "a8588cefec17bc71",
    "c00d59e240f36ed553d1894ab3",
    "c00dcbe0fb82a251135050ce79"
)]
#[case::rc4_128(
    EncryptionMethod::BIT_128,
    "5f77d2d7a1eaaae7751dd13206e55d75",
    "47973a183602ec18",
    "c00deeb88aedca94119ef40052",
    "c00d1cb8898e0f80a647251c84"
)]
fn server_key_changes_without_resetting_the_salted_count(
    #[case] method: EncryptionMethod,
    #[case] server_key: &str,
    #[case] mac: &str,
    #[case] first: &str,
    #[case] second: &str,
) {
    let client = security(method);
    let receive = |frame: &[u8]| {
        let (plain, _) = client.decrypt_frame(Action::FastPath, frame, None, None).unwrap();
        assert_eq!(plain.as_ref(), &[0, 5, 3, 0, 0]);
    };
    // Generate only the repeated prefix with RustCrypto instead of storing 4,096 encrypted updates.
    let mut server = Rc4::new_from_slice(&hex::decode(server_key).unwrap()).unwrap();
    let mut frame = [0x80, 13, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0];
    hex::decode_to_slice(mac, &mut frame[2..10]).unwrap();
    for _ in 0..4096 {
        let mut packet = frame;
        server.apply_keystream(&mut packet[10..]);
        receive(&packet);
    }
    receive(&hex::decode(first).unwrap());
    receive(&hex::decode(second).unwrap());
}

// oracle: spec MS-RDPBCGR §2.2.2.3
#[test]
fn disconnect_ultimatum_is_unchanged_by_decryption() {
    let frame = encode_vec(&X224(DisconnectProviderUltimatum {
        reason: DisconnectReason::UserRequested,
    }))
    .unwrap();
    let (plain, byte_count) = security(EncryptionMethod::BIT_128)
        .decrypt_frame(Action::X224, &frame, None, None)
        .unwrap();
    assert_eq!(plain.as_ref(), frame);
    assert_eq!(byte_count, frame.len());
}

// oracle: spec MS-RDPBCGR §2.2.8.1.2, §5.3.6 and §5.3.8
// oracle: property round-trip
proptest! {
    #[test]
    fn encrypt_frame_fast_path_round_trips_against_reference_server(
        client_random in any::<[u8; 32]>(),
        server_random in any::<[u8; 32]>(),
        (method, level) in valid_config_strategy(),
        salted in any::<bool>(),
        num_events in 1u8..=u8::MAX,
        payload in payload_strategy(),
    ) {
        let client = SharedSecurity::new(&client_random, &server_random, method, level).expect("valid config");
        let mut server = ServerPeer::new(&client_random, &server_random, method);
        if salted {
            enable_salted_checksum(&client, &mut server);
        }

        // Empty input passes through without consuming a packet from the RC4 stream.
        prop_assert!(
            client
                .encrypt_frame(&[], IO_CHANNEL, Some(MSG_CHANNEL))
                .expect("empty passthrough")
                .is_empty()
        );

        let mut body = Vec::with_capacity(usize::from(15 < num_events) + payload.len());
        let inline_count = if num_events <= 15 {
            num_events
        } else {
            body.push(num_events);
            0
        };
        body.extend_from_slice(&payload);

        let mut plain_frame = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), body.len()))
            .expect("encode fast-path header");
        plain_frame[0] |= inline_count << 2;
        plain_frame.extend_from_slice(&body);

        let protected = client
            .encrypt_frame(&plain_frame, IO_CHANNEL, Some(MSG_CHANNEL))
            .expect("encrypt fast-path frame");
        prop_assert_eq!(protected[0] & 0x3c, inline_count << 2);

        let mut cursor = ReadCursor::new(&protected);
        let wire_header = decode_cursor::<FastPathHeader>(&mut cursor).expect("decode protected fast-path header");
        prop_assert!(wire_header.flags.contains(EncryptionFlags::ENCRYPTED));
        prop_assert_eq!(wire_header.flags.contains(EncryptionFlags::SECURE_CHECKSUM), salted);
        prop_assert_eq!(wire_header.data_length, cursor.remaining().len());
        let (mac, cipher) = cursor.remaining().split_at(8);
        let decrypted = server.decrypt_from_client(mac, cipher, salted);
        prop_assert_eq!(decrypted, body);
    }
}

// oracle: spec MS-RDPBCGR §2.2.2.3, §5.3.6 and §5.3.8
// oracle: property round-trip
proptest! {
    #[test]
    fn encrypt_frame_x224_batches_round_trip_against_reference_server(
        client_random in any::<[u8; 32]>(),
        server_random in any::<[u8; 32]>(),
        (method, level) in valid_config_strategy(),
        salted in any::<bool>(),
        items in prop::collection::vec(outbound_x224_item_strategy(), 1..=6),
        reason in disconnect_reason_strategy(),
    ) {
        let client = SharedSecurity::new(&client_random, &server_random, method, level).expect("valid config");
        let mut server = ServerPeer::new(&client_random, &server_random, method);
        if salted {
            enable_salted_checksum(&client, &mut server);
        }

        // A standalone Disconnect Provider Ultimatum passes through unchanged and does not advance RC4.
        let ultimatum = encode_vec(&X224(DisconnectProviderUltimatum { reason })).expect("encode ultimatum");
        prop_assert_eq!(
            client
                .encrypt_frame(&ultimatum, IO_CHANNEL, Some(MSG_CHANNEL))
                .expect("ultimatum passthrough"),
            ultimatum
        );

        let mut batch = Vec::new();
        let mut expected = Vec::with_capacity(items.len());
        for item in items {
            let (channel_id, wire_user_data, expected_flags, expected_plain) = match item {
                OutboundX224Item::Io { pdu_type, tail } => {
                    let mut data = Vec::with_capacity(4 + tail.len());
                    data.extend_from_slice(&[0x10, 0x00]);
                    data.extend_from_slice(&pdu_type);
                    data.extend_from_slice(&tail);
                    (IO_CHANNEL, data.clone(), BasicSecurityHeaderFlags::empty(), data)
                }
                OutboundX224Item::StaticChannel { channel_id, payload } => {
                    (channel_id, payload.clone(), BasicSecurityHeaderFlags::empty(), payload)
                }
                OutboundX224Item::MessageChannel { flags, body } => {
                    let mut data = encode_vec(&BasicSecurityHeader { flags }).expect("encode basic header");
                    data.extend_from_slice(&body);
                    (MSG_CHANNEL, data, flags, body)
                }
            };
            batch.extend_from_slice(
                &encode_vec(&X224(SendDataRequest {
                    initiator_id: USER_CHANNEL,
                    channel_id,
                    user_data: Cow::Owned(wire_user_data),
                }))
                .expect("encode SendDataRequest"),
            );
            expected.push((channel_id, expected_flags, expected_plain));
        }

        let protected = client
            .encrypt_frame(&batch, IO_CHANNEL, Some(MSG_CHANNEL))
            .expect("encrypt X.224 batch");
        let mut cursor = ReadCursor::new(&protected);
        for (channel_id, expected_flags, expected_plain) in expected {
            let X224(req) = decode_cursor::<X224<SendDataRequest<'_>>>(&mut cursor).expect("decode protected request");
            prop_assert_eq!(req.initiator_id, USER_CHANNEL);
            prop_assert_eq!(req.channel_id, channel_id);
            let mut body_cursor = ReadCursor::new(&req.user_data);
            let header = decode_cursor::<BasicSecurityHeader>(&mut body_cursor).expect("decode security header");
            let mut want_flags = expected_flags | BasicSecurityHeaderFlags::ENCRYPT;
            want_flags.set(BasicSecurityHeaderFlags::SECURE_CHECKSUM, salted);
            prop_assert_eq!(header.flags, want_flags);
            let (mac, cipher) = body_cursor.remaining().split_at(8);
            let decrypted = server.decrypt_from_client(mac, cipher, salted);
            prop_assert_eq!(decrypted, expected_plain);
        }
        prop_assert!(cursor.is_empty());
    }
}

// oracle: spec MS-RDPBCGR §2.2.2.3, §3.2.5.14, §5.3.6 and §5.3.8
// oracle: property round-trip
proptest! {
    #[test]
    fn decrypt_frame_round_trips_server_fast_path_and_x224_frames(
        client_random in any::<[u8; 32]>(),
        server_random in any::<[u8; 32]>(),
        (method, level) in valid_config_strategy(),
        frames in prop::collection::vec(inbound_frame_spec_strategy(), 1..=6),
    ) {
        let client = SharedSecurity::new(&client_random, &server_random, method, level).expect("valid config");
        let mut server = ServerPeer::new(&client_random, &server_random, method);

        for spec in frames {
            match spec {
                InboundFrameSpec::FastPathEncrypted { salted, payload } => {
                    let (mac, cipher) = server.encrypt_to_client(&payload, salted);
                    let mut flags = EncryptionFlags::ENCRYPTED;
                    flags.set(EncryptionFlags::SECURE_CHECKSUM, salted);
                    let mut wire = encode_vec(&FastPathHeader::new(flags, mac.len() + cipher.len()))
                        .expect("encode fast-path header");
                    wire.extend_from_slice(&mac);
                    wire.extend_from_slice(&cipher);

                    let mut expected = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), payload.len()))
                        .expect("encode expected fast-path header");
                    expected.extend_from_slice(&payload);

                    let (plain, byte_count) = client
                        .decrypt_frame(Action::FastPath, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("decrypt fast-path frame");
                    prop_assert_eq!(plain.as_ref(), expected.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::FastPathPlainLow { payload } => {
                    let mut wire = encode_vec(&FastPathHeader::new(EncryptionFlags::empty(), payload.len()))
                        .expect("encode plain fast-path header");
                    wire.extend_from_slice(&payload);
                    let result = client.decrypt_frame(Action::FastPath, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL));
                    if level == EncryptionLevel::Low {
                        let (plain, byte_count) = result.expect("Low level accepts unencrypted fast-path");
                        prop_assert_eq!(plain.as_ref(), wire.as_slice());
                        prop_assert_eq!(byte_count, wire.len());
                    } else {
                        prop_assert_eq!(result, Err(SecurityError::MissingEncryption));
                    }
                }
                InboundFrameSpec::X224IoEncrypted { salted, payload } => {
                    let (wire, expected) = encode_encrypted_indication(
                        &mut server,
                        IO_CHANNEL,
                        BasicSecurityHeaderFlags::ENCRYPT,
                        salted,
                        &payload,
                        false,
                    );
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("decrypt I/O indication");
                    prop_assert_eq!(plain.as_ref(), expected.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::X224StaticEncrypted { salted, payload } => {
                    let (wire, expected) = encode_encrypted_indication(
                        &mut server,
                        SVC_CHANNEL,
                        BasicSecurityHeaderFlags::ENCRYPT,
                        salted,
                        &payload,
                        false,
                    );
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("decrypt SVC indication");
                    prop_assert_eq!(plain.as_ref(), expected.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::X224MessageEncrypted { flags, salted, payload } => {
                    let (wire, expected) = encode_encrypted_indication(
                        &mut server,
                        MSG_CHANNEL,
                        flags | BasicSecurityHeaderFlags::ENCRYPT,
                        salted,
                        &payload,
                        true,
                    );
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("decrypt message-channel indication");
                    prop_assert_eq!(plain.as_ref(), expected.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::X224MessagePlainOptional { flags, payload } => {
                    let mut user_data = encode_vec(&BasicSecurityHeader { flags }).expect("encode basic header");
                    user_data.extend_from_slice(&payload);
                    let wire = encode_vec(&X224(SendDataIndication {
                        initiator_id: USER_CHANNEL,
                        channel_id: MSG_CHANNEL,
                        user_data: Cow::Owned(user_data),
                    }))
                    .expect("encode plain message indication");
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("optional message-channel PDU passes through");
                    prop_assert_eq!(plain.as_ref(), wire.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::X224License {
                    encrypted,
                    salted,
                    payload,
                } => {
                    if encrypted {
                        let (wire, expected) = encode_encrypted_indication(
                            &mut server,
                            IO_CHANNEL,
                            BasicSecurityHeaderFlags::LICENSE_PKT | BasicSecurityHeaderFlags::ENCRYPT,
                            salted,
                            &payload,
                            true,
                        );
                        let (plain, byte_count) = client
                            .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                            .expect("decrypt encrypted license PDU");
                        prop_assert_eq!(plain.as_ref(), expected.as_slice());
                        prop_assert_eq!(byte_count, payload.len());
                    } else {
                        let mut user_data = encode_vec(&BasicSecurityHeader {
                            flags: BasicSecurityHeaderFlags::LICENSE_PKT,
                        })
                        .expect("encode basic header");
                        user_data.extend_from_slice(&payload);
                        let wire = encode_vec(&X224(SendDataIndication {
                            initiator_id: USER_CHANNEL,
                            channel_id: IO_CHANNEL,
                            user_data: Cow::Owned(user_data),
                        }))
                        .expect("encode plain license PDU");
                        let (plain, byte_count) = client
                            .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                            .expect("plain license PDU passes through");
                        prop_assert_eq!(plain.as_ref(), wire.as_slice());
                        prop_assert_eq!(byte_count, payload.len());
                    }
                }
                InboundFrameSpec::X224Redirection {
                    with_encrypt_flag,
                    salted,
                    payload,
                } => {
                    let mut flags = BasicSecurityHeaderFlags::REDIRECTION_PKT;
                    if with_encrypt_flag {
                        flags |= BasicSecurityHeaderFlags::ENCRYPT;
                    }
                    let (wire, expected) =
                        encode_encrypted_indication(&mut server, IO_CHANNEL, flags, salted, &payload, true);
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("decrypt redirection PDU");
                    prop_assert_eq!(plain.as_ref(), expected.as_slice());
                    prop_assert_eq!(byte_count, payload.len());
                }
                InboundFrameSpec::X224PlainLow { channel_id, payload } => {
                    let mut user_data = encode_vec(&BasicSecurityHeader {
                        flags: BasicSecurityHeaderFlags::empty(),
                    })
                    .expect("encode empty basic header");
                    user_data.extend_from_slice(&payload);
                    let wire = encode_vec(&X224(SendDataIndication {
                        initiator_id: USER_CHANNEL,
                        channel_id,
                        user_data: Cow::Owned(user_data),
                    }))
                    .expect("encode Low-level plain indication");
                    let result = client.decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL));
                    if level == EncryptionLevel::Low {
                        let expected = encode_vec(&X224(SendDataIndication {
                            initiator_id: USER_CHANNEL,
                            channel_id,
                            user_data: Cow::Owned(payload.clone()),
                        }))
                        .expect("encode expected stripped indication");
                        let (plain, byte_count) = result.expect("Low level strips empty basic header");
                        prop_assert_eq!(plain.as_ref(), expected.as_slice());
                        prop_assert_eq!(byte_count, payload.len());
                    } else {
                        prop_assert_eq!(result, Err(SecurityError::MissingEncryption));
                    }
                }
                InboundFrameSpec::Disconnect(reason) => {
                    let wire = encode_vec(&X224(DisconnectProviderUltimatum { reason })).expect("encode ultimatum");
                    let (plain, byte_count) = client
                        .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
                        .expect("ultimatum passes through");
                    prop_assert_eq!(plain.as_ref(), wire.as_slice());
                    prop_assert_eq!(byte_count, wire.len());
                    let decoded = decode::<X224<McsMessage<'_>>>(&plain).expect("valid MCS message");
                    prop_assert_eq!(
                        decoded,
                        X224(McsMessage::DisconnectProviderUltimatum(DisconnectProviderUltimatum {
                            reason
                        }))
                    );
                }
            }
        }
    }
}

fn encode_encrypted_indication(
    server: &mut ServerPeer,
    channel_id: u16,
    mut flags: BasicSecurityHeaderFlags,
    salted: bool,
    payload: &[u8],
    keep_header: bool,
) -> (Vec<u8>, Vec<u8>) {
    flags.set(BasicSecurityHeaderFlags::SECURE_CHECKSUM, salted);
    let (mac, cipher) = server.encrypt_to_client(payload, salted);
    let mut wire_data = encode_vec(&BasicSecurityHeader { flags }).expect("encode security header");
    wire_data.extend_from_slice(&mac);
    wire_data.extend_from_slice(&cipher);
    let wire = encode_vec(&X224(SendDataIndication {
        initiator_id: USER_CHANNEL,
        channel_id,
        user_data: Cow::Owned(wire_data),
    }))
    .expect("encode encrypted indication");

    let expected_data = if keep_header {
        let mut data = encode_vec(&BasicSecurityHeader {
            flags: flags - (BasicSecurityHeaderFlags::ENCRYPT | BasicSecurityHeaderFlags::SECURE_CHECKSUM),
        })
        .expect("encode stripped security header");
        data.extend_from_slice(payload);
        data
    } else {
        payload.to_vec()
    };
    let expected = encode_vec(&X224(SendDataIndication {
        initiator_id: USER_CHANNEL,
        channel_id,
        user_data: Cow::Owned(expected_data),
    }))
    .expect("encode expected indication");

    (wire, expected)
}

// oracle: spec MS-RDPBCGR §5.3.6.1.1, §5.3.7.1 and §5.3.8
// oracle: property round-trip
#[rstest]
#[case::rc4_40(EncryptionMethod::BIT_40)]
#[case::rc4_56(EncryptionMethod::BIT_56)]
#[case::rc4_128(EncryptionMethod::BIT_128)]
fn x224_framing_round_trips_across_the_4096_packet_key_update(#[case] method: EncryptionMethod) {
    let client = security(method);
    let mut server = ServerPeer::new(&[0x11; 32], &[0x22; 32], method);
    enable_salted_checksum(&client, &mut server);

    // Send 4,097 more X.224 requests (4,098 total after Confirm Active) to cross the 4,096-packet key update.
    for index in 0u32..4097 {
        let payload = index.to_le_bytes();
        let plain = encode_vec(&X224(SendDataRequest {
            initiator_id: USER_CHANNEL,
            channel_id: SVC_CHANNEL,
            user_data: Cow::Borrowed(&payload),
        }))
        .expect("encode request");
        let wire = client
            .encrypt_frame(&plain, IO_CHANNEL, Some(MSG_CHANNEL))
            .expect("encrypt request");
        let X224(req) = decode::<X224<SendDataRequest<'_>>>(&wire).expect("decode encrypted request");
        let mut cursor = ReadCursor::new(&req.user_data);
        let header = decode_cursor::<BasicSecurityHeader>(&mut cursor).expect("decode header");
        assert_eq!(
            header.flags,
            BasicSecurityHeaderFlags::ENCRYPT | BasicSecurityHeaderFlags::SECURE_CHECKSUM
        );
        let (mac, cipher) = cursor.remaining().split_at(8);
        assert_eq!(server.decrypt_from_client(mac, cipher, true), payload);
    }

    // Receive 4,098 salted X.224 indications to cross the 4,096-packet key update on the receive stream.
    for index in 0u32..4098 {
        let payload = index.to_le_bytes();
        let (wire, expected) = encode_encrypted_indication(
            &mut server,
            SVC_CHANNEL,
            BasicSecurityHeaderFlags::ENCRYPT,
            true,
            &payload,
            false,
        );
        let (plain, byte_count) = client
            .decrypt_frame(Action::X224, &wire, Some(MSG_CHANNEL), Some(IO_CHANNEL))
            .expect("decrypt indication");
        assert_eq!(plain.as_ref(), expected.as_slice());
        assert_eq!(byte_count, payload.len());
    }
}
