use std::sync::{Arc, Mutex};

use ironrdp_dvc::DvcProcessor as _;
use ironrdp_mmr::client::{
    ClientRequest, MAX_RENDERERS_PER_SOURCE, MAX_SOURCES, MmrClient, MmrHandler, Outbox, RendererId, StreamKind,
    read_batch_size,
};
use ironrdp_mmr::msg::{Capabilities, LayerGroupParameters, SinkInitParams};
use ironrdp_mmr::remoting::{
    AudioDecoderConfig, DemuxerStreamReadUntilCallback, MediaFrame, Rect, VideoCodec, VideoDecoderConfig,
};
use ironrdp_mmr::webrtc::WebRtcControl;

use super::{CHANNEL_ID, dvc_payloads, encoded, framed};

const SOURCE: u32 = 7;
const RENDERER: RendererId = RendererId {
    source_id: SOURCE,
    handle: 5,
};

#[derive(Debug, Clone, PartialEq)]
enum Event {
    SinkInit(Option<i64>, Option<SinkInitParams>),
    SourceCreated(u32),
    RendererCreated(RendererId),
    RendererReleased(RendererId),
    InitializeRenderer(RendererId, Option<AudioDecoderConfig>, Option<VideoDecoderConfig>),
    Flush(RendererId),
    StartPlayingFrom(RendererId, Option<i64>),
    SetPlaybackRate(RendererId, f64),
    SetVolume(RendererId, f64),
    SetLoop(RendererId, bool),
    RendererMapping(Option<u32>, u32, Option<i64>),
    LayerGroup(Option<u32>, Option<i64>, LayerGroupParameters),
    DestroyLayerGroup(Option<i64>),
    MediaFrame(RendererId, StreamKind, MediaFrame),
    ReadUntilCallback(RendererId, StreamKind),
    WebRtc(Option<u32>, WebRtcControl),
    Closed,
}

struct Recorder(Arc<Mutex<Vec<Event>>>);

impl Recorder {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

impl MmrHandler for Recorder {
    fn sink_init(&mut self, host_version: Option<i64>, params: Option<&SinkInitParams>) -> Capabilities {
        self.push(Event::SinkInit(host_version, params.copied()));
        Capabilities {
            audio_codecs: vec![ironrdp_mmr::remoting::AudioCodec::AAC],
            video_codecs: vec![VideoCodec::H264],
            client_version: Some("1.0".to_owned()),
            field_10: Some(1),
            field_20: Some(true),
            ..Capabilities::default()
        }
    }

    fn source_created(&mut self, source_id: u32) {
        self.push(Event::SourceCreated(source_id));
    }

    fn renderer_mapping(&mut self, source_id: Option<u32>, renderer_id: u32, mapping_id: Option<i64>) {
        self.push(Event::RendererMapping(source_id, renderer_id, mapping_id));
    }

    fn configure_layer_group(
        &mut self,
        source_id: Option<u32>,
        mapping_id: Option<i64>,
        params: &LayerGroupParameters,
    ) {
        self.push(Event::LayerGroup(source_id, mapping_id, *params));
    }

    fn destroy_layer_group(&mut self, mapping_id: Option<i64>) {
        self.push(Event::DestroyLayerGroup(mapping_id));
    }

    fn renderer_created(&mut self, renderer: RendererId) {
        self.push(Event::RendererCreated(renderer));
    }

    fn renderer_released(&mut self, renderer: RendererId) {
        self.push(Event::RendererReleased(renderer));
    }

    fn initialize_renderer(
        &mut self,
        renderer: RendererId,
        audio: Option<&AudioDecoderConfig>,
        video: Option<&VideoDecoderConfig>,
        out: &mut Outbox,
    ) -> bool {
        self.push(Event::InitializeRenderer(renderer, audio.cloned(), video.cloned()));
        out.push(ClientRequest::ReadUntil {
            renderer,
            stream: StreamKind::Video,
            count: 5,
        });
        true
    }

    fn flush(&mut self, renderer: RendererId, _audio_count: Option<u32>, _video_count: Option<u32>) {
        self.push(Event::Flush(renderer));
    }

    fn start_playing_from(&mut self, renderer: RendererId, time_usec: Option<i64>, _out: &mut Outbox) {
        self.push(Event::StartPlayingFrom(renderer, time_usec));
    }

    fn set_playback_rate(&mut self, renderer: RendererId, rate: f64, _out: &mut Outbox) {
        self.push(Event::SetPlaybackRate(renderer, rate));
    }

    fn set_volume(&mut self, renderer: RendererId, volume: f64) {
        self.push(Event::SetVolume(renderer, volume));
    }

    fn set_loop(&mut self, renderer: RendererId, enabled: bool) {
        self.push(Event::SetLoop(renderer, enabled));
    }

    fn media_frame(&mut self, renderer: RendererId, stream: StreamKind, frame: MediaFrame, _out: &mut Outbox) {
        self.push(Event::MediaFrame(renderer, stream, frame));
    }

    fn read_until_callback(
        &mut self,
        renderer: RendererId,
        stream: StreamKind,
        _callback: &DemuxerStreamReadUntilCallback,
        _out: &mut Outbox,
    ) {
        self.push(Event::ReadUntilCallback(renderer, stream));
    }

