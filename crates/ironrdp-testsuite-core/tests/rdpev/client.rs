use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpev::pdu::{
    AudioSupport, ClientEventId, GeometryInfo, Guid, NormalizedRect, PlatformCapability, PlatformCookie,
    SampleExtensions, ServerDataMessage, ServerPdu, TsAmMediaType, TsMmDataSample, TsRect, WindowFlags,
};
use ironrdp_rdpev::{
    AllocatorProperties, CHANNEL_NAME, ChannelMessages, ClientCapabilities, MediaHandler, PendingMessages, TsmfClient,
    TsmfSession,
};
use rstest::rstest;

use super::{bytes, dvc_payloads, guid};

const CONTROL_CHANNEL: u32 = 1;
const STREAM_CHANNEL: u32 = 2;
const STREAM: u32 = 1;

fn presentation() -> Guid {
    guid("9ef9484e 467b8e4a b77ae40f b59ecc63")
}

#[derive(Debug, Clone, PartialEq)]
enum Event {
    FormatQuery(PlatformCookie),
    NewPresentation(Guid, PlatformCookie),
    AddStream(Guid, u32),
    SetTopology(Guid),
    RemoveStream(Guid, u32),
    Shutdown(Guid),
    Started(Guid, u64, bool),
    Paused(Guid),
    Restarted(Guid),
    Stopped(Guid),
    RateChanged(Guid, f32),
    Allocator(Guid, u32, AllocatorProperties),
    Preroll(Guid, u32),
    Sample(Guid, u32, TsMmDataSample),
    Flush(Guid, u32),
    EndOfStream(Guid, u32),
    VideoWindow(Guid, u64, u64),
    Geometry(Guid, GeometryInfo, Vec<TsRect>),
    SourceRect(Guid, NormalizedRect),
    StreamVolume(Guid, u32, bool),
    ChannelVolume(Guid, u32, u32),
}

struct RecordingHandler {
    events: Arc<Mutex<Vec<Event>>>,
    supported: Vec<PlatformCookie>,
    setup_succeeds: bool,
    add_stream_succeeds: bool,
}

