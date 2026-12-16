use core::error::Error as _;

use ironrdp_core::{DecodeError, DecodeErrorKind, ReadCursor, decode, decode_cursor, encode_vec};
use ironrdp_pdu::gcc::{ChannelName, ChannelOptions};
use ironrdp_pdu::rdp::headers::ShareControlHeader;
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use ironrdp_pdu::x224::X224;
use ironrdp_pdu::{PduErrorKind, mcs};
use ironrdp_session::{ActiveStageBuilder, x224::Processor};
use ironrdp_svc::{
    CHANNEL_CHUNK_LENGTH, ChannelFlags, MAX_CHANNEL_CHUNK_LENGTH, MAX_STATIC_CHANNELS, StaticChannelKey,
    StaticChannelSet, StaticVirtualChannel, SvcClientProcessor, SvcMessage, SvcProcessor, SvcServerProcessor,
    make_channel_options,
};
use proptest::prelude::*;
use rstest::rstest;

const UNFRAGMENTED_MISMATCH: &str = "unfragmented channel data does not match its declared length";
const EXCEEDS_DECLARED: &str = "channel fragment sequence exceeds its declared length";
const TERMINAL_MISMATCH: &str = "terminal channel fragment does not match its declared length";
pub(crate) const EXCEEDS_MAX_SIZE: &str = "static channel message exceeds configured maximum size";

#[derive(Debug)]
struct RuntimeChannel {
    name: ChannelName,
    options: ChannelOptions,
}

impl RuntimeChannel {
    fn new(name: &str, options: ChannelOptions) -> Self {
        Self {
            name: ChannelName::from_utf8(name).expect("valid static channel name"),
            options,
        }
    }
}

ironrdp_svc::impl_as_any!(RuntimeChannel);

impl SvcProcessor for RuntimeChannel {
    fn channel_name(&self) -> ChannelName {
        self.name.clone()
    }

    fn channel_options(&self) -> ChannelOptions {
        self.options
    }

    fn process(&mut self, payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(vec![SvcMessage::from(payload.to_vec())])
    }
}

impl SvcClientProcessor for RuntimeChannel {}
impl SvcServerProcessor for RuntimeChannel {}

#[derive(Debug)]
struct StartingRuntimeChannel;

ironrdp_svc::impl_as_any!(StartingRuntimeChannel);

impl SvcProcessor for StartingRuntimeChannel {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_utf8("start").expect("valid static channel name")
    }

    fn start(&mut self) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(vec![SvcMessage::from(vec![1])])
    }

    fn process(&mut self, _payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

impl SvcServerProcessor for StartingRuntimeChannel {}

#[derive(Debug)]
struct TypedChannel<const ID: usize>;

impl<const ID: usize> ironrdp_core::AsAny for TypedChannel<ID> {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

impl<const ID: usize> SvcProcessor for TypedChannel<ID> {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_utf8("typed").expect("valid static channel name")
    }

    fn process(&mut self, _payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        Ok(Vec::new())
    }
}

pub(crate) fn channel_chunk(data: &[u8], length: u32, flags: ChannelControlFlags) -> Vec<u8> {
    let mut chunk = encode_vec(&ChannelPduHeader { length, flags }).expect("channel header should encode");
    chunk.extend_from_slice(data);
    chunk
}

#[derive(Debug)]
struct ContextChannel {
    context: Option<u64>,
    max_message_size: Option<usize>,
    delivered: Vec<(u64, Vec<u8>)>,
}

impl ContextChannel {
    fn new(context: Option<u64>, max_message_size: Option<usize>) -> Self {
        Self {
            context,
            max_message_size,
            delivered: Vec::new(),
        }
    }
}

ironrdp_core::impl_as_any!(ContextChannel);

impl SvcProcessor for ContextChannel {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"ctxtest\0")
    }

    fn max_message_size(&self) -> Option<usize> {
        self.max_message_size
    }

    fn message_context(&self) -> Option<u64> {
        self.context
    }

    fn process(&mut self, payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        panic!("process_with_context should intercept payload {payload:?}");
    }

    fn process_with_context(&mut self, context: u64, payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
        self.delivered.push((context, payload.to_vec()));
        Ok(vec![SvcMessage::from(context.to_le_bytes().to_vec())])
    }
}

fn set_context(channel: &mut StaticVirtualChannel, context: Option<u64>) {
    channel
        .channel_processor_downcast_mut::<ContextChannel>()
        .expect("context channel")
        .context = context;
}

fn delivered(channel: &StaticVirtualChannel) -> &[(u64, Vec<u8>)] {
    &channel
        .channel_processor_downcast_ref::<ContextChannel>()
        .expect("context channel")
        .delivered
}