    fn webrtc(&mut self, object_id: Option<u32>, control: WebRtcControl, _out: &mut Outbox) {
        self.push(Event::WebRtc(object_id, control));
    }

    fn channel_closed(&mut self) {
        self.push(Event::Closed);
    }
}

fn started_client() -> (MmrClient, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = MmrClient::new(Box::new(Recorder(Arc::clone(&events))));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, events)
}

fn process(client: &mut MmrClient, message: &[u8]) -> Vec<Vec<u8>> {
    encoded(&client.process(CHANNEL_ID, &framed(message)).expect("process message"))
}

fn take(events: &Arc<Mutex<Vec<Event>>>) -> Vec<Event> {
    core::mem::take(&mut *events.lock().unwrap())
}

const SINK_INIT: [u8; 14] = [
    0x10, 0x02, // type: MSRDC_RPC
    0x22, 0x0A, // control, 10 bytes
    0x08, 0x00, //   type: SINK_INIT
    0x18, 0x01, //   value: host version 1
    0x4A, 0x04, //   sink_init, 4 bytes
    0x08, 0x02, //     occlusion_version: 2
    0x20, 0x00, //     stream_is_demuxer_handle: false
];

const SOURCE_INIT: [u8; 8] = [
    0x08, 0x07, // id: source 7
    0x10, 0x02, // type: MSRDC_RPC
    0x22, 0x02, // control, 2 bytes
    0x08, 0x02, //   type: SOURCE_INIT
];

const ACQUIRE_RENDERER: [u8; 12] = [
    0x08, 0x07, // id: source 7
    0x10, 0x01, // type: CAST_RPC
    0x1A, 0x06, // rpc, 6 bytes
    0x08, 0x00, //   handle: 0
    0x10, 0x01, //   proc: RPC_ACQUIRE_RENDERER
    0x18, 0x05, //   integer_value: renderer handle 5
];

const R_INITIALIZE_VIDEO_ONLY: [u8; 31] = [
    0x08, 0x07, // id: source 7
    0x10, 0x01, // type: CAST_RPC
    0x1A, 0x19, // rpc, 25 bytes
    0x08, 0x05, //   handle: renderer 5
    0x10, 0xE8, 0x07, //   proc: RPC_R_INITIALIZE (1000)
    0xA2, 0x06, 0x11, //   renderer_initialize_rpc (100), 17 bytes
    0x08, 0x01, //     client_handle: 1
    0x10, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, //     audio_demuxer_handle: -1
    0x18, 0x09, //     video_demuxer_handle: 9
    0x20, 0x02, //     callback_handle: 2
];

const DS_INITIALIZE_CALLBACK_H264: [u8; 20] = [
    0x08, 0x07, // id: source 7
    0x10, 0x01, // type: CAST_RPC
    0x1A, 0x0E, // rpc, 14 bytes
    0x08, 0x09, //   handle: demuxer 9
    0x10, 0x9C, 0x18, //   proc: RPC_DS_INITIALIZE_CALLBACK (3100)
    0x82, 0x19, 0x06, //   demuxerstream_initializecb_rpc (400), 6 bytes
    0x08, 0x02, //     type: 2
    0x1A, 0x02, //     video_decoder_config, 2 bytes
    0x08, 0x01, //       codec: H.264
];