impl RecordingHandler {
    fn record(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

impl MediaHandler for RecordingHandler {
    fn is_format_supported(&mut self, platform: PlatformCookie, _media_type: &TsAmMediaType) -> bool {
        self.record(Event::FormatQuery(platform));
        self.supported.contains(&platform)
    }

    fn new_presentation(&mut self, presentation_id: Guid, platform_cookie: PlatformCookie) -> bool {
        self.record(Event::NewPresentation(presentation_id, platform_cookie));
        self.setup_succeeds
    }

    fn add_stream(&mut self, presentation_id: Guid, stream_id: u32, _media_type: &TsAmMediaType) -> bool {
        self.record(Event::AddStream(presentation_id, stream_id));
        self.add_stream_succeeds
    }

    fn set_topology(&mut self, presentation_id: Guid) -> bool {
        self.record(Event::SetTopology(presentation_id));
        true
    }

    fn remove_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        self.record(Event::RemoveStream(presentation_id, stream_id));
    }

    fn shutdown_presentation(&mut self, presentation_id: Guid) {
        self.record(Event::Shutdown(presentation_id));
    }

    fn playback_started(&mut self, presentation_id: Guid, playback_start_offset: u64, is_seek: bool) {
        self.record(Event::Started(presentation_id, playback_start_offset, is_seek));
    }

    fn playback_paused(&mut self, presentation_id: Guid) {
        self.record(Event::Paused(presentation_id));
    }

    fn playback_restarted(&mut self, presentation_id: Guid) {
        self.record(Event::Restarted(presentation_id));
    }

    fn playback_stopped(&mut self, presentation_id: Guid) {
        self.record(Event::Stopped(presentation_id));
    }

    fn playback_rate_changed(&mut self, presentation_id: Guid, rate: f32) {
        self.record(Event::RateChanged(presentation_id, rate));
    }

    fn set_allocator(&mut self, presentation_id: Guid, stream_id: u32, properties: AllocatorProperties) {
        self.record(Event::Allocator(presentation_id, stream_id, properties));
    }

    fn notify_preroll(&mut self, presentation_id: Guid, stream_id: u32) {
        self.record(Event::Preroll(presentation_id, stream_id));
    }

    fn sample(&mut self, presentation_id: Guid, stream_id: u32, sample: TsMmDataSample) {
        self.record(Event::Sample(presentation_id, stream_id, sample));
    }

    fn flush(&mut self, presentation_id: Guid, stream_id: u32) {
        self.record(Event::Flush(presentation_id, stream_id));
    }

    fn end_of_stream(&mut self, presentation_id: Guid, stream_id: u32) {
        self.record(Event::EndOfStream(presentation_id, stream_id));
    }

    fn set_video_window(&mut self, presentation_id: Guid, video_window_id: u64, hwnd_parent: u64) {
        self.record(Event::VideoWindow(presentation_id, video_window_id, hwnd_parent));
    }

    fn update_geometry(&mut self, presentation_id: Guid, geometry: &GeometryInfo, visible_rects: &[TsRect]) {
        self.record(Event::Geometry(presentation_id, *geometry, visible_rects.to_vec()));
    }

    fn set_source_video_rect(&mut self, presentation_id: Guid, rect: NormalizedRect) {
        self.record(Event::SourceRect(presentation_id, rect));
    }

    fn stream_volume(&mut self, presentation_id: Guid, volume: u32, muted: bool) {
        self.record(Event::StreamVolume(presentation_id, volume, muted));
    }

    fn channel_volume(&mut self, presentation_id: Guid, channel_volume: u32, changed_channel: u32) {
        self.record(Event::ChannelVolume(presentation_id, channel_volume, changed_channel));
    }
}

struct Harness {
    session: TsmfSession,
    events: Arc<Mutex<Vec<Event>>>,
    control: TsmfClient,
    stream: TsmfClient,
}

impl Harness {
    fn with(capabilities: ClientCapabilities, supported: Vec<PlatformCookie>, setup: bool, add_stream: bool) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let handler = RecordingHandler {
            events: Arc::clone(&events),
            supported,
            setup_succeeds: setup,
            add_stream_succeeds: add_stream,
        };
        let session = TsmfSession::new(Box::new(handler), capabilities);
        let mut control = TsmfClient::new(session.clone());
        let mut stream = TsmfClient::new(session.clone());
        assert!(
            control
                .start(CONTROL_CHANNEL)
                .expect("start control channel")
                .is_empty()
        );
        assert!(stream.start(STREAM_CHANNEL).expect("start stream channel").is_empty());
        Self {
            session,
            events,
            control,
            stream,
        }
    }

    fn new() -> Self {
        Self::with(
            ClientCapabilities::new(
                PlatformCapability::MF | PlatformCapability::DSHOW,
                AudioSupport::SUPPORTED,
            ),
            vec![PlatformCookie::MF],
            true,
            true,
        )
    }

    /// Binds both channels and opens the presentation with one stream, as the server does before playback.
    fn set_up(mut self) -> Self {
        let presentation_id = presentation();
        assert!(
            self.send_control(
                0,
                ServerDataMessage::SetChannelParams {
                    presentation_id,
                    stream_id: 0,
                }
            )
            .is_empty()
        );
        assert!(
            self.send_control(
                0,
                ServerDataMessage::NewPresentation {
                    presentation_id,
                    platform_cookie: PlatformCookie::MF,
                }
            )
            .is_empty()
        );
        assert!(
            self.send_stream(ServerDataMessage::SetChannelParams {
                presentation_id,
                stream_id: STREAM,
            })
            .is_empty()
        );
        assert!(
            self.send_control(
                0,
                ServerDataMessage::AddStream {
                    presentation_id,
                    stream_id: STREAM,
                    media_type: media_type(),
                }
            )
            .is_empty()
        );
        self
    }

    fn send_control(&mut self, message_id: u32, message: ServerDataMessage) -> Vec<Vec<u8>> {
        self.send_raw(&encode_vec(&ServerPdu::ServerData { message_id, message }).expect("encode request"))
    }