fn expect_discarded(channel: &mut StaticVirtualChannel, data: &[u8], length: u32, flags: ChannelControlFlags) {
    assert!(
        channel
            .process(&channel_chunk(data, length, flags))
            .expect("chunk should succeed without delivery")
            .is_empty()
    );
}

fn expect_delivered(
    channel: &mut StaticVirtualChannel,
    data: &[u8],
    length: u32,
    flags: ChannelControlFlags,
    expected_context: u64,
) {
    let reply = channel
        .process(&channel_chunk(data, length, flags))
        .expect("chunk should complete delivery");
    assert_eq!(reply.len(), 1);
    assert_eq!(
        reply[0].encode_unframed_pdu().expect("encode reply"),
        expected_context.to_le_bytes()
    );
}

pub(crate) fn expect_invalid_length(
    channel: &mut StaticVirtualChannel,
    data: &[u8],
    length: u32,
    flags: ChannelControlFlags,
    expected_reason: &str,
) {
    let error = channel
        .process(&channel_chunk(data, length, flags))
        .expect_err("chunk should fail length validation");
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<DecodeError>())
        .expect("structured decode error");
    // oracle: mutant rejecting with the wrong length validation guard
    assert!(
        matches!(
            source.kind(),
            DecodeErrorKind::InvalidField {
                field: "length",
                reason,
                ..
            } if *reason == expected_reason
        ),
        "expected length error `{expected_reason}`, got {:?}",
        source.kind()
    );
}

#[test]
fn static_channel_default_context_forwards_reassembled_message_to_process() {
    let mut default_channel = StaticVirtualChannel::new(RuntimeChannel::new("default", ChannelOptions::empty()));
    expect_discarded(&mut default_channel, b"de", 7, ChannelControlFlags::FLAG_FIRST);
    let default_reply = default_channel
        .process(&channel_chunk(b"fault", 7, ChannelControlFlags::FLAG_LAST))
        .expect("default process_with_context should forward to process");
    // oracle: spec MS-RDPBCGR §3.1.5.2.2.1 (fragments are reassembled in order and dispatched on CHANNEL_FLAG_LAST)
    // oracle: mutant SvcProcessor::process_with_context or SvcProcessor::message_context default dropping the payload
    assert_eq!(default_reply.len(), 1);
    assert_eq!(
        default_reply[0].encode_unframed_pdu().expect("encode reply"),
        b"default"
    );
}

#[test]
fn static_channel_delivers_messages_with_their_captured_context() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(7), None));
    expect_delivered(&mut channel, b"plain", 5, ChannelControlFlags::empty(), 7);

    set_context(&mut channel, Some(11));
    expect_delivered(
        &mut channel,
        b"single",
        6,
        ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        11,
    );

    set_context(&mut channel, Some(42));
    expect_discarded(&mut channel, b"he", 5, ChannelControlFlags::FLAG_FIRST);
    expect_discarded(&mut channel, b"ll", 5, ChannelControlFlags::empty());
    expect_delivered(&mut channel, b"o", 5, ChannelControlFlags::FLAG_LAST, 42);

    // oracle: spec MS-RDPBCGR §3.1.5.2.2 ("does not contain the CHANNEL_FLAG_FIRST ... or CHANNEL_FLAG_LAST")
    // oracle: spec MS-RDPBCGR §3.1.5.2.2.1 (fragments are reassembled in order and dispatched on CHANNEL_FLAG_LAST)
    let payloads: Vec<&[u8]> = delivered(&channel)
        .iter()
        .map(|(_, payload)| payload.as_slice())
        .collect();
    assert_eq!(
        payloads,
        [b"plain".as_slice(), b"single".as_slice(), b"hello".as_slice()]
    );
    // oracle: mutant bypassing process_with_context or capturing message_context on the wrong fragment
    let contexts: Vec<u64> = delivered(&channel).iter().map(|(context, _)| *context).collect();
    assert_eq!(contexts, [7, 11, 42]);
}

// oracle: mutant delivering when message_context is None or retaining discarded bytes before a recipient attaches
#[test]
fn static_channel_without_context_discards_messages_and_delivers_after_attach() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(None, Some(4)));

    expect_discarded(&mut channel, b"abcd", 4, ChannelControlFlags::empty());
    expect_discarded(
        &mut channel,
        b"abcd",
        4,
        ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    );
    expect_discarded(&mut channel, b"ab", 4, ChannelControlFlags::FLAG_FIRST);
    expect_discarded(&mut channel, b"c", 4, ChannelControlFlags::empty());
    expect_discarded(&mut channel, b"d", 4, ChannelControlFlags::FLAG_LAST);
    assert!(delivered(&channel).is_empty());

    set_context(&mut channel, Some(9));
    expect_discarded(&mut channel, b"ok", 3, ChannelControlFlags::FLAG_FIRST);
    expect_delivered(&mut channel, b"!", 3, ChannelControlFlags::FLAG_LAST, 9);
    // oracle: spec MS-RDPBCGR §3.1.5.2.2.1 (fragments are reassembled in order and dispatched on CHANNEL_FLAG_LAST)
    assert_eq!(delivered(&channel), [(9, b"ok!".to_vec())]);
}

