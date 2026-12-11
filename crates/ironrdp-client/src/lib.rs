#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
// No need to be as strict as in production libraries
#![allow(clippy::arithmetic_side_effects)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_sign_loss)]

#[cfg(all(windows, feature = "dvc-com-plugin"))]
pub mod addins;
#[cfg(feature = "sound")]
pub mod audio;
#[cfg(all(feature = "gateway", feature = "entra-auth"))]
pub mod avd;
#[cfg(feature = "camera")]
pub mod camera;
#[cfg(feature = "cloud")]
pub mod cloud;
pub mod config;
pub mod egfx_cache;
#[cfg(feature = "entra-auth")]
pub mod entra;
pub mod h264;
#[cfg(windows)]
mod hvsocket;
#[cfg(feature = "entra-auth")]
pub mod interactive_entra;
#[cfg(feature = "multipoint")]
pub mod multipoint;

// Only the interactive Entra tests use rstest.
#[cfg(all(test, not(feature = "entra-auth")))]
use rstest as _;
pub mod output_channel;
#[cfg(feature = "pnp")]
pub mod pnp;
pub use ironrdp_rail::client as rail;
pub mod rdp;
#[cfg(feature = "telemetry")]
pub mod telemetry;
#[cfg(feature = "text-input")]
mod text_input;
#[cfg(feature = "video")]
pub mod video;
#[cfg(all(windows, feature = "wslg"))]
mod wslg;

#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_apply_server_redirection(
    config: &mut config::Config,
    redirection: &ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu,
) -> ironrdp_connector::ConnectorResult<String> {
    redirection::apply_server_redirection(config, redirection)
}

#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_check_target_certificate(
    config: &config::Config,
    certificate: &[u8],
) -> ironrdp_connector::ConnectorResult<()> {
    rdp::__test_check_target_certificate(config, certificate)
}

/// The backend a RemoteApp session gives the graphics redirection channel when `wslgsharedmemorypath` names
/// `directory`: it maps pool sections inside that object directory and defers window surface updates to `output`.
#[cfg(all(windows, feature = "wslg", feature = "__test"))]
#[doc(hidden)]
pub fn __test_wslg_presenter(
    directory: &str,
    output: output_channel::OutputEventSender,
) -> Box<dyn ironrdp_gfxredir::GfxRedirBackend> {
    Box::new(wslg::SharedMemoryPresenter::new(directory.to_owned(), output))
}

/// The time zone sent for a time zone Windows reports.
#[cfg(all(windows, feature = "__test"))]
#[doc(hidden)]
pub fn __test_convert_time_zone(
    info: &windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION,
) -> (
    ironrdp_pdu::rdp::client_info::TimezoneInfo,
    Option<ironrdp_pdu::rdp::client_info::DynamicTimeZone>,
) {
    timezone::__test_convert(info)
}

/// The time zone sent for a `TZ` value, or for the system time zone when it is `None`.
#[cfg(all(unix, feature = "__test"))]
#[doc(hidden)]
pub fn __test_time_zone_from_tz(
    tz: Option<&str>,
) -> Option<(
    ironrdp_pdu::rdp::client_info::TimezoneInfo,
    Option<ironrdp_pdu::rdp::client_info::DynamicTimeZone>,
)> {
    timezone::__test_time_zone_from_tz(tz)
}

#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_reconnect_through_broker(config: &mut config::Config) -> bool {
    redirection::reconnect_through_broker(config)
}

#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_build_connector(
    config: &config::Config,
    auto_reconnect_cookie: Option<&ironrdp_pdu::rdp::session_info::ServerAutoReconnect>,
) -> ironrdp_connector::ConnectorResult<ironrdp_connector::ClientConnector> {
    rdp::__test_build_connector(config, auto_reconnect_cookie)
}

/// Routes input events as the active session does and returns the core input batch, if any, and the stage outputs.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_process_input(
    active_stage: &mut ironrdp_session::ActiveStage,
    image: &mut ironrdp_session::image::DecodedImage,
    events: &[ironrdp_pdu::input::fast_path::FastPathInputEvent],
) -> ironrdp_session::SessionResult<(
    Option<ironrdp_dvc::DvcMessageBatch>,
    Vec<ironrdp_session::ActiveStageOutput>,
)> {
    rdp::__test_process_input(active_stage, image, events)
}

#[cfg(feature = "__test")]
#[doc(hidden)]
pub async fn __test_send_connect_time_network_characteristics(
    output_event_sender: &output_channel::OutputEventSender,
    network: ironrdp_connector::NetworkCharacteristics,
    close_receiver: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    rdp::__test_send_connect_time_network_characteristics(output_event_sender, network, close_receiver).await
}

#[cfg(any(feature = "cloud", feature = "entra-auth"))]
fn http_client_builder() -> std::io::Result<reqwest::ClientBuilder> {
    let builder = reqwest::Client::builder();
    #[cfg(feature = "rustls")]
    let builder = builder.use_preconfigured_tls(ironrdp_tls::rustls_client_config(
        ironrdp_tls::CertificateValidation::Strict,
        "",
        None,
    )?);
    #[cfg(all(not(feature = "rustls"), feature = "native-tls"))]
    let builder = builder.use_native_tls();
    #[cfg(not(any(feature = "rustls", feature = "native-tls")))]
    return Err(std::io::Error::other(
        "either the `rustls` or `native-tls` feature must be enabled for HTTPS requests",
    ));
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    Ok(builder)
}

/// USB device redirection backend (MS-RDPEUSB), re-exported for device selection.
#[cfg(feature = "usb")]
pub use ironrdp_rdpeusb_native as usb;

#[cfg(all(any(windows, target_os = "linux"), feature = "clipboard"))]
mod clipboard;
mod mouse_cursor;
mod redirection;
mod timezone;

#[cfg(feature = "usb")]
mod urbdrc;

mod ws;