    fn send_raw(&mut self, wire: &[u8]) -> Vec<Vec<u8>> {
        let replies = self.control.process(CONTROL_CHANNEL, wire).expect("process request");
        replies
            .iter()
            .map(|reply| encode_vec(reply.as_ref()).expect("encode reply"))
            .collect()
    }

    fn send_stream(&mut self, message: ServerDataMessage) -> Vec<Vec<u8>> {
        let wire = encode_vec(&ServerPdu::ServerData { message_id: 0, message }).expect("encode request");
        let replies = self.stream.process(STREAM_CHANNEL, &wire).expect("process request");
        replies
            .iter()
            .map(|reply| encode_vec(reply.as_ref()).expect("encode reply"))
            .collect()
    }

    fn take_events(&self) -> Vec<Event> {
        core::mem::take(&mut *self.events.lock().unwrap())
    }
}

fn media_type() -> TsAmMediaType {
    TsAmMediaType {
        major_type: guid("61756473 00001000 800000aa 00389b71"),
        sub_type: guid("62010000 00001000 800000aa 00389b71"),
        fixed_size_samples: 0,
        temporal_compression: 1,
        sample_size: 0,
        format_type: guid("819f5805 56c3ce11 bf0100aa 0055595a"),
        format: Vec::new(),
    }
}

fn sample() -> TsMmDataSample {
    TsMmDataSample {
        start_time: 0x37,
        end_time: 0x38,
        throttle_duration: 0x5_1615,
        sample_flags: 0,
        sample_extensions: SampleExtensions::CLEANPOINT,
        data: vec![0x00, 0x00, 0x01, 0xb3],
    }
}

// oracle: spec MS-RDPEV §2.1
#[test]
fn channel_name_is_tsmf() {
    let harness = Harness::new();

    assert_eq!(CHANNEL_NAME, "TSMF");
    assert_eq!(harness.control.channel_name(), "TSMF");
}

// oracle: spec MS-RDPEV §4.3 hex dumps
#[test]
fn interface_manipulation_capabilities_are_exchanged() {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes("02000000 00000000 00010000 01000000"));

    assert_eq!(replies, [bytes("02000000 00000000 01000000 00000000")]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Interface manipulation
#[test]
fn interface_queries_are_declined_and_releases_are_silent() {
    let mut harness = Harness::new();

    let query = harness.send_raw(&bytes("00000040 07000000 02000000 4a2afd28 c7efa044 bbcaf317 89969fd2"));
    let release = harness.send_raw(&bytes("00000040 08000000 01000000"));

    assert_eq!(query, [bytes("00000080 07000000")]);
    assert!(release.is_empty());
}

// oracle: spec MS-RDPEV §3.1.5.1, whose shared header rules are MS-RDPEXPS §3.1.5.1: an unknown function is answered with the header alone
#[test]
fn unknown_functions_get_a_failure_response() {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes("00000040 03000000 17010000"));

    assert_eq!(replies, [bytes("00000080 03000000")]);
}

// oracle: spec MS-RDPEV §3.1.5, which ignores malformed packets
#[test]
fn malformed_messages_are_ignored() {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes("00000040 00000000 0301"));

    assert!(replies.is_empty());
    assert!(harness.take_events().is_empty());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Client capabilities, answering the MS-RDPEV §4.1.1 request
