//! The Client Info flag of audio endpoint redirection against the RDPAUDIO channels the client registers.

use ironrdp_cfg::AudioMode;
use ironrdp_client::__test_build_connector;
use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_rdpaudio::{enumerator, input, output};
use rstest::rstest;

fn complete_builder() -> ConfigBuilder {
    ConfigBuilder::new()
        .with_destination(Destination::new("server.example:3389").unwrap())
        .with_username("user")
        .with_password("password")
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
}

// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-rdpaudio/PROTOCOL.md §Overview (the output channel only when audio plays on the local computer, and the input channel only when the microphone is redirected)
// oracle: contract ironrdp_connector::Config::redirect_multiple_audio_devices, which ironrdp-client sets from the channels it registers (the enumerator and the Client Info bit only with a direction on, where Windows App needs only the setting)
// oracle: mutant Client Info flag set while the channels are not registered; channels registered with the redirection off; enumerator registered with no direction to carry
#[rstest]
fn the_client_info_flag_follows_the_rdpaudio_channels(
    #[values(false, true)] enabled: bool,
    #[values(AudioMode::RedirectToClient, AudioMode::Disabled)] mode: AudioMode,
    #[values(false, true)] capture: bool,
) {
    let config = complete_builder()
        .with_audio_mode(mode)
        .with_audio_capture(capture)
        .with_audio_endpoint_redirection(enabled)
        .build()
        .expect("valid configuration");
    let playback = matches!(mode, AudioMode::RedirectToClient);

    let mut connector = __test_build_connector(&config, None).expect("build connector");
    let flag = connector.config.redirect_multiple_audio_devices;
    let drdynvc = connector
        .get_static_channel_processor_mut::<DrdynvcClient>()
        .expect("DRDYNVC processor");

    assert_eq!(drdynvc.has_channel_name(output::CHANNEL_NAME), enabled && playback);
    assert_eq!(drdynvc.has_channel_name(input::CHANNEL_NAME), enabled && capture);
    // Unlike Windows App, the client registers nothing, and advertises nothing, when no direction is on.
    let registered = drdynvc.has_channel_name(enumerator::CHANNEL_NAME);
    assert_eq!(registered, enabled && (playback || capture));
    assert_eq!(flag, registered);
}
