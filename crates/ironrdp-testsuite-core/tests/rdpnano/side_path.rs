use ironrdp_core::decode;
use ironrdp_rdpnano::raw_udp::{START_DIRECTLY_COOKIE_HASH_PROPERTY, cookie_hash_from_property, cookie_hash_property};
use ironrdp_rdpnano::side_stream::{
    SideStreamError, SideStreamReader, SideStreamWriter, max_chunk_size, next_sequence_number,
};
use ironrdp_rdpnano::smiles::{PrimaryAnnouncement, SmilesDelivery, SmilesHeader, SmilesReceiver, SmilesSender};
use proptest::prelude::*;

/// Security cookie of the MS-RDPEMT §4.1 example.
const COOKIE: [u8; 16] = [
    0xE2, 0xF0, 0xD1, 0x08, 0x56, 0x7F, 0xB4, 0x3A, 0xDC, 0xF4, 0xB3, 0xDC, 0x16, 0x92, 0x1E, 0x3A,
];

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 link rules
#[test]
fn smiles_sender_numbers_packets_from_one() {
    let mut sender = SmilesSender::new(1_000);
    assert_eq!(
        sender.encode_packet(1_258, b"x").unwrap(),
        [0x01, 0x01, 0x00, 0x02, 0x01, b'x']
    );
    assert_eq!(
        sender.encode_packet(1_258, &[]).unwrap(),
        [0x01, 0x02, 0x00, 0x02, 0x01]
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 link rules
#[test]
fn smiles_send_time_keeps_the_low_sixteen_bits() {
    let mut sender = SmilesSender::new(0);
    let header = sender.next_header(0x1_0005);
    assert_eq!(header.coded_send_time, 5);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 link rules
#[test]
fn smiles_primary_announcement_adds_link_id_and_epoch() {
    let mut sender = SmilesSender::new(0);
    sender.announce_primary(Some(PrimaryAnnouncement { link_id: 3, epoch: 2 }));
    let packet = sender.encode_packet(0, &[]).unwrap();
    assert_eq!(
        packet,
        [0x93, 0x01, 0x00, 0x00, 0x00, 0x05, 0x30, 0x00, 0x03, 0x00, 0x02]
    );
    let header = decode::<SmilesHeader>(&packet).unwrap();
    let extension = header.extension.unwrap();
    assert_eq!(extension.primary_link_id, Some(3));
    assert_eq!(extension.primary_epoch, Some(2));
}

fn header(flags: u8, counter: u16) -> SmilesHeader {
    SmilesHeader {
        flags,
        counter,
        coded_send_time: 0,
        extension: None,
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 link rules
#[test]
fn smiles_receiver_drops_the_secondary_copy_of_a_sync_packet() {
    let mut receiver = SmilesReceiver::new();
    assert_eq!(receiver.classify(&header(0x01, 1)), SmilesDelivery::Deliver);
    // Primary copy (data, sync, extension), then the copy sent on a secondary link with the same counter.
    assert_eq!(receiver.classify(&header(0x89, 2)), SmilesDelivery::Deliver);
    assert_eq!(receiver.classify(&header(0x88, 2)), SmilesDelivery::RepeatedSync);
    assert_eq!(receiver.classify(&header(0x88, 3)), SmilesDelivery::Deliver);
    assert_eq!(receiver.classify(&header(0x89, 2)), SmilesDelivery::StaleSync);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §SMILES V3 link rules
#[test]
fn smiles_receiver_delivers_nothing_from_a_no_data_packet() {
    let mut receiver = SmilesReceiver::new();
    assert_eq!(receiver.classify(&header(0x8C, 1)), SmilesDelivery::NoData);
    assert_eq!(receiver.classify(&header(0x01, 2)), SmilesDelivery::Deliver);
}

// oracle: spec FIPS 180-4 (SHA-256 of the MS-RDPEMT §4.1 example cookie, computed with Python's hashlib); reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn cookie_hash_property_is_the_sha256_of_the_security_cookie() {
    assert_eq!(
        cookie_hash_property(&COOKIE),
        [
            0x53, 0x32, 0x8F, 0xDF, 0xDE, 0xEB, 0xC8, 0xFA, 0x2A, 0x37, 0x55, 0x23, 0x97, 0xE9, 0xD4, 0xB1, 0xCA, 0x45,
            0xE8, 0xF3, 0xD6, 0x95, 0xE5, 0xA6, 0x48, 0x61, 0x14, 0x71, 0x69, 0xF8, 0x15, 0x2E,
        ]
    );
    // The SYN carries each 4-byte group of the property reversed.
    assert_eq!(
        cookie_hash_from_property(cookie_hash_property(&COOKIE))[..4],
        [0xDF, 0x8F, 0x32, 0x53]
    );
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §UDP handshake
#[test]
fn start_directly_cookie_hash_holds_the_fixed_dwords() {
    let dwords: [i32; 8] = [
        -137_905_918,
        1_027_496_575,
        -836_435_558,
        -383_046_628,
        198_661_719,
        -590_514_978,
        -1_422_698_016,
        1_893_536_575,
    ];
    let bytes: Vec<u8> = dwords.iter().flat_map(|dword| dword.to_le_bytes()).collect();
    assert_eq!(START_DIRECTLY_COOKIE_HASH_PROPERTY.as_slice(), bytes);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller host
#[test]
fn side_stream_sequence_numbers_start_at_one_and_skip_zero() {
    let mut writer = SideStreamWriter::new(false);
    assert_eq!(writer.frame(b"ab").unwrap(), [0x01, 0x00, b'a', b'b']);
    assert_eq!(writer.frame(&[]).unwrap(), [0x02, 0x00]);
    assert_eq!(next_sequence_number(0xFFFE), 0xFFFF);
    assert_eq!(next_sequence_number(0xFFFF), 1);
    assert_eq!(max_chunk_size(1232), 1096);
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller host; spec RFC 1071 §3 (the example words sum to ddf2, complement 220d)
#[test]
fn side_stream_integrity_header_precedes_the_sequence_number() {
    let data = [0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7];
    let mut writer = SideStreamWriter::new(true);
    let payload = writer.frame(&data).unwrap();
    let mut expected = vec![0x08, 0x00, 0x0D, 0x22, 0x00, 0x01, 0x00];
    expected.extend_from_slice(&data);
    assert_eq!(payload, expected);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // oracle: property round-trip (chunks framed by the writer come out of the reader in order, whatever the arrival order)
    #[test]
    fn side_stream_reader_restores_the_order(
        (chunks, order) in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..16)
            .prop_flat_map(|chunks| {
                let order = Just((0..chunks.len()).collect::<Vec<_>>()).prop_shuffle();
                (Just(chunks), order)
            }),
        duplicate in any::<prop::sample::Index>(),
    ) {
        let mut writer = SideStreamWriter::new(true);
        let framed: Vec<Vec<u8>> = chunks.iter().map(|chunk| writer.frame(chunk).unwrap()).collect();
        let mut reader = SideStreamReader::new(true);

        let mut read = Vec::new();
        for &index in &order {
            reader.push(&framed[index]).unwrap();
            read.extend(core::iter::from_fn(|| reader.read()));
        }
        // A chunk delivered twice is read once.
        reader.push(&framed[duplicate.index(framed.len())]).unwrap();
        read.extend(core::iter::from_fn(|| reader.read()));

        prop_assert_eq!(read, chunks);
    }
}

// oracle: property round-trip (the reader follows the writer across the sequence number wrap)
#[test]
fn side_stream_reader_follows_the_wrap() {
    let mut writer = SideStreamWriter::new(false);
    let mut reader = SideStreamReader::new(false);
    for index in 0..70_000u32 {
        let payload = writer.frame(&index.to_le_bytes()).unwrap();
        reader.push(&payload).unwrap();
        assert_eq!(reader.read(), Some(index.to_le_bytes().to_vec()));
    }
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Rate controller host
#[test]
fn side_stream_reader_drops_sequence_number_zero() {
    let mut reader = SideStreamReader::new(false);
    reader.push(&[0x00, 0x00, b'x']).unwrap();
    assert_eq!(reader.read(), None);
    reader.push(&[0x01, 0x00, b'y']).unwrap();
    assert_eq!(reader.read().as_deref(), Some(b"y".as_slice()));
}

// oracle: reference Windows App 2.0.1747.0 client as recorded in crates/ironrdp-rdpnano/PROTOCOL.md §Stream integrity header
#[test]
fn side_stream_reader_rejects_a_corrupted_payload() {
    let mut writer = SideStreamWriter::new(true);
    let mut payload = writer.frame(b"data").unwrap();
    let last = payload.len() - 1;
    payload[last] ^= 0xFF;
    let mut reader = SideStreamReader::new(true);
    assert!(matches!(reader.push(&payload), Err(SideStreamError::Integrity(_))));
}