#[test]
fn static_channel_without_context_validates_declared_lengths_and_size_limit() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(None, Some(4)));

    // oracle: spec MS-RDPBCGR §2.2.6.1.1; spec MS-RDPBCGR §3.1.5.2.2.1
    // oracle: mutant skipping declared-length validation when message_context is None
    expect_invalid_length(
        &mut channel,
        b"ab",
        3,
        ChannelControlFlags::empty(),
        UNFRAGMENTED_MISMATCH,
    );
    expect_discarded(&mut channel, b"ab", 4, ChannelControlFlags::FLAG_FIRST);
    expect_invalid_length(&mut channel, b"c", 4, ChannelControlFlags::FLAG_LAST, TERMINAL_MISMATCH);

    // oracle: mutant retaining or delivering payload bytes or skipping max_message_size when message_context is None
    expect_invalid_length(
        &mut channel,
        b"12345",
        5,
        ChannelControlFlags::empty(),
        EXCEEDS_MAX_SIZE,
    );
    expect_discarded(&mut channel, b"12", 2, ChannelControlFlags::FLAG_FIRST);
    expect_invalid_length(
        &mut channel,
        b"345",
        2,
        ChannelControlFlags::FLAG_LAST,
        EXCEEDS_MAX_SIZE,
    );
    assert!(delivered(&channel).is_empty());
}

// oracle: mutant delivering a partial sequence across a context change or retaining discarded prefix bytes
#[test]
fn static_channel_context_change_mid_sequence_discards_partial_message() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(1), Some(8)));

    expect_discarded(&mut channel, b"old-", 8, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, Some(2));
    expect_discarded(&mut channel, b"mid-", 8, ChannelControlFlags::empty());
    set_context(&mut channel, Some(1));
    expect_discarded(&mut channel, b"", 8, ChannelControlFlags::FLAG_LAST);

    set_context(&mut channel, Some(1));
    expect_discarded(&mut channel, b"head", 8, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, Some(2));
    expect_discarded(&mut channel, b"tail", 8, ChannelControlFlags::FLAG_LAST);

    set_context(&mut channel, None);
    expect_discarded(&mut channel, b"drop", 8, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, Some(2));
    expect_discarded(&mut channel, b"keep", 8, ChannelControlFlags::FLAG_LAST);
    assert!(delivered(&channel).is_empty());

    set_context(&mut channel, Some(3));
    expect_discarded(&mut channel, b"new-", 7, ChannelControlFlags::FLAG_FIRST);
    expect_delivered(&mut channel, b"msg", 7, ChannelControlFlags::FLAG_LAST, 3);
    // oracle: spec MS-RDPBCGR §3.1.5.2.2.1 (fragments are reassembled in order and dispatched on CHANNEL_FLAG_LAST)
    assert_eq!(delivered(&channel), [(3, b"new-msg".to_vec())]);
}

#[test]
fn static_channel_context_change_mid_sequence_validates_lengths_and_size_limit() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(2), Some(8)));

    // oracle: spec MS-RDPBCGR §2.2.6.1.1; spec MS-RDPBCGR §3.1.5.2.2.1
    // oracle: mutant skipping declared-length validation after message_context changes
    expect_discarded(&mut channel, b"ab", 4, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, Some(3));
    expect_invalid_length(&mut channel, b"c", 4, ChannelControlFlags::FLAG_LAST, TERMINAL_MISMATCH);

    expect_discarded(&mut channel, b"ab", 3, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, None);
    expect_invalid_length(
        &mut channel,
        b"cde",
        3,
        ChannelControlFlags::FLAG_LAST,
        EXCEEDS_DECLARED,
    );

    // oracle: mutant skipping max_message_size checks after discarding a partial sequence
    set_context(&mut channel, Some(2));
    expect_discarded(&mut channel, b"1234", 4, ChannelControlFlags::FLAG_FIRST);
    set_context(&mut channel, Some(3));
    expect_invalid_length(
        &mut channel,
        b"56789",
        4,
        ChannelControlFlags::FLAG_LAST,
        EXCEEDS_MAX_SIZE,
    );
    assert!(delivered(&channel).is_empty());
}