#[test]
fn capabilities_exchange_sends_the_client_capabilities_in_windows_app_order() {
    let mut capabilities = ClientCapabilities::new(
        PlatformCapability::MF | PlatformCapability::DSHOW,
        AudioSupport::NO_DEVICE,
    );
    capabilities.one_way_latency_ms = 25;
    let mut harness = Harness::with(capabilities, Vec::new(), true, true);

    let replies = harness.send_raw(&bytes(
        "00000040 00000000 00010000 02000000 01000000 04000000 01000000 02000000 04000000 01000000",
    ));

    assert_eq!(
        replies,
        [bytes(
            "00000080 00000000 04000000
             01000000 04000000 03000000
             02000000 04000000 03000000
             03000000 04000000 02000000
             04000000 04000000 19000000
             00000000"
        )]
    );
    assert_eq!(harness.session.server_capabilities().len(), 2);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Server capabilities
#[rstest]
#[case::no_capability("00000000")]
#[case::short_version("01000000 01000000 02000000 0300")]
#[case::long_platform("01000000 02000000 08000000 01000000 00000000")]
fn malformed_server_capabilities_are_rejected(#[case] body: &str) {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes(&format!("00000040 04000000 00010000 {body}")));

    assert_eq!(replies, [bytes("00000080 04000000 00000000 57000780")]);
    assert!(harness.session.server_capabilities().is_empty());
}

// oracle: spec MS-RDPEV §3.3.5.3.1.2, which ignores capabilities the client does not recognize
#[test]
fn unknown_server_capabilities_of_any_size_are_accepted() {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes("00000040 00000000 00010000 01000000 09000000 02000000 ffff"));

    assert_eq!(replies.len(), 1);
    assert!(replies[0].ends_with(&[0, 0, 0, 0]), "Result is S_OK");
    assert_eq!(harness.session.server_capabilities().len(), 1);
}

// oracle: spec MS-RDPEV §4.1.2 hex dumps
#[test]
fn format_check_matches_specification_example() {
    let mut harness = Harness::new();

    let replies = harness.send_raw(&bytes(
        "00000040 00000000 08010000 01000000 01000000 64000000
         61756473 00001000 800000aa 00389b71 62010000 00001000 800000aa 00389b71 00000000 01000000 00000000
         819f5805 56c3ce11 bf0100aa 0055595a 24000000
         62010200 00770100 c05d0000 00101800 12001800 03000000 00000000 00000000 e0000000",
    ));

    assert_eq!(replies, [bytes("00000080 00000000 01000000 01000000 00000000")]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Format support
#[rstest]
#[case::dshow_first_then_mf(
    PlatformCookie::DSHOW, 0, PlatformCapability::MF | PlatformCapability::DSHOW, vec![PlatformCookie::MF],
    vec![PlatformCookie::DSHOW, PlatformCookie::MF], PlatformCookie::MF,
)]
#[case::no_rollover(
    PlatformCookie::MF, 1, PlatformCapability::MF | PlatformCapability::DSHOW, vec![PlatformCookie::DSHOW],
    vec![PlatformCookie::MF], PlatformCookie::UNDEFINED,
)]
#[case::undefined_prefers_mf(
    PlatformCookie::UNDEFINED, 0, PlatformCapability::MF | PlatformCapability::DSHOW, vec![],
    vec![PlatformCookie::MF, PlatformCookie::DSHOW], PlatformCookie::UNDEFINED,
)]
#[case::unadvertised_platform_skipped(
    PlatformCookie::DSHOW, 0, PlatformCapability::MF, vec![PlatformCookie::MF, PlatformCookie::DSHOW],
    vec![PlatformCookie::MF], PlatformCookie::MF,
)]
fn format_check_tries_platforms_in_windows_app_order(
    #[case] preferred: PlatformCookie,
    #[case] no_rollover_flags: u32,
    #[case] advertised: PlatformCapability,
    #[case] supported: Vec<PlatformCookie>,
    #[case] queries: Vec<PlatformCookie>,
    #[case] answer: PlatformCookie,
) {
    let mut harness = Harness::with(
        ClientCapabilities::new(advertised, AudioSupport::SUPPORTED),
        supported,
        true,
        true,
    );

    let replies = harness.send_control(
        6,
        ServerDataMessage::CheckFormatSupportRequest {
            platform_cookie: preferred,
            no_rollover_flags,
            media_type: media_type(),
        },
    );

    let format_supported = u32::from(answer != PlatformCookie::UNDEFINED);
    let mut expected = bytes("00000080 06000000");
    expected.extend_from_slice(&format_supported.to_le_bytes());
    expected.extend_from_slice(&answer.0.to_le_bytes());
    expected.extend_from_slice(&[0, 0, 0, 0]);
    assert_eq!(replies, [expected]);
    assert_eq!(
        harness.take_events(),
        queries.into_iter().map(Event::FormatQuery).collect::<Vec<_>>()
    );
}

