use core::time::Duration;
use std::borrow::Cow;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpaudio::output::{AudioOutputDataClient, PlaybackEndpoint, SetPlaybackDevicePdu};
use ironrdp_rdpaudio::{AudioDeviceType, AudioEndpoint, AudioEndpointProvider, AudioEndpointRedirection};
use ironrdp_rdpsnd::client::RdpsndClientHandler;
use ironrdp_rdpsnd::pdu::{
    AudioFormat, ClientAudioOutputPdu, PitchPdu, QualityMode, QualityModePdu, ServerAudioFormatPdu,
    ServerAudioOutputPdu, Version, VolumePdu, WaveFormat,
};
use proptest::prelude::*;
use rstest::rstest;

use super::{CHANNEL_ID, SERVER_CAPS_BOTH, config, headphones, listed_redirection, microphone, speakers};

fn pcm() -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: 2,
        n_samples_per_sec: 44100,
        n_avg_bytes_per_sec: 176_400,
        n_block_align: 4,
        bits_per_sample: 16,
        data: None,
    }
}

#[derive(Debug)]
struct FakePlayback {
    formats: Vec<AudioFormat>,
    selected: Arc<Mutex<Vec<String>>>,
}

impl RdpsndClientHandler for FakePlayback {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn wave(&mut self, _format: &AudioFormat, _ts: u32, _data: Cow<'_, [u8]>) {}

    fn set_volume(&mut self, _volume: VolumePdu) {}

    fn set_pitch(&mut self, _pitch: PitchPdu) {}

    fn close(&mut self) {}
}

impl PlaybackEndpoint for FakePlayback {
    fn select_endpoint(&mut self, endpoint: &AudioEndpoint) {
        self.selected.lock().unwrap().push(endpoint.endpoint_id.clone());
    }
}

fn started_client() -> (AudioOutputDataClient, Arc<Mutex<Vec<String>>>) {
    let selected = Arc::new(Mutex::new(Vec::new()));
    let playback = FakePlayback {
        formats: vec![pcm()],
        selected: Arc::clone(&selected),
    };
    let mut client = listed_redirection().output_data_channel(Box::new(playback));
    assert!(client.start(CHANNEL_ID).expect("start channel").is_empty());
    (client, selected)
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set playback device
#[test]
fn set_playback_device_selects_the_listed_endpoint() {
    let (mut client, selected) = started_client();
    let pdu = [
        0x0E, // msgType: set playback device
        0x00, // bPad
        0x04, 0x00, // BodySize
        0x02, 0x00, 0x00, 0x00, // deviceId 2: headphones
    ];

    let replies = client.process(CHANNEL_ID, &pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert_eq!(*selected.lock().unwrap(), [headphones().endpoint_id]);
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set playback device
#[rstest]
#[case::capture_device_id(&[0x0E, 0x00, 0x04, 0x00, 0x03, 0x00, 0x00, 0x00])]
#[case::unknown_device_id(&[0x0E, 0x00, 0x04, 0x00, 0x09, 0x00, 0x00, 0x00])]
#[case::body_too_small(&[0x0E, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x00])]
#[case::body_past_the_payload(&[0x0E, 0x00, 0x08, 0x00, 0x02, 0x00, 0x00, 0x00])]
#[case::shorter_than_the_header(&[0x0E, 0x00, 0x04])]
fn set_playback_device_that_does_not_resolve_is_ignored(#[case] pdu: &[u8]) {
    let (mut client, selected) = started_client();

    let replies = client.process(CHANNEL_ID, pdu).expect("process PDU");

    assert!(replies.is_empty());
    assert!(selected.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEA §3.2.5.1.1.1, the client answers the Server Audio Formats and Version PDU with its own formats
#[test]
fn audio_output_messages_reach_the_rdpsnd_client() {
    let (mut client, selected) = started_client();
    let server_formats = encode_vec(&ServerAudioOutputPdu::AudioFormat(ServerAudioFormatPdu {
        version: Version::V8,
        formats: vec![pcm()],
    }))
    .expect("encode server formats");

    let replies = encoded_client_pdus(&client.process(CHANNEL_ID, &server_formats).expect("process PDU"));

    let Some(ClientAudioOutputPdu::AudioFormat(formats)) = replies.first() else {
        panic!("expected a client formats PDU first, got {replies:?}");
    };
    assert_eq!(formats.formats, [pcm()]);
    assert!(selected.lock().unwrap().is_empty());
}

// oracle: spec MS-RDPEA §2.2.2.3, a version 6 or later client sends a Quality Mode PDU after its formats; the mode is
// the one the test requested
#[test]
fn the_requested_quality_mode_reaches_the_server() {
    let playback = FakePlayback {
        formats: vec![pcm()],
        selected: Arc::new(Mutex::new(Vec::new())),
    };
    let mut client = listed_redirection()
        .output_data_channel(Box::new(playback))
        .with_quality_mode(QualityMode::Medium);
    client.start(CHANNEL_ID).expect("start channel");
    let server_formats = encode_vec(&ServerAudioOutputPdu::AudioFormat(ServerAudioFormatPdu {
        version: Version::V8,
        formats: vec![pcm()],
    }))
    .expect("encode server formats");

    let replies = encoded_client_pdus(&client.process(CHANNEL_ID, &server_formats).expect("process PDU"));

    assert_eq!(
        replies.get(1),
        Some(&ClientAudioOutputPdu::QualityMode(QualityModePdu {
            quality_mode: QualityMode::Medium
        }))
    );
}

fn encoded_client_pdus(messages: &[ironrdp_dvc::DvcMessage]) -> Vec<ClientAudioOutputPdu> {
    messages
        .iter()
        .map(|message| {
            let bytes = encode_vec(message.as_ref()).expect("encode DVC message");
            ironrdp_core::decode(&bytes).expect("decode client audio output PDU")
        })
        .collect()
}

proptest! {
    // oracle: property round-trip
    #[test]
    fn set_playback_device_round_trips_through_encode_and_decode(device_id in any::<u32>()) {
        let pdu = SetPlaybackDevicePdu { device_id };
        let bytes = encode_vec(&pdu).expect("encode PDU");

        prop_assert_eq!(ironrdp_core::decode::<SetPlaybackDevicePdu>(&bytes).expect("decode PDU"), pdu);
    }
}

/// How long the lock-order test waits on the other thread.
const THREAD_WAIT: Duration = Duration::from_secs(10);

/// A provider that holds the thread telling it of a new server default until the test releases it.
struct BlockingProvider {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl AudioEndpointProvider for BlockingProvider {
    fn endpoints(&mut self, device_type: AudioDeviceType) -> Vec<AudioEndpoint> {
        match device_type {
            AudioDeviceType::Playback => vec![speakers(), headphones()],
            AudioDeviceType::Capture => vec![microphone()],
        }
    }

    fn server_default_changed(&mut self, _device_type: AudioDeviceType, _endpoint: &AudioEndpoint) {
        let _ = self.entered.send(());
        let _ = self.release.recv_timeout(THREAD_WAIT);
    }
}

// oracle: mutant the provider called while the shared state is locked, which holds every data channel's device lookup up behind a slow provider
#[test]
fn a_slow_provider_does_not_hold_up_device_selection() {
    let (entered, provider_entered) = mpsc::channel();
    let (release_provider, release) = mpsc::channel();
    let redirection = AudioEndpointRedirection::new(
        config(true, true, true),
        Box::new(BlockingProvider { entered, release }),
    );
    let mut enumerator = redirection.device_enumerator_channel();
    enumerator.start(CHANNEL_ID).expect("start channel");
    enumerator
        .process(CHANNEL_ID, &SERVER_CAPS_BOTH)
        .expect("process capabilities");
    let selected = Arc::new(Mutex::new(Vec::new()));
    let playback = FakePlayback {
        formats: vec![pcm()],
        selected: Arc::clone(&selected),
    };
    let mut output = redirection.output_data_channel(Box::new(playback));
    output.start(CHANNEL_ID).expect("start channel");

    // The server makes the headphones (device 2) its default playback device, and the provider is slow to take it.
    let set_default = [0x06, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00];
    let notifier = thread::spawn(move || {
        enumerator
            .process(CHANNEL_ID, &set_default)
            .map(|replies| replies.len())
    });
    provider_entered
        .recv_timeout(THREAD_WAIT)
        .expect("the provider is told of the default");

    let (done, finished) = mpsc::channel();
    let selector = thread::spawn(move || {
        let set_playback_device = [0x0E, 0x00, 0x04, 0x00, 0x02, 0x00, 0x00, 0x00];
        let replies = output
            .process(CHANNEL_ID, &set_playback_device)
            .map(|replies| replies.len());
        let _ = done.send(());
        replies
    });
    let selected_meanwhile = finished.recv_timeout(THREAD_WAIT).is_ok();
    release_provider.send(()).unwrap();

    assert!(selected_meanwhile, "device selection waited for the provider");
    assert_eq!(selector.join().unwrap().expect("process PDU"), 0);
    assert_eq!(notifier.join().unwrap().expect("process PDU"), 0);
    // oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Set playback device (the client switches to the listed playback endpoint `deviceId` names; device 2 is the headphones in the provider's list)
    assert_eq!(*selected.lock().unwrap(), [headphones().endpoint_id]);
}