// oracle: property round-trip; spec MS-RDPBCGR §3.1.5.2.1; spec MS-RDPBCGR §3.1.5.2.2.1
proptest! {
    #[test]
    fn static_channel_chunkify_and_dechunkify_round_trip_with_context(
        context in any::<u64>(),
        payload in proptest::collection::vec(any::<u8>(), 0..=4096),
    ) {
        let chunks = StaticVirtualChannel::chunkify(vec![SvcMessage::from(payload.clone())])
            .expect("chunkify should succeed");
        let (last_chunk, leading_chunks) = chunks.split_last().expect("chunkify always emits at least one chunk");
        let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(context), None));

        for chunk in leading_chunks {
            prop_assert!(
                channel
                    .process(chunk.filled())
                    .expect("non-final chunk should buffer")
                    .is_empty()
            );
        }

        let reply = channel
            .process(last_chunk.filled())
            .expect("final chunk should complete reassembly");
        prop_assert_eq!(reply.len(), 1);
        prop_assert_eq!(
            reply[0].encode_unframed_pdu().expect("encode reply"),
            context.to_le_bytes()
        );
        prop_assert_eq!(delivered(&channel), &[(context, payload)]);
    }
}

// oracle: mutant violating max_message_size or poisoning recovery across arbitrary fragment and context sequences
proptest! {
    #[test]
    fn static_channel_arbitrary_fragments_preserve_cap_and_recover(
        steps in proptest::collection::vec(
            (
                proptest::option::of(0u64..4),
                0u32..=24,
                any::<u32>(),
                proptest::collection::vec(any::<u8>(), 0..=24),
            ),
            1..=16,
        ),
    ) {
        const CAP: usize = 16;
        let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(0), Some(CAP)));
        let mut sequence_open = false;

        for (context, length, raw_flags, data) in steps {
            set_context(&mut channel, context);
            let flags = ChannelControlFlags::from_bits_retain(raw_flags);
            let first = flags.contains(ChannelControlFlags::FLAG_FIRST);
            let last = flags.contains(ChannelControlFlags::FLAG_LAST);
            let ok = channel.process(&channel_chunk(&data, length, flags)).is_ok();
            sequence_open = ok && (first || sequence_open) && !last;
        }

        for (_, payload) in delivered(&channel) {
            prop_assert!(payload.len() <= CAP);
        }

        set_context(&mut channel, Some(99));
        if sequence_open {
            let error = channel
                .process(&channel_chunk(b"o", 2, ChannelControlFlags::FLAG_FIRST))
                .expect_err("initial fragment while a sequence is open must fail and reset");
            prop_assert!(matches!(error.kind(), PduErrorKind::Decode));
        }
        expect_discarded(&mut channel, b"o", 2, ChannelControlFlags::FLAG_FIRST);
        expect_delivered(&mut channel, b"k", 2, ChannelControlFlags::FLAG_LAST, 99);
        prop_assert_eq!(delivered(&channel).last(), Some(&(99, b"ok".to_vec())));
    }
}

#[test]
fn runtime_channels_have_independent_keys_options_and_ids() {
    let first_name = ChannelName::from_utf8("first").expect("valid static channel name");
    let second_name = ChannelName::from_utf8("second").expect("valid static channel name");
    let mut channels = StaticChannelSet::new();
    let first = channels
        .insert_dynamic(RuntimeChannel::new("first", ChannelOptions::COMPRESS))
        .expect("dynamic key");
    let second = channels
        .insert_dynamic(RuntimeChannel::new("second", ChannelOptions::PRI_HIGH))
        .expect("dynamic key");

    assert_ne!(first, second);
    assert_eq!(channels.len(), 2);
    assert!(channels.get_by_key(first).is_some());
    assert!(channels.get_by_key(second).is_some());
    assert_eq!(
        make_channel_options(channels.get_by_channel_name_key(&first_name).expect("first channel").1),
        ChannelOptions::COMPRESS
    );
    assert_eq!(
        make_channel_options(
            channels
                .get_by_channel_name_key(&second_name)
                .expect("second channel")
                .1
        ),
        ChannelOptions::PRI_HIGH
    );

    channels.attach_channel_id_by_key(first, 1005);
    channels.attach_channel_id_by_key(second, 1006);
    assert_eq!(channels.get_channel_id_by_channel_name(&first_name), Some(1005));
    assert_eq!(channels.get_channel_id_by_channel_name(&second_name), Some(1006));

    assert_eq!(
        channels.attach_channel_id_by_key(StaticChannelKey::Dynamic(u64::MAX), 1005),
        None
    );
    assert_eq!(channels.get_channel_id_by_channel_name(&first_name), Some(1005));

    channels.attach_channel_id_by_key(second, 1005);
    assert_eq!(channels.get_channel_id_by_channel_name(&first_name), None);
    assert_eq!(channels.get_channel_id_by_channel_name(&second_name), Some(1005));
    assert_eq!(channels.get_key_by_channel_id(1005), Some(second));
}