// oracle: spec MS-RDPEV §3.3.5.3.2.5 and §3.3.5.3.2.6
#[test]
fn topology_is_ready_once_the_presentation_is_set_up() {
    let mut harness = Harness::new().set_up();

    let replies = harness.send_control(
        9,
        ServerDataMessage::SetTopologyRequest {
            presentation_id: presentation(),
        },
    );

    assert_eq!(replies, [bytes("00000080 09000000 01000000 00000000")]);
    assert_eq!(
        harness.take_events(),
        [
            Event::NewPresentation(presentation(), PlatformCookie::MF),
            Event::AddStream(presentation(), STREAM),
            Event::SetTopology(presentation()),
        ]
    );
}

// oracle: spec MS-RDPEV §3.3.5.3.2.1 and §3.3.5.3.2.4, which store setup errors for the Set Topology Response
#[rstest]
#[case::player_setup_fails(false, true)]
#[case::add_stream_fails(true, false)]
fn setup_failures_make_the_topology_not_ready(#[case] setup: bool, #[case] add_stream: bool) {
    let capabilities = ClientCapabilities::new(PlatformCapability::MF, AudioSupport::SUPPORTED);
    let mut harness = Harness::with(capabilities, Vec::new(), setup, add_stream).set_up();

    let replies = harness.send_control(
        9,
        ServerDataMessage::SetTopologyRequest {
            presentation_id: presentation(),
        },
    );

    assert_eq!(replies, [bytes("00000080 09000000 00000000 00000000")]);
}

// oracle: mutant a set topology request for a presentation never opened answered with success
#[test]
fn topology_of_an_unknown_presentation_fails() {
    let mut harness = Harness::new();

    let replies = harness.send_control(
        9,
        ServerDataMessage::SetTopologyRequest {
            presentation_id: presentation(),
        },
    );

    assert_eq!(replies, [bytes("00000080 09000000 00000000 05400080")]);
}

// oracle: spec MS-RDPEV §3.3.5.3.2.8 and the §4.1.2 Shut Down Presentation Response dump
#[test]
fn shutdown_answers_and_ignores_later_messages() {
    let mut harness = Harness::new().set_up();
    harness.take_events();

    let replies = harness.send_control(
        0,
        ServerDataMessage::ShutdownPresentationRequest {
            presentation_id: presentation(),
        },
    );
    harness.send_stream(ServerDataMessage::OnSample {
        presentation_id: presentation(),
        stream_id: STREAM,
        sample: sample(),
    });

    assert_eq!(replies, [bytes("00000080 00000000 00000000")]);
    assert_eq!(harness.take_events(), [Event::Shutdown(presentation())]);
}

// oracle: mutant a second new presentation with an open ID, or a sample for a stream never added, reaching the handler
#[test]
fn duplicate_presentations_and_unknown_streams_are_ignored() {
    let mut harness = Harness::new().set_up();
    harness.take_events();

    harness.send_control(
        0,
        ServerDataMessage::NewPresentation {
            presentation_id: presentation(),
            platform_cookie: PlatformCookie::DSHOW,
        },
    );
    harness.send_stream(ServerDataMessage::OnSample {
        presentation_id: presentation(),
        stream_id: 2,
        sample: sample(),
    });
    harness.send_control(
        0,
        ServerDataMessage::OnPlaybackPaused {
            presentation_id: guid("4a2afd28 c7efa044 bbcaf317 89969fd2"),
        },
    );

    assert!(harness.take_events().is_empty());
}

const GEOMETRY: GeometryInfo = GeometryInfo {
    video_window_id: 0x3_00fe,
    video_window_state: WindowFlags::VISRGN,
    width: 0x140,
    height: 0xf0,
    left: 0x15f,
    top: 0x120,
    reserved: 0,
    client_left: 0x15f,
    client_top: 0x120,
    padding: Some(0),
};

const VISIBLE_RECT: TsRect = TsRect {
    top: 0,
    left: 0,
    bottom: 0x84,
    right: 0x140,
};

/// The channel a server message arrives on.
#[derive(Debug, Clone, Copy)]
enum Via {
    Control,
    Stream,
}

