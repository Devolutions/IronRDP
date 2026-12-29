//! Audio endpoint redirection: the `RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA` and `RDPAUDIO_INPUT_DATA`
//! dynamic channels, through which the server plays and captures on several local devices at once.
//!
//! Each data channel the server opens gets its own playback or capture backend, which switches to the device the
//! server selects for it.

use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpaudio::{AudioEndpointConfig, AudioEndpointRedirection};
use ironrdp_rdpsnd::pdu::QualityMode;
use ironrdp_rdpsnd_native::RdpeaiCaptureBackend;
use ironrdp_rdpsnd_native::cpal::RdpsndBackend;
use ironrdp_rdpsnd_native::endpoints::NativeEndpointProvider;

use crate::audio::{AudioConfig, input_uplink};
use crate::rdp::RdpInputSender;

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

/// Registers the audio endpoint redirection channels for the directions that are on, and reports whether it did.
///
/// It registers none when the redirection is off or has no direction to carry.
/// The connector advertises the redirection in the Client Info flags exactly when this registered the device
/// enumerator channel.
/// A data channel is registered only for a direction that is on, so a server that opens the other one gets
/// `NO_LISTENER`.
pub(crate) fn attach(
    drdynvc: DrdynvcClient,
    config: AudioEndpointsConfig,
    audio: &AudioConfig,
    directions: (bool, bool),
    quality_mode: QualityMode,
    input_sender: &RdpInputSender,
) -> (DrdynvcClient, bool) {
    let (playback, capture) = directions;
    if !config.enabled || !(playback || capture) {
        return (drdynvc, false);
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
        let control = input_sender.audio_control().clone();
        drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::output::CHANNEL_NAME, move || {
            output
                .output_data_channel(Box::new(
                    RdpsndBackend::with_config(playback_config.clone()).with_control(control.clone()),
                ))
                .with_quality_mode(quality_mode)
                .with_clock(crate::audio::clock())
        });
    }
    if capture {
        let sender = input_sender.clone();
        let capture_config = audio.capture();
        drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::input::CHANNEL_NAME, move || {
            // Ordered replies send each format change confirmation before the first packet in the new format
            // (MS-RDPEAI 3.2.5.3.2); the native capture backend implements `set_format_ordered`.
            redirection
                .input_data_channel(
                    Box::new(RdpeaiCaptureBackend::with_config(capture_config.clone())),
                    input_uplink(sender.clone()),
                )
                .with_ordered_replies()
        });
    }
    (drdynvc, true)
}