#[test]
fn runtime_channels_enforce_the_static_channel_limit() {
    let mut channels = StaticChannelSet::new();

    for index in 0..MAX_STATIC_CHANNELS {
        assert!(
            channels
                .insert_dynamic(RuntimeChannel::new(&format!("ch{index:02}"), ChannelOptions::empty()))
                .is_some()
        );
    }

    assert!(
        channels
            .insert_dynamic(RuntimeChannel::new("overflow", ChannelOptions::empty()))
            .is_none()
    );
}

#[test]
fn typed_channels_enforce_the_static_channel_limit() {
    macro_rules! insert_typed_channels {
        ($channels:expr; $($id:literal),+ $(,)?) => {
            $(
                assert!($channels.insert(TypedChannel::<$id>).is_none());
            )+
        };
    }

    let mut channels = StaticChannelSet::new();
    insert_typed_channels!(
        channels;
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30
    );

    assert!(channels.insert(TypedChannel::<31>).is_none());
    assert_eq!(channels.len(), MAX_STATIC_CHANNELS);
    assert!(channels.get_by_type::<TypedChannel<31>>().is_none());
}

#[test]
fn dynamic_channels_are_included_in_startup_iteration() {
    let mut channels = StaticChannelSet::new();
    let key = channels.insert_dynamic(StartingRuntimeChannel).expect("dynamic key");
    channels.attach_channel_id_by_key(key, 1005);

    let startup_message_count = channels
        .iter_by_key_mut()
        .map(|(_, channel, channel_id)| {
            assert_eq!(channel_id, Some(1005));
            channel.start().expect("channel should start").len()
        })
        .sum::<usize>();

    assert_eq!(startup_message_count, 1);
}

#[test]
fn static_channel_rejects_malformed_chunk_sequences() {
    let mut channel = StaticVirtualChannel::new(RuntimeChannel::new("chunk", ChannelOptions::empty()));

    assert!(
        channel
            .process(&channel_chunk(b"last", 4, ChannelControlFlags::FLAG_LAST))
            .is_err()
    );
    assert!(
        channel
            .process(&channel_chunk(b"first", 10, ChannelControlFlags::FLAG_FIRST))
            .is_ok()
    );
    assert!(
        channel
            .process(&channel_chunk(b"nested", 10, ChannelControlFlags::FLAG_FIRST))
            .is_err()
    );
    assert!(
        channel
            .process(&channel_chunk(
                b"wrong",
                6,
                ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST
            ))
            .is_err()
    );
    assert!(
        channel
            .process(&channel_chunk(b"plain", 6, ChannelControlFlags::empty()))
            .is_err()
    );
    assert!(
        channel
            .process(&channel_chunk(
                b"complete",
                8,
                ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST
            ))
            .is_ok()
    );
}

#[test]
fn static_channel_bounds_compressed_chunk_sequences_by_declared_length() {
    let mut channel = StaticVirtualChannel::new(RuntimeChannel::new("chunk", ChannelOptions::empty()));
    let compressed = ChannelControlFlags::PACKET_COMPRESSED;

    // oracle: spec MS-RDPBCGR §2.2.6.1.1 (length is the total uncompressed length of the channel data)
    // oracle: mutant skipping the declared-length bound for PACKET_COMPRESSED fragments
    expect_discarded(&mut channel, b"abcd", 6, ChannelControlFlags::FLAG_FIRST | compressed);
    expect_invalid_length(&mut channel, b"efgh", 6, compressed, EXCEEDS_DECLARED);

    // oracle: mutant retaining rejected fragment bytes in the next sequence
    expect_discarded(&mut channel, b"abc", 6, ChannelControlFlags::FLAG_FIRST | compressed);
    let reply = channel
        .process(&channel_chunk(b"de", 6, ChannelControlFlags::FLAG_LAST | compressed))
        .expect("compressed sequence within its declared length should complete");
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].encode_unframed_pdu().expect("encode reply"), b"abcde");
}

// oracle: property; spec MS-RDPBCGR §2.2.6.1.1 (length is the total uncompressed length of the channel data)
// oracle: mutant skipping the declared-length bound for PACKET_COMPRESSED fragments
proptest! {
    #[test]
    fn static_channel_compressed_sequences_never_exceed_declared_length(
        declared in 0u32..=16,
        fragments in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..=8), 1..=4),
    ) {
        let mut channel = StaticVirtualChannel::new(RuntimeChannel::new("chunk", ChannelOptions::empty()));
        let declared_length = usize::try_from(declared).expect("small declared length");
        let last_index = fragments.len() - 1;
        let mut received_length = 0;

        for (index, fragment) in fragments.iter().enumerate() {
            let mut flags = ChannelControlFlags::PACKET_COMPRESSED;
            if index == 0 {
                flags |= ChannelControlFlags::FLAG_FIRST;
            }
            if index == last_index {
                flags |= ChannelControlFlags::FLAG_LAST;
            }

            received_length += fragment.len();
            if declared_length < received_length {
                expect_invalid_length(&mut channel, fragment, declared, flags, EXCEEDS_DECLARED);
                return Ok(());
            }

            let reply = channel
                .process(&channel_chunk(fragment, declared, flags))
                .expect("fragment within the declared length should be accepted");
            if index == last_index {
                prop_assert_eq!(reply.len(), 1);
                prop_assert_eq!(reply[0].encode_unframed_pdu().expect("encode reply"), fragments.concat());
            } else {
                prop_assert!(reply.is_empty());
            }
        }
    }
}