// oracle: spec MS-RDPEV §3.3.5.3.2.7, §3.3.5.3.3, §3.3.5.3.4, §3.3.5.3.5 and §3.3.5.3.6
#[rstest]
#[case::set_video_window(
    Via::Control,
    ServerDataMessage::SetVideoWindow { presentation_id: presentation(), video_window_id: 0x2_0100, hwnd_parent: 0x1_03ae },
    false,
    Event::VideoWindow(presentation(), 0x2_0100, 0x1_03ae)
)]
#[case::update_geometry_info(
    Via::Control,
    ServerDataMessage::UpdateGeometryInfo { presentation_id: presentation(), geometry: GEOMETRY, visible_rects: vec![VISIBLE_RECT] },
    false,
    Event::Geometry(presentation(), GEOMETRY, vec![VISIBLE_RECT])
)]
#[case::set_allocator(
    Via::Control,
    ServerDataMessage::SetAllocator { presentation_id: presentation(), stream_id: STREAM, buffers: 0x64, buffer_size: 0x1_0005, align: 1, prefix: 0 },
    false,
    Event::Allocator(presentation(), STREAM, AllocatorProperties { buffers: 0x64, buffer_size: 0x1_0005, align: 1, prefix: 0 })
)]
#[case::notify_preroll(
    Via::Control,
    ServerDataMessage::NotifyPreroll { presentation_id: presentation(), stream_id: STREAM },
    false,
    Event::Preroll(presentation(), STREAM)
)]
#[case::playback_started(
    Via::Control,
    ServerDataMessage::OnPlaybackStarted { presentation_id: presentation(), playback_start_offset: 0x21_e25d_8320, is_seek: 1 },
    true,
    Event::Started(presentation(), 0x21_e25d_8320, true)
)]
#[case::playback_paused(
    Via::Control,
    ServerDataMessage::OnPlaybackPaused { presentation_id: presentation() },
    false,
    Event::Paused(presentation())
)]
#[case::playback_restarted(
    Via::Control,
    ServerDataMessage::OnPlaybackRestarted { presentation_id: presentation() },
    false,
    Event::Restarted(presentation())
)]
#[case::playback_rate_changed(
    Via::Control,
    ServerDataMessage::OnPlaybackRateChanged { presentation_id: presentation(), new_rate: 2.0 },
    false,
    Event::RateChanged(presentation(), 2.0)
)]
#[case::stream_volume(
    Via::Control,
    ServerDataMessage::OnStreamVolume { presentation_id: presentation(), new_volume: 0x834, muted: 1 },
    false,
    Event::StreamVolume(presentation(), 0x834, true)
)]
#[case::channel_volume(
    Via::Control,
    ServerDataMessage::OnChannelVolume { presentation_id: presentation(), channel_volume: 0x2710, changed_channel: 1 },
    false,
    Event::ChannelVolume(presentation(), 0x2710, 1)
)]
#[case::sample(
    Via::Stream,
    ServerDataMessage::OnSample { presentation_id: presentation(), stream_id: STREAM, sample: sample() },
    false,
    Event::Sample(presentation(), STREAM, sample())
)]
#[case::flush(
    Via::Stream,
    ServerDataMessage::OnFlush { presentation_id: presentation(), stream_id: STREAM },
    false,
    Event::Flush(presentation(), STREAM)
)]
#[case::end_of_stream(
    Via::Stream,
    ServerDataMessage::OnEndOfStream { presentation_id: presentation(), stream_id: STREAM },
    false,
    Event::EndOfStream(presentation(), STREAM)
)]
#[case::playback_stopped(
    Via::Stream,
    ServerDataMessage::OnPlaybackStopped { presentation_id: presentation() },
    true,
    Event::Stopped(presentation())
)]
#[case::remove_stream(
    Via::Stream,
    ServerDataMessage::RemoveStream { presentation_id: presentation(), stream_id: STREAM },
    false,
    Event::RemoveStream(presentation(), STREAM)
)]
fn presentation_messages_reach_the_handler(
    #[case] via: Via,
    #[case] message: ServerDataMessage,
    #[case] completes: bool,
    #[case] expected: Event,
) {
    let mut harness = Harness::new().set_up();
    harness.take_events();

    let replies = match via {
        Via::Control => harness.send_control(0, message),
        Via::Stream => harness.send_stream(message),
    };

    assert_eq!(replies.len(), usize::from(completes));
    assert_eq!(harness.take_events(), [expected]);
}