/// Runs the session start, source creation and renderer initialization of a video-only stream.
fn client_with_video_renderer() -> (MmrClient, Arc<Mutex<Vec<Event>>>) {
    let (mut client, events) = started_client();
    process(&mut client, &SINK_INIT);
    process(&mut client, &SOURCE_INIT);
    process(&mut client, &ACQUIRE_RENDERER);
    process(&mut client, &R_INITIALIZE_VIDEO_ONLY);
    process(&mut client, &DS_INITIALIZE_CALLBACK_H264);
    take(&events);
    (client, events)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Session start
#[test]
fn sink_init_is_answered_with_capabilities() {
    let (mut client, events) = started_client();

    let replies = process(&mut client, &SINK_INIT);

    assert_eq!(
        replies,
        [
            vec![0x1C], // length prefix, written separately
            vec![
                0x10, 0x02, // type: MSRDC_RPC, no id
                0x22, 0x18, // control, 24 bytes
                0x08, 0x01, //   type: SINK_INIT_CB
                0x10, 0x00, //   status: 0
                0x22, 0x12, //   capabilities, 18 bytes
                0x0B, 0x10, 0x01, 0x0C, //     audio codec group: AAC
                0x1B, 0x20, 0x01, 0x1C, //     video codec group: H.264
                0x32, 0x03, b'1', b'.', b'0', //     client_version
                0x50, 0x01, //     field 10: 1
                0xA0, 0x01, 0x01, //     field 20: true
            ],
        ]
    );
    assert_eq!(
        take(&events),
        [Event::SinkInit(
            Some(1),
            Some(SinkInitParams {
                occlusion_version: Some(2),
                stream_is_demuxer_handle: Some(false),
                ..SinkInitParams::default()
            })
        )]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams
#[test]
fn acquire_renderer_is_answered_with_the_same_handle() {
    let (mut client, events) = started_client();
    process(&mut client, &SOURCE_INIT);

    let replies = process(&mut client, &ACQUIRE_RENDERER);

    assert_eq!(
        replies,
        [
            vec![0x0C],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x01, // type: CAST_RPC
                0x1A, 0x06, // rpc, 6 bytes
                0x08, 0x05, //   handle: 5
                0x10, 0x02, //   proc: RPC_ACQUIRE_RENDERER_DONE
                0x18, 0x05, //   integer_value: 5
            ],
        ]
    );
    assert_eq!(
        take(&events),
        [Event::SourceCreated(SOURCE), Event::RendererCreated(RENDERER)]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (RPC_DS_INITIALIZE to each stream's remote handle with a local handle, RPC_R_INITIALIZE_CALLBACK once every stream reported)
// oracle: mutant a local demuxer handle other than the remote one, which IronRDP uses as its own, in RPC_DS_INITIALIZE and RPC_DS_READUNTIL
#[test]
fn renderer_initialization_waits_for_every_stream() {
    let (mut client, events) = started_client();
    process(&mut client, &SINK_INIT);
    process(&mut client, &SOURCE_INIT);
    process(&mut client, &ACQUIRE_RENDERER);
    take(&events);

    let replies = process(&mut client, &R_INITIALIZE_VIDEO_ONLY);

    assert_eq!(
        replies,
        [
            vec![0x0D],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x01, // type: CAST_RPC
                0x1A, 0x07, // rpc, 7 bytes
                0x08, 0x09, //   handle: remote demuxer 9
                0x10, 0xB8, 0x17, //   proc: RPC_DS_INITIALIZE (3000)
                0x18, 0x09, //   integer_value: local handle 9
            ],
        ]
    );
    assert!(
        take(&events).is_empty(),
        "the renderer waits for the stream configuration"
    );

    let replies = process(&mut client, &DS_INITIALIZE_CALLBACK_H264);

    assert_eq!(
        replies,
        [
            vec![0x0D],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x01, // type: CAST_RPC
                0x1A, 0x07, // rpc, 7 bytes
                0x08, 0x05, //   handle: renderer 5
                0x10, 0xCC, 0x08, //   proc: RPC_R_INITIALIZE_CALLBACK (1100)
                0x30, 0x01, //   boolean_value: true
            ],
            vec![0x12],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x01, // type: CAST_RPC
                0x1A, 0x0C, // rpc, 12 bytes
                0x08, 0x09, //   handle: remote demuxer 9
                0x10, 0xB9, 0x17, //   proc: RPC_DS_READUNTIL (3001)
                0xE2, 0x12, 0x04, //   demuxerstream_readuntil_rpc (300), 4 bytes
                0x08, 0x09, //     callback_handle: local handle 9
                0x10, 0x05, //     count: 5
            ],
        ]
    );
    assert_eq!(
        take(&events),
        [Event::InitializeRenderer(
            RENDERER,
            None,
            Some(VideoDecoderConfig {
                codec: Some(VideoCodec::H264),
                ..VideoDecoderConfig::default()
            })
        )]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Reading frames
#[test]
fn read_until_count_is_cumulative() {
    let (mut client, _events) = client_with_video_renderer();

    let replies = dvc_payloads(
        &client
            .send(vec![ClientRequest::ReadUntil {
                renderer: RENDERER,
                stream: StreamKind::Video,
                count: 10,
            }])
            .unwrap(),
    );

    assert_eq!(replies[0], [0x12]);
    assert_eq!(
        replies[1][replies[1].len() - 2..],
        [0x10, 0x0F],
        "count: 5 requested on initialization plus 10"
    );
}

// oracle: reference Chromium media/remoting/stream_provider.cc (OnReadUntilCallback takes the callback's count as the total of frames received, and the next read asks for a batch beyond it)
#[test]
fn a_read_that_ends_early_restarts_the_count_from_the_frames_sent() {
    let (mut client, events) = client_with_video_renderer();

    let replies = process(
        &mut client,
        &[
            0x08, 0x07, // id: source 7
            0x10, 0x01, // type: CAST_RPC
            0x1A, 0x0C, // rpc, 12 bytes
            0x08, 0x09, //   handle: demuxer 9
            0x10, 0x9D, 0x18, //   proc: RPC_DS_READUNTIL_CALLBACK (3101)
            0x8A, 0x19, 0x04, //   demuxerstream_readuntilcb_rpc (401), 4 bytes
            0x08, 0x02, //     status: kConfigChanged
            0x10, 0x02, //     count: 2 of the 5 requested on initialization
        ],
    );
    assert!(replies.is_empty());
    assert_eq!(take(&events), [Event::ReadUntilCallback(RENDERER, StreamKind::Video)]);

    let replies = dvc_payloads(
        &client
            .send(vec![ClientRequest::ReadUntil {
                renderer: RENDERER,
                stream: StreamKind::Video,
                count: 5,
            }])
            .unwrap(),
    );

    assert_eq!(
        replies[1][replies[1].len() - 2..],
        [0x10, 0x07],
        "count: the 2 frames sent plus 5"
    );
}

/// The decoder accepts a message of at most `MAX_MESSAGE_SIZE` bytes, so a channel write holds at most that message
/// and its longest prefix.
// oracle: mutant MmrClient without a max_message_size bound, so DRDYNVC reassembles a write of any declared size
// oracle: mutant keeping the channel open after refusing a write, or not telling the handler it closed
#[test]
fn drdynvc_refuses_a_data_first_declaring_more_than_a_message_and_its_prefix() {
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_dvc::pdu::{
        ClosePdu, CreateRequestPdu, DataFirstPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu,
    };
    use ironrdp_mmr::frame::{MAX_MESSAGE_SIZE, MAX_PREFIX_LEN};
    use ironrdp_svc::SvcProcessor as _;

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut drdynvc =
        ironrdp_dvc::DrdynvcClient::new().with_dynamic_channel(MmrClient::new(Box::new(Recorder(Arc::clone(&events)))));
    let create = encode_vec(&DrdynvcServerPdu::Create(CreateRequestPdu::new(
        CHANNEL_ID,
        ironrdp_mmr::CHANNEL_NAME.to_owned(),
    )))
    .expect("Create Request should encode");
    drdynvc.process(&create).expect("Create Request should be processed");
    let data_first = |total_size: usize| {
        encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(DataFirstPdu::new(
            CHANNEL_ID,
            u32::try_from(total_size).unwrap(),
            framed(&SINK_INIT),
        ))))
        .expect("DataFirst should encode")
    };
    let bound = MAX_PREFIX_LEN + MAX_MESSAGE_SIZE;

    // The client closes only this channel, and the server can open it again.
    let responses = drdynvc
        .process(&data_first(bound + 1))
        .expect("an oversized write closes its channel");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        decode::<DrdynvcClientPdu>(&responses[0].encode_unframed_pdu().unwrap()).unwrap(),
        DrdynvcClientPdu::Close(ClosePdu::new(CHANNEL_ID))
    );
    assert_eq!(take(&events), [Event::Closed]);
    drdynvc.process(&create).expect("the server opens the channel again");

    // A write of exactly the bound is still reassembled.
    assert!(drdynvc.process(&data_first(bound)).unwrap().is_empty());
    assert!(take(&events).is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Reading frames
#[test]
fn read_batch_is_one_second_of_frames_between_5_and_50() {
    assert_eq!(read_batch_size(None), 5);
    assert_eq!(read_batch_size(Some(0)), 5);
    assert_eq!(read_batch_size(Some(40_000)), 25);
    assert_eq!(read_batch_size(Some(500_000)), 5);
    assert_eq!(read_batch_size(Some(1_000)), 50);
}

/// An `MSRDC_DATA` message for source 7 and `stream`, holding a frame at 1000 microseconds with the data `AA BB CC`.
fn media_data(stream: u8) -> [u8; 23] {
    [
        0x08, 0x07, // id: source 7
        0x10, 0x03, // type: MSRDC_DATA
        0x28, stream, // stream
        0x32, 0x0F, // data, 15 bytes
        0x00, 0x00, 0x05, 0x08, 0xE8, 0x07, 0x18, 0x01, 0x00, 0x00, 0x00, 0x03, 0xAA, 0xBB, 0xCC,
    ]
}

/// Asserts that `events` are the one video frame [`media_data`] holds, for [`RENDERER`].
fn assert_one_video_frame(events: &[Event]) {
    let [Event::MediaFrame(renderer, StreamKind::Video, frame)] = events else {
        panic!("expected one video frame, got {events:?}");
    };
    assert_eq!(*renderer, RENDERER);
    assert_eq!(frame.buffer.timestamp_usec, Some(1000));
    assert_eq!(frame.data, [0xAA, 0xBB, 0xCC]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcMmrRpcMessage
#[test]
fn media_frame_is_routed_by_stream_index() {
    let (mut client, events) = client_with_video_renderer();

    let replies = process(&mut client, &media_data(0));

    assert!(replies.is_empty());
    assert_one_video_frame(&take(&events));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §MsRdcMmrRpcMessage (the `stream` field holds the remote demuxer handle when SinkInitParams field 4 is set)
#[test]
fn media_frame_is_routed_by_demuxer_handle_when_the_server_says_so() {
    let (mut client, events) = started_client();
    process(
        &mut client,
        &[
            0x10, 0x02, // type: MSRDC_RPC
            0x22, 0x0A, // control, 10 bytes
            0x08, 0x00, //   type: SINK_INIT
            0x18, 0x01, //   value: host version 1
            0x4A, 0x04, //   sink_init, 4 bytes
            0x08, 0x02, //     occlusion_version: 2
            0x20, 0x01, //     stream_is_demuxer_handle: true
        ],
    );
    process(&mut client, &SOURCE_INIT);
    process(&mut client, &ACQUIRE_RENDERER);
    process(&mut client, &R_INITIALIZE_VIDEO_ONLY);
    process(&mut client, &DS_INITIALIZE_CALLBACK_H264);
    take(&events);

    process(&mut client, &media_data(0));
    assert!(take(&events).is_empty(), "no stream has handle 0");

    process(&mut client, &media_data(9));
    assert_one_video_frame(&take(&events));
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback
#[test]
fn flush_is_answered_and_playback_calls_reach_the_handler() {
    let (mut client, events) = client_with_video_renderer();

    let replies = process(
        &mut client,
        &[
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x0A, // source 7, CAST_RPC, rpc of 10 bytes
            0x08, 0x05, 0x10, 0xE9, 0x07, //   handle 5, RPC_R_FLUSHUNTIL (1001)
            0xAA, 0x06, 0x02, //   renderer_flushuntil_rpc (101), 2 bytes
            0x10, 0x00, //     video_count: 0
        ],
    );
    assert_eq!(
        replies[1],
        [
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x05, // source 7, CAST_RPC, rpc of 5 bytes
            0x08, 0x05, 0x10, 0xCD, 0x08, //   handle 5, RPC_R_FLUSHUNTIL_CALLBACK (1101)
        ]
    );

    process(
        &mut client,
        &[
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x10, // source 7, CAST_RPC, rpc of 16 bytes
            0x08, 0x05, 0x10, 0xEA, 0x07, //   handle 5, RPC_R_STARTPLAYINGFROM (1002)
            0x20, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, //   integer64_value: -1
        ],
    );
    process(
        &mut client,
        &[
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x0E, // source 7, CAST_RPC, rpc of 14 bytes
            0x08, 0x05, 0x10, 0xEC, 0x07, //   handle 5, RPC_R_SETVOLUME (1004)
            0x29, 0, 0, 0, 0, 0, 0, 0xE0, 0x3F, //   double_value: 0.5
        ],
    );

    assert_eq!(
        take(&events),
        [
            Event::Flush(RENDERER),
            Event::StartPlayingFrom(RENDERER, None),
            Event::SetVolume(RENDERER, 0.5),
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (RPC_R_SETPLAYBACKRATE carries `double_value`, RPC_R_SETLOOP `boolean_value`)
#[test]
fn playback_rate_and_loop_reach_the_handler() {
    let (mut client, events) = client_with_video_renderer();

    let rate = process(
        &mut client,
        &[
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x0E, // source 7, CAST_RPC, rpc of 14 bytes
            0x08, 0x05, 0x10, 0xEB, 0x07, //   handle 5, RPC_R_SETPLAYBACKRATE (1003)
            0x29, 0, 0, 0, 0, 0, 0, 0xF0, 0x3F, //   double_value: 1.0
        ],
    );
    let looping = process(
        &mut client,
        &[
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x07, // source 7, CAST_RPC, rpc of 7 bytes
            0x08, 0x05, 0x10, 0xEE, 0x07, //   handle 5, RPC_R_SETLOOP (1006)
            0x30, 0x01, //   boolean_value: true
        ],
    );

    assert!(rate.is_empty());
    assert!(looping.is_empty());
    assert_eq!(
        take(&events),
        [Event::SetPlaybackRate(RENDERER, 1.0), Event::SetLoop(RENDERER, true)]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Renderers and streams (the client ignores RPC_ACQUIRE_CDM)
#[test]
fn acquire_cdm_is_not_answered() {
    let (mut client, events) = started_client();
    process(&mut client, &SOURCE_INIT);
    take(&events);

    let replies = process(
        &mut client,
        &[
            0x08, 0x07, // id: source 7
            0x10, 0x01, // type: CAST_RPC
            0x1A, 0x06, // rpc, 6 bytes
            0x08, 0x00, //   handle: 0
            0x10, 0x03, //   proc: RPC_ACQUIRE_CDM
            0x18, 0x01, //   integer_value: CDM handle 1
        ],
    );

    assert!(replies.is_empty());
    assert!(take(&events).is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback
#[test]
fn error_sends_sink_error_then_rpc_error() {
    let (mut client, _events) = client_with_video_renderer();

    let replies = dvc_payloads(
        &client
            .send(vec![ClientRequest::Error {
                renderer: RENDERER,
                status: 3,
            }])
            .unwrap(),
    );

    assert_eq!(
        replies,
        [
            vec![0x0A],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x02, // type: MSRDC_RPC
                0x22, 0x04, // control, 4 bytes
                0x08, 0x06, //   type: ON_SINK_ERROR
                0x10, 0x03, //   status: 3
            ],
            vec![0x0B],
            vec![
                0x08, 0x07, // id: source 7
                0x10, 0x01, // type: CAST_RPC
                0x1A, 0x05, // rpc, 5 bytes
                0x08, 0x05, //   handle: renderer 5
                0x10, 0xD3, 0x0F, //   proc: RPC_RC_ONERROR (2003)
            ],
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback (each notification is a CAST_RPC message with the source id, addressed to the renderer handle, with the procedure and argument field of §Media remoting; statistics go in an ON_SINK_EXTENDED_STATS control message with the source id)
#[rstest::rstest]
#[case::buffering_state(
    ClientRequest::BufferingState { renderer: RENDERER, state: ironrdp_mmr::remoting::BufferingState::HAVE_ENOUGH },
    vec![
        0x08, 0x07, 0x10, 0x01, 0x1A, 0x0A, // source 7, CAST_RPC, rpc of 10 bytes
        0x08, 0x05, 0x10, 0xD1, 0x0F, //   handle 5, RPC_RC_ONBUFFERINGSTATECHANGE (2001)
        0xDA, 0x0C, 0x02, //   rendererclient_onbufferingstatechange_rpc (203), 2 bytes
        0x08, 0x01, //     state: BUFFERING_HAVE_ENOUGH
    ],
)]
#[case::ended(
    ClientRequest::Ended { renderer: RENDERER },
    vec![
        0x08, 0x07, 0x10, 0x01, 0x1A, 0x05, // source 7, CAST_RPC, rpc of 5 bytes
        0x08, 0x05, 0x10, 0xD2, 0x0F, //   handle 5, RPC_RC_ONENDED (2002)
    ],
)]
#[case::natural_size(
    ClientRequest::NaturalSize {
        renderer: RENDERER,
        size: ironrdp_mmr::remoting::Size { width: Some(640), height: Some(480) },
    },
    vec![
        0x08, 0x07, 0x10, 0x01, 0x1A, 0x0E, // source 7, CAST_RPC, rpc of 14 bytes
        0x08, 0x05, 0x10, 0xD4, 0x0F, //   handle 5, RPC_RC_ONVIDEONATURALSIZECHANGE (2004)
        0xCA, 0x0C, 0x06, //   rendererclient_onvideonatualsizechange_rpc (201), 6 bytes
        0x08, 0x80, 0x05, 0x10, 0xE0, 0x03, //     width: 640, height: 480
    ],
)]
#[case::seeked(
    ClientRequest::Seeked { renderer: RENDERER },
    vec![
        0x08, 0x07, 0x10, 0x01, 0x1A, 0x05, // source 7, CAST_RPC, rpc of 5 bytes
        0x08, 0x05, 0x10, 0xDB, 0x0F, //   handle 5, RPC_RC_ONSEEKED (2011)
    ],
)]
#[case::statistics(
    ClientRequest::Statistics {
        renderer: RENDERER,
        statistics: ironrdp_mmr::msg::ExtendedPipelineStatistics {
            frames_rendered: Some(10),
            frames_dropped: Some(1),
            ..ironrdp_mmr::msg::ExtendedPipelineStatistics::default()
        },
    },
    vec![
        0x08, 0x07, 0x10, 0x02, 0x22, 0x08, // source 7, MSRDC_RPC, control of 8 bytes
        0x08, 0x07, //   type: ON_SINK_EXTENDED_STATS
        0x3A, 0x04, //   statistics (7), 4 bytes
        0x08, 0x0A, 0x10, 0x01, //     frames_rendered: 10, frames_dropped: 1
    ],
)]
fn renderer_notifications_are_encoded_as_windows_app_sends_them(
    #[case] request: ClientRequest,
    #[case] message: Vec<u8>,
) {
    let (mut client, _events) = client_with_video_renderer();

    let replies = dvc_payloads(&client.send(vec![request]).unwrap());

    assert_eq!(replies, [vec![u8::try_from(message.len()).unwrap()], message]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §WebRTC redirection (an MsRdcMmrWebRtcControl in an MSRDC_WEBRTC_RPC message whose id names the object, the method in the field of its object kind)
#[test]
fn webrtc_answers_are_encoded_for_their_object() {
    let (mut client, _events) = started_client();
    let control = WebRtcControl {
        object_type: Some(ironrdp_mmr::webrtc::WebRtcObjectType(2)),
        field_2: Some(9),
        status: Some(-1),
        method: Some(ironrdp_mmr::webrtc::WebRtcMethod::PeerConnection(5)),
        payload: None,
        field_26: None,
    };

    let replies = dvc_payloads(
        &client
            .send(vec![ClientRequest::WebRtc { object_id: 4, control }])
            .unwrap(),
    );

    assert_eq!(
        replies,
        [
            vec![0x17],
            vec![
                0x08, 0x04, // id: object 4
                0x10, 0x04, // type: MSRDC_WEBRTC_RPC
                0x3A, 0x11, // webrtc, 17 bytes
                0x08, 0x02, //   object_type: RTCPEERCONNECTION
                0x10, 0x09, //   field_2: 9
                0x18, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, //   status: -1
                0x30, 0x05, //   peer connection method: CREATE_OFFER_CB
            ],
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Playback
#[test]
fn time_update_sets_both_times() {
    let (mut client, _events) = client_with_video_renderer();

    let replies = dvc_payloads(
        &client
            .send(vec![ClientRequest::TimeUpdate {
                renderer: RENDERER,
                time_usec: 2,
            }])
            .unwrap(),
    );

    assert_eq!(
        replies[1],
        [
            0x08, 0x07, 0x10, 0x01, 0x1A, 0x0C, // source 7, CAST_RPC, rpc of 12 bytes
            0x08, 0x05, 0x10, 0xD0, 0x0F, //   handle 5, RPC_RC_ONTIMEUPDATE (2000)
            0xC2, 0x0C, 0x04, //   rendererclient_ontimeupdate_rpc (200), 4 bytes
            0x08, 0x02, 0x10, 0x02, //     time_usec: 2, max_time_usec: 2
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Tracing (SINK_STOP_FULL_TRACING is answered with SINK_STOP_FULL_TRACING_RESULT messages, the last with `last` set)
// oracle: mutant an answer that is not a single chunk with an empty log, which IronRDP sends because it keeps no trace log
#[test]
fn stop_tracing_is_answered_with_a_final_empty_chunk() {
    let (mut client, _events) = started_client();

    let replies = process(
        &mut client,
        &[
            0x10, 0x02, // type: MSRDC_RPC
            0x22, 0x02, 0x08, 0x0A, // control: SINK_STOP_FULL_TRACING
        ],
    );

    assert_eq!(
        replies,
        [
            vec![0x0C],
            vec![
                0x10, 0x02, // type: MSRDC_RPC
                0x22, 0x08, // control, 8 bytes
                0x08, 0x0B, //   type: SINK_STOP_FULL_TRACING_RESULT
                0x5A, 0x04, //   tracing, 4 bytes
                0x0A, 0x00, //     log: empty
                0x10, 0x01, //     last: true
            ],
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Overlay
#[test]
fn configure_layer_group_reaches_the_handler() {
    let (mut client, events) = started_client();

    process(
        &mut client,
        &[
            0x08, 0x07, // id: source 7
            0x10, 0x02, // type: MSRDC_RPC
            0x22, 0x12, // control, 18 bytes
            0x08, 0x04, //   type: CONFIGURE_LAYER_GROUP
            0x2A, 0x0C, //   layer_group, 12 bytes
            0x0A, 0x0A, 0x08, 0x0A, 0x10, 0x14, 0x18, 0x80, 0x05, 0x20, 0xE0, 0x03, //     rect 10, 20, 640x480
            0x30, 0x03, //   target: mapping id 3
        ],
    );

    assert_eq!(
        take(&events),
        [Event::LayerGroup(
            Some(SOURCE),
            Some(3),
            LayerGroupParameters {
                rect: Some(Rect {
                    x: Some(10),
                    y: Some(20),
                    width: Some(640),
                    height: Some(480),
                }),
                ..LayerGroupParameters::default()
            }
        )]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Overlay and §MsRdcMmrControl (SET_RENDERER_MAPPING: renderer id in field 6, of which the client keeps the low 32 bits, and mapping id in field 3; DESTROY_LAYER_GROUP: mapping id in field 6)
#[test]
fn renderer_mapping_and_layer_group_removal_reach_the_handler() {
    let (mut client, events) = started_client();

    process(
        &mut client,
        &[
            0x08, 0x07, // id: source 7
            0x10, 0x02, // type: MSRDC_RPC
            0x22, 0x0A, // control, 10 bytes
            0x08, 0x03, //   type: SET_RENDERER_MAPPING
            0x18, 0x03, //   value: mapping id 3
            0x30, 0x85, 0x80, 0x80, 0x80, 0x10, //   target: renderer id 0x1_0000_0005
        ],
    );
    process(
        &mut client,
        &[
            0x08, 0x07, // id: source 7
            0x10, 0x02, // type: MSRDC_RPC
            0x22, 0x04, // control, 4 bytes
            0x08, 0x05, //   type: DESTROY_LAYER_GROUP
            0x30, 0x03, //   target: mapping id 3
        ],
    );

    assert_eq!(
        take(&events),
        [
            Event::RendererMapping(Some(SOURCE), 5, Some(3)),
            Event::DestroyLayerGroup(Some(3))
        ]
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §WebRTC redirection
#[test]
fn webrtc_messages_reach_the_handler() {
    let (mut client, events) = started_client();

    process(
        &mut client,
        &[
            0x08, 0x04, // id: object 4
            0x10, 0x04, // type: MSRDC_WEBRTC_RPC
            0x3A, 0x04, // webrtc, 4 bytes
            0x08, 0x02, 0x30, 0x04, //   RTCPEERCONNECTION, CREATE_OFFER
        ],
    );

    let events = take(&events);
    let [Event::WebRtc(Some(4), control)] = events.as_slice() else {
        panic!("expected one WebRTC message, got {events:?}");
    };
    assert_eq!(
        control.method,
        Some(ironrdp_mmr::webrtc::WebRtcMethod::PeerConnection(4))
    );
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-mmr/PROTOCOL.md §Framing
#[test]
fn messages_split_and_batched_across_channel_writes_are_all_handled() {
    let (mut client, events) = started_client();
    let mut stream = framed(&SOURCE_INIT);
    stream.extend(framed(&ACQUIRE_RENDERER));

    let first = client.process(CHANNEL_ID, &stream[..5]).unwrap();
    let second = client.process(CHANNEL_ID, &stream[5..]).unwrap();

    assert!(first.is_empty());
    assert_eq!(
        encoded(&second).len(),
        2,
        "the ACQUIRE_RENDERER_DONE prefix and message"
    );
    assert_eq!(
        take(&events),
        [Event::SourceCreated(SOURCE), Event::RendererCreated(RENDERER)]
    );
}

// oracle: mutant processing continues after a framing error
#[test]
fn framing_error_stops_processing_until_restart() {
    let (mut client, events) = started_client();

    assert!(client.process(CHANNEL_ID, &[0x00]).unwrap().is_empty());
    assert!(client.process(CHANNEL_ID, &framed(&SINK_INIT)).unwrap().is_empty());
    assert!(take(&events).is_empty());

    client.close(CHANNEL_ID);
    client.start(CHANNEL_ID).unwrap();
    assert_eq!(process(&mut client, &SINK_INIT).len(), 2);
}

// oracle: mutant an RPC for an unknown renderer creates the renderer
#[test]
fn rpc_for_an_unknown_renderer_is_ignored() {
    let (mut client, events) = started_client();

    assert!(process(&mut client, &R_INITIALIZE_VIDEO_ONLY).is_empty());
    assert!(process(&mut client, &[0x0A, 0x05]).is_empty());
    assert!(take(&events).is_empty());
}

// oracle: mutant close does not notify the handler
#[test]
fn close_forgets_renderers() {
    let (mut client, events) = client_with_video_renderer();

    client.close(CHANNEL_ID);
    assert_eq!(take(&events), [Event::Closed]);
    assert!(
        client
            .send(vec![ClientRequest::Ended { renderer: RENDERER }])
            .unwrap()
            .is_empty()
    );

    client.start(CHANNEL_ID).unwrap();
    let replies = client
        .send(vec![ClientRequest::ReadUntil {
            renderer: RENDERER,
            stream: StreamKind::Video,
            count: 1,
        }])
        .unwrap();
    assert!(replies.is_empty(), "the renderer is gone after the channel reopens");
}

/// A `SOURCE_INIT` for `source`.
fn source_init(source: u8) -> [u8; 8] {
    [
        0x08, source, // id
        0x10, 0x02, // type: MSRDC_RPC
        0x22, 0x02, // control, 2 bytes
        0x08, 0x02, //   type: SOURCE_INIT
    ]
}

/// An `RPC_ACQUIRE_RENDERER` for renderer `handle` of `source`.
fn acquire_renderer(source: u8, handle: u8) -> [u8; 12] {
    [
        0x08, source, // id
        0x10, 0x01, // type: CAST_RPC
        0x1A, 0x06, // rpc, 6 bytes
        0x08, 0x00, //   handle: 0
        0x10, 0x01, //   proc: RPC_ACQUIRE_RENDERER
        0x18, handle, //   integer_value: renderer handle
    ]
}

/// Whether the processor still knows renderer `handle` of `source`: it asks for the stream of an `RPC_R_INITIALIZE`
/// only then.
fn knows_renderer(client: &mut MmrClient, source: u8, handle: u8) -> bool {
    let initialize = [
        0x08, source, 0x10, 0x01, 0x1A, 0x0A, // source, CAST_RPC, rpc of 10 bytes
        0x08, handle, 0x10, 0xE8, 0x07, //   handle, RPC_R_INITIALIZE (1000)
        0xA2, 0x06, 0x02, //   renderer_initialize_rpc (100), 2 bytes
        0x18, 0x09, //     video_demuxer_handle: 9
    ];
    !process(client, &initialize).is_empty()
}

fn released(events: &Arc<Mutex<Vec<Event>>>) -> Vec<RendererId> {
    take(events)
        .into_iter()
        .filter_map(|event| match event {
            Event::RendererReleased(renderer) => Some(renderer),
            _ => None,
        })
        .collect()
}

// oracle: mutant a source past MAX_SOURCES kept without releasing one, or releasing a source other than the one created longest ago, or releasing its renderers without telling the handler
#[test]
fn a_source_past_the_limit_releases_the_one_created_longest_ago() {
    let (mut client, events) = started_client();
    let sources = u8::try_from(MAX_SOURCES).unwrap();
    // Ids in decreasing order, so that the oldest source is not the one with the lowest id.
    for source in (2..=sources + 1).rev() {
        process(&mut client, &source_init(source));
        process(&mut client, &acquire_renderer(source, 5));
    }
    // A source the processor already has is not a new one.
    process(&mut client, &source_init(2));
    assert_eq!(released(&events), []);

    process(&mut client, &source_init(1));
    process(&mut client, &acquire_renderer(1, 5));

    assert_eq!(
        released(&events),
        [RendererId {
            source_id: u32::from(sources + 1),
            handle: 5
        }]
    );
    assert!(!knows_renderer(&mut client, sources + 1, 5));
    assert!(knows_renderer(&mut client, sources, 5));
    assert!(knows_renderer(&mut client, 1, 5));
}

// oracle: mutant a renderer past MAX_RENDERERS_PER_SOURCE kept without releasing one, or releasing a renderer other than the source's one created longest ago
#[test]
fn a_renderer_past_the_limit_releases_the_one_of_its_source_created_longest_ago() {
    let (mut client, events) = started_client();
    process(&mut client, &SOURCE_INIT);
    let renderers = u8::try_from(MAX_RENDERERS_PER_SOURCE).unwrap();
    // Handles in decreasing order, so that the oldest renderer is not the one with the lowest handle.
    for handle in (2..=renderers + 1).rev() {
        process(&mut client, &acquire_renderer(7, handle));
    }
    // Acquiring a renderer the source already has replaces it and releases nothing.
    process(&mut client, &acquire_renderer(7, 2));
    assert_eq!(released(&events), []);

    process(&mut client, &acquire_renderer(7, 1));

    assert_eq!(
        released(&events),
        [RendererId {
            source_id: 7,
            handle: i32::from(renderers + 1)
        }]
    );
    assert!(!knows_renderer(&mut client, 7, renderers + 1));
    assert!(knows_renderer(&mut client, 7, 1));
    assert!(knows_renderer(&mut client, 7, 2));
}