#[test]
fn static_channel_decompresses_chunks_before_reassembly() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(7), None));
    let compressed = ChannelControlFlags::PACKET_COMPRESSED;
    let mut calls = 0;
    let mut decompress = |chunk: &[u8], flags: ChannelControlFlags| {
        calls += 1;
        assert!(flags.contains(compressed));
        Ok(match chunk {
            b"abc" => b"hello ".to_vec(),
            b"de" => b"world".to_vec(),
            other => panic!("unexpected compressed chunk {other:?}"),
        })
    };

    let reply = channel
        .process_with_decompression(
            &channel_chunk(b"abc", 11, ChannelControlFlags::FLAG_FIRST | compressed),
            &mut decompress,
        )
        .expect("first compressed chunk should be accepted");
    assert!(reply.is_empty());

    let reply = channel
        .process_with_decompression(
            &channel_chunk(b"de", 11, ChannelControlFlags::FLAG_LAST | compressed),
            &mut decompress,
        )
        .expect("last compressed chunk should complete the message");

    assert_eq!(reply.len(), 1);
    assert_eq!(delivered(&channel), &[(7, b"hello world".to_vec())]);
    assert_eq!(calls, 2);
}

#[test]
fn static_channel_invokes_decompressor_for_flush_only_chunks() {
    let mut channel = StaticVirtualChannel::new(ContextChannel::new(Some(7), None));
    let mut calls = Vec::new();
    let mut decompress = |chunk: &[u8], flags: ChannelControlFlags| {
        calls.push(flags);
        Ok(chunk.to_vec())
    };

    let reply = channel
        .process_with_decompression(
            &channel_chunk(
                b"before",
                6,
                ChannelControlFlags::FLAG_FIRST
                    | ChannelControlFlags::FLAG_LAST
                    | ChannelControlFlags::PACKET_COMPRESSED,
            ),
            &mut decompress,
        )
        .expect("a compressed chunk should be accepted");
    assert_eq!(reply.len(), 1);

    let reply = channel
        .process_with_decompression(
            &channel_chunk(
                b"reset",
                5,
                ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST | ChannelControlFlags::PACKET_FLUSHED,
            ),
            &mut decompress,
        )
        .expect("a flush-only chunk should be accepted");
    assert_eq!(reply.len(), 1);

    let reply = channel
        .process_with_decompression(
            &channel_chunk(
                b"after",
                5,
                ChannelControlFlags::FLAG_FIRST
                    | ChannelControlFlags::FLAG_LAST
                    | ChannelControlFlags::PACKET_COMPRESSED,
            ),
            &mut decompress,
        )
        .expect("a compressed chunk after the flush should be accepted");
    assert_eq!(reply.len(), 1);

    assert_eq!(
        delivered(&channel),
        &[(7, b"before".to_vec()), (7, b"reset".to_vec()), (7, b"after".to_vec())]
    );
    assert_eq!(calls.len(), 3, "the flush-only chunk must reach the decompressor");
    assert!(calls[0].contains(ChannelControlFlags::PACKET_COMPRESSED));
    assert!(calls[1].contains(ChannelControlFlags::PACKET_FLUSHED));
    assert!(!calls[1].contains(ChannelControlFlags::PACKET_COMPRESSED));
    assert!(calls[2].contains(ChannelControlFlags::PACKET_COMPRESSED));
}

#[test]
fn static_channel_chunks_show_protocol_header_only_when_requested() {
    // Windows drops multi-chunk RDPDR PDUs that carry CHANNEL_FLAG_SHOW_PROTOCOL, so chunking
    // must not add it on its own.
    let chunks = StaticVirtualChannel::chunkify(vec![SvcMessage::from(vec![0; CHANNEL_CHUNK_LENGTH + 1])])
        .expect("static channel message should chunk");
    assert_eq!(chunks.len(), 2);
    for chunk in chunks {
        let header = decode::<ChannelPduHeader>(chunk.filled()).expect("channel header should decode");
        assert!(!header.flags.contains(ChannelControlFlags::FLAG_SHOW_PROTOCOL));
    }

    let chunks = StaticVirtualChannel::chunkify(vec![
        SvcMessage::from(vec![0; CHANNEL_CHUNK_LENGTH + 1]).with_flags(ChannelFlags::SHOW_PROTOCOL),
    ])
    .expect("static channel message should chunk");
    assert_eq!(chunks.len(), 2);
    for chunk in chunks {
        let header = decode::<ChannelPduHeader>(chunk.filled()).expect("channel header should decode");
        assert!(header.flags.contains(ChannelControlFlags::FLAG_SHOW_PROTOCOL));
    }
}