const SOURCE_RECT: NormalizedRect = NormalizedRect {
    left: 0.25,
    top: 0.0,
    right: 0.75,
    bottom: 1.0,
};

/// Sends a Set Source Video Rect to a client that advertised capability `version`, and returns the events it raised.
fn events_of_a_source_rectangle_at_version(version: u32) -> Vec<Event> {
    let mut capabilities = ClientCapabilities::new(PlatformCapability::MF, AudioSupport::SUPPORTED);
    capabilities.version = version;
    let mut harness = Harness::with(capabilities, Vec::new(), true, true).set_up();
    harness.take_events();

    harness.send_control(
        0,
        ServerDataMessage::SetSourceVideoRect {
            presentation_id: presentation(),
            rect: SOURCE_RECT,
        },
    );

    harness.take_events()
}

// oracle: spec MS-RDPEV §3.3.5.3.2.10 (the client sets the source rectangle when it advertised a version above 2)
#[test]
fn source_rectangle_is_honored_at_version_3() {
    assert_eq!(
        events_of_a_source_rectangle_at_version(3),
        [Event::SourceRect(presentation(), SOURCE_RECT)]
    );
}

// oracle: spec MS-RDPEV §3.3.5.3.2.10 (the client ignores the source rectangle at version 2 or below)
#[test]
fn source_rectangle_is_ignored_at_version_2() {
    assert!(events_of_a_source_rectangle_at_version(2).is_empty());
}

// oracle: spec MS-RDPEV §3.3.5.2.2 (a notification once a start or stop command is processed) and the §4.2 Client Event Notification dump (stream ID 0)
#[rstest]
#[case::start(
    ServerDataMessage::OnPlaybackStarted { presentation_id: presentation(), playback_start_offset: 0, is_seek: 0 },
    "01 00 00 40 00 00 00 00 01 01 00 00 00 00 00 00 c9 00 00 00 00 00 00 00"
)]
#[case::stop(
    ServerDataMessage::OnPlaybackStopped { presentation_id: presentation() },
    "01 00 00 40 00 00 00 00 01 01 00 00 00 00 00 00 c8 00 00 00 00 00 00 00"
)]
fn start_and_stop_report_their_completion(#[case] message: ServerDataMessage, #[case] expected: &str) {
    let mut harness = Harness::new().set_up();

    assert_eq!(harness.send_control(0, message), [bytes(expected)]);
}

// oracle: mutant a completion reported for a presentation that is not open
#[test]
fn start_of_an_unknown_presentation_reports_nothing() {
    let mut harness = Harness::new().set_up();

    let replies = harness.send_control(
        0,
        ServerDataMessage::OnPlaybackStarted {
            presentation_id: guid("00000000 00000000 00000000 00000001"),
            playback_start_offset: 0,
            is_seek: 0,
        },
    );

    assert!(replies.is_empty());
}

// oracle: spec MS-RDPEV §3.3.5.2.1 (same channel as the sample) and the §4.2 Playback Acknowledgment dump
#[test]
fn playback_acknowledgment_goes_on_the_stream_channel() {
    let harness = Harness::new().set_up();

    let messages = harness
        .session
        .playback_ack(presentation(), STREAM, 0x5_1615, 0x7e2)
        .expect("encode acknowledgment");

    assert_eq!(messages.channel_id, STREAM_CHANNEL);
    assert_eq!(
        dvc_payloads(&messages.messages),
        [(
            STREAM_CHANNEL,
            bytes("01000040 00000000 00010000 01000000 15160500 00000000 e2070000 00000000")
        )]
    );
}

