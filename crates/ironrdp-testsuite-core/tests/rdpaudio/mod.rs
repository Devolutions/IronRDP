//! Expected bytes and behavior come from the Windows App 2.0.1747.0 client, the only implementation of these channels,
//! as `crates/ironrdp-rdpaudio/PROTOCOL.md` records it.

mod enumerator;
mod input;
mod output;

use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_rdpaudio::{
    AudioDeviceType, AudioEndpoint, AudioEndpointConfig, AudioEndpointProvider, AudioEndpointRedirection,
};

const CHANNEL_ID: u32 = 5;

/// Server capabilities PDU offering both directions.
const SERVER_CAPS_BOTH: [u8; 13] = [
    0x01, // msgType: capabilities
    0x02, 0x00, 0x00, 0x00, // version 2, not checked
    0x03, 0x00, 0x00, 0x00, // flags: playback | capture
    0x00, 0x00, 0x00, 0x00, // reserved
];

/// Encodes the messages a dynamic channel processor returned.
fn encoded(messages: &[ironrdp_dvc::DvcMessage]) -> Vec<Vec<u8>> {
    messages
        .iter()
        .map(|message| encode_vec(message.as_ref()).expect("encode DVC message"))
        .collect()
}

fn endpoint(endpoint_id: &str, name: &str, persistent_id: &str, is_default: bool) -> AudioEndpoint {
    AudioEndpoint {
        endpoint_id: endpoint_id.to_owned(),
        name: name.to_owned(),
        persistent_id: persistent_id.to_owned(),
        is_default,
    }
}

fn speakers() -> AudioEndpoint {
    endpoint("render-speakers", "Spk", "{1}", true)
}

fn headphones() -> AudioEndpoint {
    endpoint("render-headphones", "HP", "{2}", false)
}

fn microphone() -> AudioEndpoint {
    endpoint("capture-mic", "Mic", "{3}", true)
}

/// What the provider was asked and told.
#[derive(Default)]
struct ProviderLog {
    enumerated: Vec<AudioDeviceType>,
    defaults: Vec<(AudioDeviceType, String)>,
}

struct FakeProvider {
    playback: Vec<AudioEndpoint>,
    capture: Vec<AudioEndpoint>,
    log: Arc<Mutex<ProviderLog>>,
}

impl AudioEndpointProvider for FakeProvider {
    fn endpoints(&mut self, device_type: AudioDeviceType) -> Vec<AudioEndpoint> {
        self.log.lock().unwrap().enumerated.push(device_type);
        match device_type {
            AudioDeviceType::Playback => self.playback.clone(),
            AudioDeviceType::Capture => self.capture.clone(),
        }
    }

    fn server_default_changed(&mut self, device_type: AudioDeviceType, endpoint: &AudioEndpoint) {
        self.log
            .lock()
            .unwrap()
            .defaults
            .push((device_type, endpoint.endpoint_id.clone()));
    }
}

fn config(playback: bool, capture: bool, sync_server_default_device: bool) -> AudioEndpointConfig {
    AudioEndpointConfig {
        playback,
        capture,
        sync_server_default_device,
    }
}

/// A redirection offering two playback endpoints and one capture endpoint.
fn redirection_with(
    config: AudioEndpointConfig,
    playback: Vec<AudioEndpoint>,
    capture: Vec<AudioEndpoint>,
) -> (AudioEndpointRedirection, Arc<Mutex<ProviderLog>>) {
    let log = Arc::new(Mutex::new(ProviderLog::default()));
    let provider = FakeProvider {
        playback,
        capture,
        log: Arc::clone(&log),
    };
    (AudioEndpointRedirection::new(config, Box::new(provider)), log)
}

fn redirection(config: AudioEndpointConfig) -> (AudioEndpointRedirection, Arc<Mutex<ProviderLog>>) {
    redirection_with(config, vec![speakers(), headphones()], vec![microphone()])
}

/// A redirection whose device list the server already received, numbering speakers 1, headphones 2, and microphone 3.
fn listed_redirection() -> AudioEndpointRedirection {
    let (redirection, _) = redirection(config(true, true, false));
    let mut enumerator = redirection.device_enumerator_channel();
    enumerator.start(CHANNEL_ID).expect("start channel");
    enumerator
        .process(CHANNEL_ID, &SERVER_CAPS_BOTH)
        .expect("process capabilities");
    redirection
}