#[test]
fn static_channel_chunk_size_defaults_to_1600_and_rejects_out_of_range_values() {
    let mut channels = StaticChannelSet::new();

    assert_eq!(channels.maximum_chunk_size(), CHANNEL_CHUNK_LENGTH);
    assert!(!channels.set_maximum_chunk_size(CHANNEL_CHUNK_LENGTH - 1));
    assert_eq!(channels.maximum_chunk_size(), CHANNEL_CHUNK_LENGTH);
    assert!(!channels.set_maximum_chunk_size(MAX_CHANNEL_CHUNK_LENGTH + 1));
    assert_eq!(channels.maximum_chunk_size(), CHANNEL_CHUNK_LENGTH);
    assert!(channels.set_maximum_chunk_size(MAX_CHANNEL_CHUNK_LENGTH));
    assert_eq!(channels.maximum_chunk_size(), MAX_CHANNEL_CHUNK_LENGTH);
}

#[test]
fn session_chunks_omit_show_protocol_without_the_channel_option() {
    let channel_name = ChannelName::from_utf8("rdpdr").expect("valid static channel name");
    let mut channels = StaticChannelSet::new();
    let key = channels
        .insert_dynamic(RuntimeChannel::new("rdpdr", ChannelOptions::COMPRESS_RDP))
        .expect("dynamic key");
    channels.attach_channel_id_by_key(key, 1005);
    let active_stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        rdp_security: None,
    }
    .build();

    let frame = active_stage
        .process_svc_messages_by_name(&channel_name, vec![SvcMessage::from(vec![0; CHANNEL_CHUNK_LENGTH + 1])])
        .expect("channel should be encodable");

    let mut cursor = ReadCursor::new(&frame);
    for _ in 0..2 {
        let chunk: X224<mcs::SendDataRequest<'_>> = decode_cursor(&mut cursor).expect("chunk should decode");
        let header = decode::<ChannelPduHeader>(chunk.0.user_data.as_ref()).expect("header should decode");
        assert!(!header.flags.contains(ChannelControlFlags::FLAG_SHOW_PROTOCOL));
    }
    assert!(cursor.is_empty());
}

#[test]
fn reactivated_session_applies_the_static_channel_chunk_size() {
    let channel_name = ChannelName::from_utf8("runtime").expect("valid static channel name");
    let mut channels = StaticChannelSet::new();
    // CHANNEL_OPTION_SHOW_PROTOCOL makes the session flag every chunk with CHANNEL_FLAG_SHOW_PROTOCOL.
    let key = channels
        .insert_dynamic(RuntimeChannel::new("runtime", ChannelOptions::SHOW_PROTOCOL))
        .expect("dynamic key");
    channels.attach_channel_id_by_key(key, 1005);

    let mut active_stage = ActiveStageBuilder {
        static_channels: channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        rdp_security: None,
    }
    .build();
    assert!(active_stage.reactivate(1003, 1002, 2, false, false, 4096));
    assert!(!active_stage.reactivate(2003, 2002, 3, true, true, CHANNEL_CHUNK_LENGTH - 1));
    let frame = active_stage
        .process_svc_messages_by_name(&channel_name, vec![SvcMessage::from(vec![0; 4097])])
        .expect("runtime channel should be encodable");

    let mut cursor = ReadCursor::new(&frame);
    let first: X224<mcs::SendDataRequest<'_>> = decode_cursor(&mut cursor).expect("first chunk should decode");
    let second: X224<mcs::SendDataRequest<'_>> = decode_cursor(&mut cursor).expect("second chunk should decode");
    assert!(cursor.is_empty());

    let first_header = decode::<ChannelPduHeader>(first.0.user_data.as_ref()).expect("first header should decode");
    assert_eq!(first.0.initiator_id, 1002);
    assert_eq!(first_header.length, 4097);
    assert_eq!(first.0.user_data.len() - 8, 4096);
    assert!(
        first_header
            .flags
            .contains(ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_SHOW_PROTOCOL)
    );
    assert!(!first_header.flags.contains(ChannelControlFlags::FLAG_LAST));

    let second_header = decode::<ChannelPduHeader>(second.0.user_data.as_ref()).expect("second header should decode");
    assert_eq!(second_header.length, 4097);
    assert_eq!(second.0.user_data.len() - 8, 1);
    assert!(
        second_header
            .flags
            .contains(ChannelControlFlags::FLAG_LAST | ChannelControlFlags::FLAG_SHOW_PROTOCOL)
    );
    assert!(!second_header.flags.contains(ChannelControlFlags::FLAG_FIRST));

    let shutdown = active_stage
        .graceful_shutdown()
        .expect("shutdown should encode")
        .pop()
        .expect("shutdown should have a response frame");
    let ironrdp_session::ActiveStageOutput::ResponseFrame(shutdown) = shutdown else {
        panic!("shutdown should have a response frame");
    };
    let shutdown = decode::<X224<mcs::SendDataRequest<'_>>>(&shutdown)
        .expect("shutdown should decode")
        .0;
    let shutdown_header =
        decode::<ShareControlHeader>(shutdown.user_data.as_ref()).expect("shutdown header should decode");
    assert_eq!(shutdown.initiator_id, 1002);
    assert_eq!(shutdown.channel_id, 1003);
    assert_eq!(shutdown_header.share_id, 2);
}

