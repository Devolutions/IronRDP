//! Audio endpoint redirection: the `RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA` and `RDPAUDIO_INPUT_DATA`
//! dynamic channels, through which the server plays and captures on several local devices at once.
//!
//! Each data channel the server opens gets its own playback or capture backend, which switches to the device the
//! server selects for it.

use ironrdp_dvc::{DrdynvcClient, DvcChannelListener, DvcClientProcessor};
use ironrdp_pdu::pdu_other_err;
use ironrdp_rdpaudio::{AudioEndpointConfig, AudioEndpointRedirection};
use ironrdp_rdpsnd::pdu::QualityMode;
use ironrdp_rdpsnd_native::endpoints::{NativeCaptureEndpoint, NativeEndpointProvider, NativePlaybackEndpoint};

use crate::audio::AudioConfig;
use crate::rdp::{RdpInputEvent, RdpInputSender};

/// `.rdp` property enabling audio endpoint redirection (IronRDP extension).
///
/// Windows App reads the same switch from its `RedirectMultipleAudioDevices` setting.
pub const REDIRECT_MULTIPLE_DEVICES_PROPERTY: &str = "ironrdp_redirectmultipleaudiodevices";

/// `.rdp` property making the default device the server chooses the default of later sessions (IronRDP extension).
///
/// Windows App reads the same switch from its `SyncServerDefaultAudioDevice` setting.
pub const SYNC_SERVER_DEFAULT_PROPERTY: &str = "ironrdp_syncserverdefaultaudiodevice";

/// Audio endpoint redirection settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioEndpointsConfig {
    /// Register the audio endpoint redirection channels.
    ///
    /// Playback endpoints are offered when audio plays on this computer, and capture endpoints when microphone
    /// redirection is on.
    pub enabled: bool,
    /// Remember the default device the server chooses and offer it as the default next time.
    pub sync_server_default_device: bool,
}

/// Registers the audio endpoint redirection channels.
pub(crate) fn attach(
    drdynvc: DrdynvcClient,
    config: AudioEndpointsConfig,
    audio: &AudioConfig,
    directions: (bool, bool),
    quality_mode: QualityMode,
    input_sender: &RdpInputSender,
) -> DrdynvcClient {
    let (playback, capture) = directions;
    if !config.enabled || !(playback || capture) {
        return drdynvc;
    }
    let redirection = AudioEndpointRedirection::new(
        AudioEndpointConfig {
            playback,
            capture,
            sync_server_default_device: config.sync_server_default_device,
        },
        Box::new(NativeEndpointProvider::new(config.sync_server_default_device)),
    );

    let enumerator = redirection.clone();
    let mut drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::enumerator::CHANNEL_NAME, move || {
        enumerator.device_enumerator_channel()
    });
    if playback {
        let output = redirection.clone();
        let playback_config = audio.playback();
        drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::output::CHANNEL_NAME, move || {
            output
                .output_data_channel(Box::new(NativePlaybackEndpoint::new(playback_config.clone())))
                .with_quality_mode(quality_mode)
                .with_clock(crate::audio::clock())
        });
    }
    if capture {
        drdynvc = drdynvc.with_listener(InputDataListener {
            redirection,
            sender: input_sender.clone(),
            audio: audio.clone(),
        });
    }
    drdynvc
}

/// Creates an `RDPAUDIO_INPUT_DATA` processor, with its capture backend, for every opening of the channel.
struct InputDataListener {
    redirection: AudioEndpointRedirection,
    sender: RdpInputSender,
    audio: AudioConfig,
}

impl DvcChannelListener for InputDataListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpaudio::input::CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: ironrdp_dvc::DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        let sender = self.sender.clone();
        // Ordered replies send each format change confirmation before the first packet in the new format
        // (MS-RDPEAI 3.2.5.3.2); the native capture backend implements `set_format_ordered`.
        Some(Box::new(
            self.redirection
                .input_data_channel(
                    Box::new(NativeCaptureEndpoint::new(self.audio.capture())),
                    Box::new(move |channel_id, messages| {
                        sender
                            .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                            .map_err(|_| pdu_other_err!("send RDPAUDIO_INPUT_DATA messages to the event loop"))?;
                        Ok(())
                    }),
                )
                .with_ordered_replies(),
        ))
    }

    fn is_available(&self) -> bool {
        true
    }
}
