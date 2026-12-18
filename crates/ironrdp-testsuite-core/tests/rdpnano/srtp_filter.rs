//! No Windows App packet protected by the SRTP filter was captured, so these tests pin the reading of
//! `rdpnanoTransport.dll` 3.2611.21002 recorded in `crates/ironrdp-rdpnano/PROTOCOL.md`, not observed bytes.

use hmac::{Hmac, Mac as _};
use ironrdp_core::{decode, encode_vec};
use ironrdp_rdpnano::rtp::{self, PayloadType, RtpHeader, RtpPacket};
use ironrdp_rdpnano::srtp::{SrtcpSender, SrtpError, SrtpPacketCipher, SrtpProfile, derive_session_key};
use ironrdp_rdpnano::srtp_filter::{
    AuthenticationMode, KeystreamMode, SrtpFilterError, SrtpFilterReceiver, SrtpFilterSender, authenticated_roc,
    profile_for_modes,
};
use ironrdp_rdpnano::{ConnectionConfig, DeliveryMode, Event, NanoConnection, NanoError, Role};
use proptest::prelude::*;

const PROFILES: [SrtpProfile; 3] = [
    SrtpProfile::Aes128CmHmacSha1_80,
    SrtpProfile::AeadAes128Gcm,
    SrtpProfile::AeadAes256Gcm,
];

/// A master key and master salt of `profile`, distinct for each `direction`.
fn keys(profile: SrtpProfile, direction: u8) -> (Vec<u8>, Vec<u8>) {
    let key = (0..profile.master_key_len())
        .map(|index| u8::try_from(index).unwrap() ^ direction)
        .collect();
    let salt = (0..profile.master_salt_len())
        .map(|index| (0x40 + u8::try_from(index).unwrap()) ^ direction)
        .collect();
    (key, salt)
}

/// A sender and the receiver of the same direction.
fn pair(profile: SrtpProfile) -> (SrtpFilterSender, SrtpFilterReceiver) {
    let (key, salt) = keys(profile, 0);
    (
        SrtpFilterSender::new(profile, &key, &salt).unwrap(),
        SrtpFilterReceiver::new(profile, &key, &salt).unwrap(),
    )
}