#[test]
fn session_encodes_messages_for_runtime_channel_name() {
    let channel_name = ChannelName::from_utf8("runtime").expect("valid static channel name");
    let mut channels = StaticChannelSet::new();
    let key = channels
        .insert_dynamic(RuntimeChannel::new("runtime", ChannelOptions::empty()))
        .expect("dynamic key");
    channels.attach_channel_id_by_key(key, 1005);

    let processor = Processor::new(channels, 1002, 1003, None, 1);
    let frame = processor
        .process_svc_messages_by_name(&channel_name, vec![SvcMessage::from(vec![1, 2, 3])])
        .expect("runtime channel should be encodable");
    let request = decode::<X224<mcs::SendDataRequest<'_>>>(&frame)
        .expect("encoded runtime channel frame should decode")
        .0;

    assert_eq!(request.channel_id, 1005);
}

fn set_channel(set: &mut StaticChannelSet) -> &mut StaticVirtualChannel {
    set.get_by_type_mut::<ContextChannel>().expect("context channel")
}

/// A set holding `channel`, bounded at `limit` before the channel is inserted.
fn limit_then_insert(limit: usize, channel: ContextChannel) -> StaticChannelSet {
    let mut set = StaticChannelSet::new();
    set.set_max_message_size(limit);
    set.insert(channel);
    set
}

/// A set holding `channel`, bounded at `limit` after the channel is inserted.
fn insert_then_limit(limit: usize, channel: ContextChannel) -> StaticChannelSet {
    let mut set = StaticChannelSet::new();
    set.insert(channel);
    set.set_max_message_size(limit);
    set
}

type BoundedSet = fn(usize, ContextChannel) -> StaticChannelSet;

#[rstest]
// oracle: mutant applying a set's message limit only to channels inserted before, or only after, it was set.
#[case::set_limit(8, None)]
// oracle: mutant taking the larger of a processor's own message limit and the set's.
#[case::stricter_processor_limit(32, Some(8))]
fn a_message_over_the_limit_in_force_is_refused(
    #[case] set_limit: usize,
    #[case] processor_limit: Option<usize>,
    #[values(limit_then_insert, insert_then_limit)] bounded_set: BoundedSet,
) {
    let mut set = bounded_set(set_limit, ContextChannel::new(Some(1), processor_limit));
    expect_invalid_length(
        set_channel(&mut set),
        b"a",
        16,
        ChannelControlFlags::FLAG_FIRST,
        EXCEEDS_MAX_SIZE,
    );
}

// oracle: mutant ignoring a set's message limit for a runtime-defined channel.
#[test]
fn a_set_limit_bounds_a_runtime_defined_channel() {
    let mut set = StaticChannelSet::new();
    set.set_max_message_size(8);
    let key = set
        .insert_dynamic(RuntimeChannel::new("runtime", ChannelOptions::empty()))
        .expect("dynamic key");
    expect_invalid_length(
        set.get_by_key_mut(key).expect("runtime channel"),
        b"a",
        16,
        ChannelControlFlags::FLAG_FIRST,
        EXCEEDS_MAX_SIZE,
    );
}

// oracle: mutant applying a set's message limit over a processor's own, for a channel inserted before or after the
// limit is set.
#[rstest]
#[case::inserted_later(limit_then_insert)]
#[case::already_inserted(insert_then_limit)]
fn a_processor_limit_takes_precedence_over_the_set_limit(#[case] bounded_set: BoundedSet) {
    let mut set = bounded_set(8, ContextChannel::new(Some(1), Some(32)));
    expect_delivered(
        set_channel(&mut set),
        &[0; 16],
        16,
        ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        1,
    );
}