// oracle: mutant a notification encoded for a channel the server no longer has open, or for no channel at all
#[test]
fn notifications_without_a_channel_are_refused() {
    let mut harness = Harness::new().set_up();

    let unbound_ack = harness.session.playback_ack(presentation(), 5, 0, 0);
    harness.stream.close(STREAM_CHANNEL);
    harness.control.close(CONTROL_CHANNEL);
    let event_after_shutdown =
        harness
            .session
            .client_event(presentation(), 0, ClientEventId::STOP_COMPLETED, Vec::new());

    assert!(unbound_ack.is_err());
    assert!(event_after_shutdown.is_err());
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpev/PROTOCOL.md §Client notifications
#[rstest]
#[case::stream_channel(STREAM, STREAM_CHANNEL)]
#[case::control_channel(0, CONTROL_CHANNEL)]
#[case::unbound_stream_falls_back_to_control(7, CONTROL_CHANNEL)]
fn client_events_go_on_the_stream_or_control_channel(#[case] stream_id: u32, #[case] channel_id: u32) {
    let harness = Harness::new().set_up();

    let messages = harness
        .session
        .client_event(presentation(), stream_id, ClientEventId::START_COMPLETED, Vec::new())
        .expect("encode event");

    let mut expected = bytes("01000040 00000000 01010000");
    expected.extend_from_slice(&stream_id.to_le_bytes());
    expected.extend_from_slice(&bytes("c9000000 00000000"));
    assert_eq!(messages.channel_id, channel_id);
    assert_eq!(dvc_payloads(&messages.messages), [(channel_id, expected)]);
}

// oracle: mutant a presentation shut down when one of its stream channels closes, or kept when its control channel closes
#[test]
fn closing_the_control_channel_shuts_the_presentation_down() {
    let mut harness = Harness::new().set_up();
    harness.take_events();

    harness.stream.close(STREAM_CHANNEL);
    assert!(harness.take_events().is_empty());
    harness.control.close(CONTROL_CHANNEL);

    assert_eq!(harness.take_events(), [Event::Shutdown(presentation())]);
}

/// An acknowledgment of `data_len` bytes, for the stream channel.
fn ack(harness: &Harness, data_len: u64) -> ChannelMessages {
    harness
        .session
        .playback_ack(presentation(), STREAM, 0, data_len)
        .expect("encode acknowledgment")
}

/// A start completed notification, for the control channel.
fn start_completed(harness: &Harness) -> ChannelMessages {
    harness
        .session
        .client_event(presentation(), 0, ClientEventId::START_COMPLETED, Vec::new())
        .expect("encode event")
}

// oracle: mutant runs for the same channel left unmerged, merged across another channel, or installed out of order
#[test]
fn pending_messages_leave_in_order_one_channel_per_batch() {
    let harness = Harness::new().set_up();
    let mut pending = PendingMessages::default();
    pending.push(ack(&harness, 1));
    pending.push(ack(&harness, 2));
    pending.push(start_completed(&harness));
    pending.push(ack(&harness, 3));

    let mut batches = Vec::new();
    loop {
        let mut batch = None;
        if !pending.install(&mut batch) {
            break;
        }
        let batch = batch.expect("installed batch");
        batches.push((batch.channel_id(), dvc_payloads(batch.messages())));
    }

    let expected = |messages: Vec<ChannelMessages>| -> Vec<(u32, Vec<u8>)> {
        messages.iter().flat_map(|run| dvc_payloads(&run.messages)).collect()
    };
    assert_eq!(
        batches,
        [
            (STREAM_CHANNEL, expected(vec![ack(&harness, 1), ack(&harness, 2)])),
            (CONTROL_CHANNEL, expected(vec![start_completed(&harness)])),
            (STREAM_CHANNEL, expected(vec![ack(&harness, 3)])),
        ]
    );
    assert!(pending.is_empty());
}

// oracle: mutant a batch the iteration already holds replaced by queued messages
#[test]
fn pending_messages_wait_while_the_iteration_holds_a_batch() {
    let harness = Harness::new().set_up();
    let mut pending = PendingMessages::default();
    pending.push(ack(&harness, 1));
    pending.push(start_completed(&harness));
    let mut batch = None;
    assert!(pending.install(&mut batch));

    let installed = pending.install(&mut batch);

    assert!(!installed);
    assert_eq!(batch.expect("held batch").channel_id(), STREAM_CHANNEL);
    assert!(!pending.is_empty());
}