fn datagram(sequence_number: u16, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let header = RtpHeader {
        marker: false,
        payload_type: PayloadType::CHANNEL_DATA,
        sequence_number,
        timestamp: 0x0102_0304,
        ssrc,
    };
    encode_vec(&RtpPacket::new(header, payload)).unwrap()
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (the receiver restores the original sequence numbers, which may repeat or jump)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn filter_round_trips_original_sequence_numbers(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    let datagrams = [
        datagram(0x1234, rtp::ssrc(1, 2), b"first"),
        datagram(0x1234, rtp::ssrc(1, 2), b"same sequence number"),
        datagram(7, rtp::ssrc(1, 3), b""),
    ];

    for datagram in datagrams {
        let protected = sender.protect(&datagram).unwrap();
        assert_eq!(receiver.unprotect(&protected), Ok(datagram));
    }
}

// oracle: spec RFC 3711 §3.3.1 and appendix A (the receiver estimates the roll-over counter from the sequence number);
// reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout
// (the header carries the low 16 bits of the send counter)
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
fn receiver_follows_the_counter_across_the_sequence_number_wrap(#[case] profile: SrtpProfile) {
    let (mut sender, mut receiver) = pair(profile);
    let packets: Vec<Vec<u8>> =
        core::iter::repeat_with(|| sender.protect(&datagram(5, rtp::ssrc(1, 1), b"wrap")).unwrap())
            .take(0x1_0003)
            .collect();

    // Packet 0xFFFF, then the three after the wrap, with one reordered across it.
    for index in [0xFFFF, 0x1_0001, 0x1_0000, 0x1_0002] {
        assert_eq!(
            receiver.unprotect(&packets[index]),
            Ok(datagram(5, rtp::ssrc(1, 1), b"wrap")),
            "packet {index:#x}"
        );
    }
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80, 10)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm, 16)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm, 16)]
fn sender_writes_the_resequencing_layout(#[case] profile: SrtpProfile, #[case] tag_len: usize) {
    let (key, salt) = keys(profile, 0);
    let mut sender = SrtpFilterSender::new(profile, &key, &salt)
        .unwrap()
        .with_connection_id(0xBEEF)
        .starting_at(0x0002_0005)
        .unwrap();
    let payload = [0x5A; 20];
    let original = datagram(0xA1B2, rtp::ssrc(0x1234, 7), &payload);

    let protected = sender.protect(&original).unwrap();

    assert_eq!(
        protected.len(),
        original.len() + 2 /* original sequence number */ + tag_len
    );
    assert_eq!(protected[..2], original[..2]);
    assert_eq!(protected[2..4], [0x00, 0x05], "the low 16 bits of the send counter");
    assert_eq!(protected[4..8], original[4..8]);
    assert_eq!(
        protected[8..12],
        [0xBE, 0xEF, 0x00, 0x07],
        "ServerConnectionId over the connection ID"
    );
    assert_ne!(protected[12..12 + payload.len()], payload);
    let next = sender.protect(&original).unwrap();
    assert_eq!(next[2..4], [0x00, 0x06], "the send counter moved on by one");

    // The trailer is encrypted with the payload under the full index and the SSRC the header carries.
    let cipher = SrtpPacketCipher::with_master_key(profile, &key, &salt).unwrap();
    let plain = cipher.unprotect(&protected, 12, 0xBEEF_0007, 0x0002_0005, 2).unwrap();
    assert_eq!(plain[..12], protected[..12]);
    assert_eq!(plain[12..12 + payload.len()], payload);
    assert_eq!(
        plain[12 + payload.len()..],
        [0xB2, 0xA1],
        "the original sequence number, little-endian"
    );
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (encryption starts at byte 12 whatever the header carries)
// oracle: mutant encryption start taken from the header's CSRC count and extension
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm)]
fn sender_encrypts_from_byte_12_past_csrcs_and_an_extension(#[case] profile: SrtpProfile) {
    let (key, salt) = keys(profile, 0);
    let mut sender = SrtpFilterSender::new(profile, &key, &salt).unwrap();
    let mut original = datagram(0x0102, rtp::ssrc(1, 1), &[0x5A; 8]);
    // One CSRC and a one-word header extension follow the fixed header.
    original[0] |= 0x10 | 0x01;
    original.splice(
        12..12,
        [0xC5, 0xC5, 0xC5, 0xC5, 0xBE, 0xDE, 0x00, 0x01, 0xE7, 0xE7, 0xE7, 0xE7],
    );

    let protected = sender.protect(&original).unwrap();

    assert_ne!(protected[12..16], original[12..16], "the CSRC is encrypted");
    let cipher = SrtpPacketCipher::with_master_key(profile, &key, &salt).unwrap();
    let plain = cipher
        .unprotect(&protected, 12, rtp::ssrc(1, 1), 0, authenticated_roc(0))
        .unwrap();
    assert_eq!(plain[12..original.len()], original[12..]);
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (the roll-over counter after the packet is one less than RFC 3711's when the low 16 bits of the index are 0); the HMAC comes from the `hmac` crate
#[rstest::rstest]
#[case::first_packet(0, 0xFFFF_FFFF)]
#[case::second_packet(1, 0)]
#[case::before_the_first_wrap(0xFFFF, 0)]
#[case::first_wrap(0x1_0000, 0)]
#[case::after_the_first_wrap(0x1_0001, 1)]
#[case::fifth_wrap(0x5_0000, 4)]
fn hmac_tag_authenticates_the_shifted_rollover_counter(#[case] index: u64, #[case] roc: u32) {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = keys(profile, 0);
    let mut auth_key = [0; 20];
    derive_session_key(&key, &salt, 1, &mut auth_key).unwrap();
    let mut sender = SrtpFilterSender::new(profile, &key, &salt)
        .unwrap()
        .starting_at(index)
        .unwrap();

    let protected = sender.protect(&datagram(3, rtp::ssrc(1, 0), b"payload")).unwrap();

    let (body, tag) = protected.split_at(protected.len() - 10);
    let mut mac = <Hmac<sha1::Sha1>>::new_from_slice(&auth_key).unwrap();
    mac.update(body);
    mac.update(&roc.to_be_bytes());
    assert_eq!(tag, &mac.finalize().into_bytes()[..10]);
    assert_eq!(authenticated_roc(index), roc);
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (a 64-packet replay window drops repeats)
#[test]
fn receiver_drops_replays_and_packets_behind_the_window() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    let protected: Vec<Vec<u8>> = (0..71)
        .map(|seq| sender.protect(&datagram(seq, rtp::ssrc(1, 1), b"data")).unwrap())
        .collect();

    assert!(receiver.unprotect(&protected[0]).is_ok());
    assert_eq!(
        receiver.unprotect(&protected[0]),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
    // Packet 0 stays recorded as the highest index moves past it.
    assert!(receiver.unprotect(&protected[2]).is_ok());
    assert_eq!(
        receiver.unprotect(&protected[0]),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
    assert!(receiver.unprotect(&protected[70]).is_ok());
    // 60 behind the highest index: in the window and not received yet.
    assert!(receiver.unprotect(&protected[10]).is_ok());
    assert_eq!(
        receiver.unprotect(&protected[10]),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
    // 65 behind: older than the window.
    assert_eq!(
        receiver.unprotect(&protected[5]),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
    assert_eq!(
        receiver.unprotect(&protected[70]),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
}

// oracle: spec RFC 3711 §3.3 (the replay list and highest index move only for a packet that authenticates)
#[test]
fn forged_packets_leave_the_receiver_state_unchanged() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    let first = sender.protect(&datagram(1, rtp::ssrc(1, 1), b"one")).unwrap();
    let second = sender.protect(&datagram(2, rtp::ssrc(1, 1), b"two")).unwrap();
    let mut forged = second.clone();
    *forged.last_mut().unwrap() ^= 1;
    let mut far_ahead = second.clone();
    far_ahead[2..4].copy_from_slice(&0x7000u16.to_be_bytes());

    assert_eq!(
        receiver.unprotect(&forged),
        Err(SrtpFilterError::Srtp(SrtpError::Authentication))
    );
    assert_eq!(
        receiver.unprotect(&far_ahead),
        Err(SrtpFilterError::Srtp(SrtpError::Authentication))
    );
    assert!(receiver.unprotect(&second).is_ok());
    assert!(receiver.unprotect(&first).is_ok());
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (version 2 with a second byte between 193 and 223 is SRTCP; a packet too short for its tag is dropped)
#[test]
fn filter_refuses_rtcp_and_short_datagrams() {
    let (mut sender, mut receiver) = pair(SrtpProfile::Aes128CmHmacSha1_80);
    let mut rtcp = datagram(1, rtp::ssrc(1, 1), b"report");
    rtcp[1] = 200;

    assert_eq!(receiver.unprotect(&rtcp), Err(SrtpFilterError::Rtcp));
    assert_eq!(sender.protect(&rtcp), Err(SrtpFilterError::Rtcp));
    assert_eq!(
        sender.protect(&rtcp[..11]),
        Err(SrtpFilterError::Srtp(SrtpError::Truncated))
    );
    let protected = sender.protect(&datagram(1, rtp::ssrc(1, 1), b"")).unwrap();
    assert_eq!(
        protected.len(),
        12 /* RTP fixed header */ + 2 /* original sequence number */ + 10 /* tag */
    );
    assert_eq!(
        receiver.unprotect(&protected[..protected.len() - 1]),
        Err(SrtpFilterError::Srtp(SrtpError::Truncated))
    );
    assert!(receiver.unprotect(&protected).is_ok());
}

/// An RTCP receiver report (packet type 201) from `ssrc`, followed by `body`.
fn rtcp(ssrc: u32, body: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 201, 0x00, 0x01];
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(body);
    packet
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (the receiver unprotects SRTCP in the layouts of RFC 3711 and RFC 7714, apart from the SRTP path); spec RFC 3711 §3.4 and RFC 7714 §9 through ironrdp-srtp's SrtcpSender, which tests/srtp.rs checks against libsrtp and RFC 7714 vectors
#[rstest::rstest]
#[case::aes_128_cm_hmac_sha1_80(SrtpProfile::Aes128CmHmacSha1_80, 10, 0)]
#[case::aead_aes_128_gcm(SrtpProfile::AeadAes128Gcm, 16, 16)]
#[case::aead_aes_256_gcm(SrtpProfile::AeadAes256Gcm, 16, 16)]
fn receiver_unprotects_srtcp_apart_from_srtp(
    #[case] profile: SrtpProfile,
    #[case] tag_len: usize,
    #[case] tag_before_index: usize,
) {
    let (key, salt) = keys(profile, 0);
    let (mut sender, mut receiver) = pair(profile);
    let mut peer = SrtcpSender::with_master_key(profile, &key, &salt).unwrap();
    for seq in 0..3 {
        let protected = sender.protect(&datagram(seq, rtp::ssrc(1, 2), b"media")).unwrap();
        receiver.unprotect(&protected).unwrap();
    }

    let report = rtcp(rtp::ssrc(1, 2), b"report block");
    let protected = peer.protect(&report).unwrap();
    assert_eq!(protected.len(), report.len() + 4 /* E flag and SRTCP index */ + tag_len);
    assert_eq!(
        protected[report.len() + tag_before_index..][..4],
        [0x80, 0, 0, 0],
        "the E flag and index 0"
    );
    assert_eq!(receiver.unprotect_rtcp(&protected), Ok(report));
    assert_eq!(
        receiver.unprotect_rtcp(&protected),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
    assert_eq!(receiver.unprotect(&protected), Err(SrtpFilterError::Rtcp));

    let media = sender.protect(&datagram(3, rtp::ssrc(1, 2), b"media")).unwrap();
    assert_eq!(receiver.unprotect_rtcp(&media), Err(SrtpFilterError::NotRtcp));
    assert!(receiver.unprotect(&media).is_ok());
}

// oracle: spec RFC 3711 §3.4 and §4.3.2 (the big-endian E flag and SRTCP index follow the packet, and the tag is the HMAC-SHA1 of both under the session key of label 4), computed with an HMAC-SHA1 independent of ironrdp-srtp
#[test]
fn receiver_authenticates_srtcp_with_the_srtcp_key() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = keys(profile, 0);
    let report = rtcp(rtp::ssrc(1, 2), b"in the clear");
    let sealed = |label: u8, index: u32| {
        let mut auth_key = [0; 20];
        derive_session_key(&key, &salt, label, &mut auth_key).unwrap();
        let mut packet = report.clone();
        // The E flag is clear, so the packet is authenticated but not encrypted.
        packet.extend_from_slice(&index.to_be_bytes());
        let mut mac = <Hmac<sha1::Sha1>>::new_from_slice(&auth_key).unwrap();
        mac.update(&packet);
        packet.extend_from_slice(&mac.finalize().into_bytes()[..10]);
        packet
    };
    let mut receiver = SrtpFilterReceiver::new(profile, &key, &salt).unwrap();

    assert_eq!(
        receiver.unprotect_rtcp(&sealed(1, 7)),
        Err(SrtpFilterError::Srtp(SrtpError::Authentication)),
        "the SRTP authentication key does not authenticate SRTCP"
    );
    assert_eq!(receiver.unprotect_rtcp(&sealed(4, 7)), Ok(report.clone()));
    assert_eq!(receiver.unprotect_rtcp(&sealed(4, 6)), Ok(report.clone()));
    assert_eq!(
        receiver.unprotect_rtcp(&sealed(4, 6)),
        Err(SrtpFilterError::Srtp(SrtpError::Replay))
    );
}

// oracle: spec RFC 3711 §3.2.3 (each SSRC has its own cryptographic context and replay list)
// oracle: mutant one SRTCP replay window shared by every sender SSRC
#[test]
fn each_srtcp_sender_has_a_replay_window_of_its_own() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = keys(profile, 0);
    let mut receiver = SrtpFilterReceiver::new(profile, &key, &salt).unwrap();

    for ssrc in [rtp::ssrc(1, 2), rtp::ssrc(1, 3)] {
        // Each sender starts at SRTCP index 0.
        let mut peer = SrtcpSender::with_master_key(profile, &key, &salt).unwrap();
        let report = rtcp(ssrc, b"report block");
        assert_eq!(
            receiver.unprotect_rtcp(&peer.protect(&report).unwrap()),
            Ok(report),
            "{ssrc:#x}"
        );
    }
}

// oracle: spec RFC 7714 §9 (the E flag and SRTCP index are authenticated with the packet, and the AEAD tag is always present)
#[test]
fn receiver_refuses_gcm_srtcp_it_cannot_authenticate() {
    let profile = SrtpProfile::AeadAes128Gcm;
    let (key, salt) = keys(profile, 0);
    let mut peer = SrtcpSender::with_master_key(profile, &key, &salt).unwrap();
    let mut receiver = SrtpFilterReceiver::new(profile, &key, &salt).unwrap();
    let report = rtcp(rtp::ssrc(1, 2), b"report block");

    let mut unencrypted = peer.protect(&report).unwrap();
    let e_flag_at = unencrypted.len() - 4;
    unencrypted[e_flag_at] &= 0x7F;
    assert_eq!(
        receiver.unprotect_rtcp(&unencrypted),
        Err(SrtpFilterError::Srtp(SrtpError::Authentication))
    );

    let mut bare = report[..8].to_vec();
    bare.extend_from_slice(&[0x80, 0, 0, 1]);
    assert_eq!(
        receiver.unprotect_rtcp(&bare),
        Err(SrtpFilterError::Srtp(SrtpError::Truncated))
    );
}

// oracle: spec RFC 3711 §3.3.1 (a key protects at most 2^48 packets)
#[test]
fn sender_stops_when_the_48_bit_counter_is_used_up() {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = keys(profile, 0);
    let mut sender = SrtpFilterSender::new(profile, &key, &salt)
        .unwrap()
        .starting_at((1 << 48) - 1)
        .unwrap();
    let datagram = datagram(1, rtp::ssrc(1, 1), b"last");

    assert!(sender.protect(&datagram).is_ok());
    assert_eq!(sender.protect(&datagram), Err(SrtpFilterError::IndexExhausted));
    assert!(matches!(
        SrtpFilterSender::new(profile, &key, &salt)
            .unwrap()
            .starting_at(1 << 48),
        Err(SrtpFilterError::IndexExhausted)
    ));
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP (mode values; the client refuses SRTP without encryption, f8, and counter mode without authentication)
#[test]
fn modes_map_to_the_profiles_the_filter_implements() {
    use AuthenticationMode::HmacSha1;
    use KeystreamMode::{CounterMode, F8, GaloisCounterMode, Null};
    const NONE: AuthenticationMode = AuthenticationMode::None;

    assert_eq!(KeystreamMode::from_value(3), Some(GaloisCounterMode));
    assert_eq!(KeystreamMode::from_value(4), None);
    assert_eq!(AuthenticationMode::from_value(1), Some(HmacSha1));
    assert_eq!(
        profile_for_modes(CounterMode, HmacSha1, 16),
        Ok(SrtpProfile::Aes128CmHmacSha1_80)
    );
    assert_eq!(
        profile_for_modes(GaloisCounterMode, NONE, 16),
        Ok(SrtpProfile::AeadAes128Gcm)
    );
    assert_eq!(
        profile_for_modes(GaloisCounterMode, NONE, 32),
        Ok(SrtpProfile::AeadAes256Gcm)
    );
    for (keystream, authentication, key_len) in [
        (Null, HmacSha1, 16),
        (F8, HmacSha1, 16),
        (CounterMode, NONE, 16),
        (GaloisCounterMode, HmacSha1, 16),
        (CounterMode, HmacSha1, 32),
        (GaloisCounterMode, NONE, 24),
    ] {
        assert_eq!(
            profile_for_modes(keystream, authentication, key_len),
            Err(SrtpFilterError::UnsupportedMode)
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip (any starting send counter and any original sequence numbers)
    #[test]
    fn filter_round_trips_from_any_counter(
        profile in prop::sample::select(PROFILES.to_vec()),
        // Half the cases start just before the low 16 bits of the counter wrap.
        start in prop_oneof![0..(1u64 << 48) - 16, (0..u64::from(u32::MAX)).prop_map(|roc| (roc << 16) | 0xFFFC)],
        sequence_numbers in prop::collection::vec(any::<u16>(), 1..8),
        payload in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let (key, salt) = keys(profile, 0);
        let mut sender = SrtpFilterSender::new(profile, &key, &salt).unwrap().starting_at(start).unwrap();
        let mut receiver = SrtpFilterReceiver::new(profile, &key, &salt).unwrap().starting_at(start).unwrap();

        for sequence_number in sequence_numbers {
            let datagram = datagram(sequence_number, rtp::ssrc(9, 4), &payload);
            let protected = sender.protect(&datagram).unwrap();
            prop_assert_eq!(receiver.unprotect(&protected), Ok(datagram));
        }
    }

    // oracle: property round-trip (any RTCP packet type, sender SSRC and body through the SRTCP path)
    #[test]
    fn srtcp_round_trips(
        profile in prop::sample::select(PROFILES.to_vec()),
        packet_type in 193u8..=223,
        ssrc in any::<u32>(),
        bodies in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..64), 1..6),
    ) {
        let (key, salt) = keys(profile, 0);
        let mut peer = SrtcpSender::with_master_key(profile, &key, &salt).unwrap();
        let mut receiver = SrtpFilterReceiver::new(profile, &key, &salt).unwrap();

        for body in bodies {
            let mut report = rtcp(ssrc, &body);
            report[1] = packet_type;
            let protected = peer.protect(&report).unwrap();
            prop_assert_eq!(receiver.unprotect_rtcp(&protected), Ok(report));
        }
    }
}

fn srtp_connection(role: Role, connection_id: u16) -> NanoConnection {
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    // Direction 1 is client to server, direction 2 server to client.
    let (send, receive) = match role {
        Role::Client => (keys(profile, 1), keys(profile, 2)),
        Role::Server => (keys(profile, 2), keys(profile, 1)),
    };
    NanoConnection::with_srtp(
        ConnectionConfig::new(role, connection_id),
        SrtpFilterSender::new(profile, &send.0, &send.1).unwrap(),
        SrtpFilterReceiver::new(profile, &receive.0, &receive.1).unwrap(),
    )
}

fn deliver(from: &mut NanoConnection, to: &mut NanoConnection) {
    while let Some(datagram) = from.poll_transmit() {
        to.handle_datagram(0, &datagram).unwrap();
    }
}

// oracle: contract NanoConnection as documented in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP packet layout (the connection drops RTCP before the filter, protected or not, without checking its tag)
// oracle: mutant RTCP handed to the SRTP filter on a protected connection
#[test]
fn protected_connection_drops_rtcp_before_the_filter() {
    let mut client = srtp_connection(Role::Client, 0x1234);
    let mut server = srtp_connection(Role::Server, 0);
    client.connect(0).unwrap();
    deliver(&mut client, &mut server);
    deliver(&mut server, &mut client);
    assert!(server.is_connected());
    while server.poll_event().is_some() {}
    while server.poll_transmit().is_some() {}

    // The client's send direction is 1, and SRTCP derives its session keys from the same master key.
    let profile = SrtpProfile::Aes128CmHmacSha1_80;
    let (key, salt) = keys(profile, 1);
    let protected = SrtcpSender::with_master_key(profile, &key, &salt)
        .unwrap()
        .protect(&rtcp(rtp::ssrc(1, 1), b"report"))
        .unwrap();
    let mut forged = protected.clone();
    *forged.last_mut().unwrap() ^= 1;

    for datagram in [protected, forged, rtcp(rtp::ssrc(1, 1), b"plain")] {
        server.handle_datagram(0, &datagram).unwrap();
    }

    assert_eq!(server.poll_event(), None);
    assert_eq!(server.poll_transmit(), None);
    assert!(server.is_connected());
}

// oracle: reference rdpnanoTransport.dll 3.2611.21002 as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SRTP (the SRTP filter takes the RTP filter's place below the other layers, so it protects the handshake too)
#[test]
fn connection_runs_over_the_srtp_filter() {
    let mut client = srtp_connection(Role::Client, 0x1234);
    let mut server = srtp_connection(Role::Server, 0);

    client.connect(0).unwrap();
    let request = client.poll_transmit().unwrap();
    let on_the_wire: RtpPacket<'_> = decode(&request).unwrap();
    assert_eq!(on_the_wire.header.payload_type, PayloadType::CONNECTION_HANDSHAKE);
    assert_eq!(
        on_the_wire.payload.len(),
        3 /* handshake */ + 2 /* original sequence number */ + 10 /* tag */
    );
    assert_ne!(
        on_the_wire.payload[..3],
        [0x00, 0x34, 0x12],
        "the handshake is encrypted"
    );
    server.handle_datagram(0, &request).unwrap();
    deliver(&mut server, &mut client);
    assert!(client.is_connected() && server.is_connected());

    let channel_id = client.open_channel("channel").unwrap();
    deliver(&mut client, &mut server);
    server.accept_channel(channel_id).unwrap();
    deliver(&mut server, &mut client);
    client.send(channel_id, DeliveryMode::Guaranteed, b"over SRTP").unwrap();
    deliver(&mut client, &mut server);

    let data: Vec<Event> = core::iter::from_fn(|| server.poll_event())
        .filter(|event| matches!(event, Event::ChannelData { .. }))
        .collect();
    assert_eq!(
        data,
        [Event::ChannelData {
            channel_id,
            data: b"over SRTP".to_vec()
        }]
    );

    // A replayed datagram is refused, and the connection keeps working.
    client.send(channel_id, DeliveryMode::Guaranteed, b"again").unwrap();
    let datagram = client.poll_transmit().unwrap();
    server.handle_datagram(0, &datagram).unwrap();
    assert!(matches!(
        server.handle_datagram(0, &datagram),
        Err(NanoError::Srtp(SrtpFilterError::Srtp(SrtpError::Replay)))
    ));
    assert!(server.is_connected());
}
