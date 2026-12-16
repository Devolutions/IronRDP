use ironrdp_core::encode_vec;
use ironrdp_mmr::frame::{FrameDecoder, FramePrefix, MAX_MESSAGE_SIZE};
use proptest::prelude::*;

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn prefix_is_a_protobuf_varint() {
    assert_eq!(encode_vec(&FramePrefix { length: 0x0C }).unwrap(), [0x0C]);
    assert_eq!(encode_vec(&FramePrefix { length: 300 }).unwrap(), [0xAC, 0x02]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn messages_are_reassembled_across_writes() {
    let mut decoder = FrameDecoder::new();

    decoder.push(&[0x03, 0xAA]);
    assert_eq!(decoder.next_message().unwrap(), None);
    decoder.push(&[0xBB, 0xCC, 0x02, 0xDD]);
    assert_eq!(decoder.next_message().unwrap(), Some(vec![0xAA, 0xBB, 0xCC]));
    assert_eq!(decoder.next_message().unwrap(), None);
    decoder.push(&[0xEE]);
    assert_eq!(decoder.next_message().unwrap(), Some(vec![0xDD, 0xEE]));
    assert_eq!(decoder.buffered_len(), 0);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn a_prefix_split_across_writes_is_awaited() {
    let mut decoder = FrameDecoder::new();
    let mut message = vec![0x5A; 300];

    decoder.push(&[0xAC]);
    assert_eq!(decoder.next_message().unwrap(), None);
    decoder.push(&[0x02]);
    decoder.push(&message);
    assert_eq!(decoder.next_message().unwrap(), Some(core::mem::take(&mut message)));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn zero_length_message_is_rejected() {
    let mut decoder = FrameDecoder::new();
    decoder.push(&[0x00, 0x01]);
    decoder.next_message().unwrap_err();
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn seven_byte_prefix_is_accepted_and_eight_bytes_are_rejected() {
    // A non-minimal seven-byte varint for 1.
    let mut decoder = FrameDecoder::new();
    decoder.push(&[0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00, 0xAA]);
    assert_eq!(decoder.next_message().unwrap(), Some(vec![0xAA]));

    let mut decoder = FrameDecoder::new();
    decoder.push(&[0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80]);
    assert_eq!(
        decoder.next_message().unwrap(),
        None,
        "seven continuation bytes may still end"
    );
    decoder.push(&[0x00]);
    decoder.next_message().unwrap_err();
}

// oracle: mutant the decoder accepts a message over its buffering limit
#[test]
fn message_over_the_buffering_limit_is_rejected() {
    let mut decoder = FrameDecoder::new();
    let length = u32::try_from(MAX_MESSAGE_SIZE + 1).unwrap();
    decoder.push(&encode_vec(&FramePrefix { length }).unwrap());
    decoder.next_message().unwrap_err();
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn framing_round_trips_whatever_the_write_boundaries(
        messages in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..300), 1..5),
        split in 1usize..50,
    ) {
        let mut stream = Vec::new();
        for message in &messages {
            let length = u32::try_from(message.len()).unwrap();
            stream.extend(encode_vec(&FramePrefix { length }).unwrap());
            stream.extend(message);
        }
        let mut decoder = FrameDecoder::new();
        let mut decoded = Vec::new();
        for chunk in stream.chunks(split) {
            decoder.push(chunk);
            while let Some(message) = decoder.next_message().unwrap() {
                decoded.push(message);
            }
        }
        prop_assert_eq!(decoded, messages);
    }
}
