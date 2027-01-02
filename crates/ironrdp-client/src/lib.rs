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
#[cfg(feature = "remote-assistance")]
pub mod assistance;
#[cfg(feature = "sound")]
pub mod audio;
#[cfg(feature = "audio-endpoints")]
pub mod audio_endpoints;
#[cfg(all(feature = "gateway", feature = "entra-auth"))]
pub mod avd;
// Its helpers are public only for the shared integration tests.
#[cfg(all(feature = "avd-directstream", feature = "__test"))]
#[doc(hidden)]
pub mod avd_directstream;
#[cfg(all(feature = "avd-directstream", not(feature = "__test")))]
mod avd_directstream;
// Its helpers are public only for the shared integration tests.
#[cfg(all(feature = "avd-nano", feature = "__test"))]
#[doc(hidden)]
pub mod avd_nano;
#[cfg(all(feature = "avd-nano", not(feature = "__test")))]
mod avd_nano;
#[cfg(feature = "nano-side")]
pub mod avd_nano_side;
pub mod bitmap_dump;
#[cfg(feature = "camera")]
pub mod camera;
#[cfg(feature = "cloud")]
pub mod cloud;
#[cfg(feature = "w365")]
pub mod cloud_pc_policy;
pub mod config;
#[cfg(feature = "dsgfx")]
pub mod dsgfx;
#[cfg(all(windows, feature = "easy-print"))]
mod easy_print;
pub mod egfx_cache;
#[cfg(feature = "entra-auth")]
pub mod entra;
#[cfg(any(feature = "video", feature = "teams-webrtc"))]
mod geometry;
pub mod h264;
#[cfg(windows)]
mod hvsocket;
#[cfg(feature = "entra-auth")]
pub mod interactive_entra;
#[cfg(any(feature = "tsmf", feature = "mmr"))]
pub mod media_redirection;
#[cfg(feature = "multipoint")]
pub mod multipoint;
#[cfg(feature = "nano")]
pub mod nano_bridge;

// Only the interactive Entra tests use rstest.
#[cfg(all(test, not(feature = "entra-auth")))]
use rstest as _;
pub mod output_channel;
#[cfg(feature = "pnp")]
pub mod pnp;
#[cfg(feature = "parallel-graphics")]
mod progressive;
pub use ironrdp_rail::client as rail;
#[cfg(feature = "rail-dvc")]
mod rail_dvc;
pub mod rdp;
#[cfg(feature = "rdsext")]
pub mod rdsext;
#[cfg(feature = "rdsredir")]
pub mod rdsredir;
#[cfg(any(feature = "teams-webrtc", feature = "teams-webview", feature = "teams-slimcore"))]
pub mod teams;
#[cfg(feature = "telemetry")]
pub mod telemetry;
#[cfg(feature = "text-input")]
mod text_input;
#[cfg(feature = "twain")]
mod twain;
#[cfg(feature = "video")]
pub mod video;
#[cfg(all(windows, feature = "wslg"))]
mod wslg;

/// The tile executor the client installs on the graphics channel.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_executor() -> Box<dyn ironrdp_graphics::progressive::TileExecutor> {
    Box::new(progressive::TileWorkers)
}

/// Count tile jobs offered to the shared pool on this thread, including its serial fallback.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_jobs() -> usize {
    progressive::SHARED_JOBS.get()
}

/// Count successful uncontended tile leases on the current thread.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_leases() -> usize {
    progressive::LEASES.get()
}

/// Start the production pool for an explicit CPU budget and report its worker count.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_worker_count(cores: usize) -> Result<usize, rayon_core::ThreadPoolBuildError> {
    Ok(progressive::build_pool(cores)?.map_or(0, |pool| pool.current_num_threads()))
}

/// Hold the tile workers as a session decoding a batch would.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_hold_progressive_workers() -> impl Drop {
    progressive::hold_workers()
}

/// Observe completed tile jobs on an isolated pool with one worker.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_threads(
    after_tile: impl Fn() + Send + Sync + 'static,
) -> Box<dyn ironrdp_graphics::progressive::TileExecutor> {
    progressive::with_hooks(|| Ok(()), after_tile)
}

/// Exercise worker startup on a pool isolated from other sessions.
#[cfg(all(feature = "parallel-graphics", feature = "__test"))]
#[doc(hidden)]
pub fn __test_progressive_start(
    before_start: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
) -> Box<dyn ironrdp_graphics::progressive::TileExecutor> {
    progressive::with_hooks(before_start, || {})
}

/// The error the session ends with after reading a frame failed with `error`: `Ok` when it reconnects, if it can.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_read_frame_failure(
    error: std::io::Error,
) -> Result<ironrdp_session::SessionError, ironrdp_session::SessionError> {
    rdp::ReadFailure::of(&error).end("read frame", error)
}

/// The error the session ends with after a step of the deactivation-reactivation sequence failed with `error`: `Ok`
/// when it reconnects, if it can.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_reactivation_step_failure(
    error: ironrdp_connector::ConnectorError,
) -> Result<ironrdp_session::SessionError, ironrdp_session::SessionError> {
    rdp::ReadFailure::in_chain(&error).end("read deactivation-reactivation sequence step", error)
}

/// The error the session ends with after a transport failure `error`, such as a failed write: `Ok` when it
/// reconnects, if it can.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_transport_failure(
    error: ironrdp_session::SessionError,
) -> Result<ironrdp_session::SessionError, ironrdp_session::SessionError> {
    rdp::transport_failure_end(error)
}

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

/// Reads the ShellExecute redirection rules of a broker's `shellExecuteRedirectionClientSettings` object.
#[cfg(all(
    feature = "__test",
    feature = "rdsredir",
    feature = "gateway",
    feature = "entra-auth"
))]
#[doc(hidden)]
pub fn __test_broker_allow_list(settings: &serde_json::Value) -> Vec<String> {
    rdsredir::broker_allow_list(settings)
}

/// Registers the geometry tracking channel on `drdynvc` as a session with Teams WebRTC redirection does: `tracked`
/// receives the mappings as they place Teams video elements, and each of `observers` sees every mapping change.
#[cfg(all(feature = "__test", feature = "teams-webrtc"))]
#[doc(hidden)]
pub fn __test_attach_geometry(
    drdynvc: ironrdp_dvc::DrdynvcClient,
    tracked: Option<teams::VideoGeometry>,
    observers: Vec<ironrdp_rdpegt::GeometryObserver>,
) -> ironrdp_dvc::DrdynvcClient {
    let hub = geometry::GeometryHub::default();
    if let Some(tracked) = tracked {
        hub.subscribe(teams::geometry_subscriber(tracked));
    }
    for observer in observers {
        hub.subscribe(observer);
    }
    hub.attach(drdynvc)
}

/// The renderer a session with Teams WebRTC redirection hands the video of its elements to, which forwards it to
/// `output` as [`rdp::RdpOutputEvent::TeamsVideo`] events.
#[cfg(all(feature = "__test", feature = "teams-webrtc"))]
#[doc(hidden)]
pub fn __test_teams_video_renderer(
    output: output_channel::OutputEventSender,
) -> std::sync::Arc<dyn teams::VideoRenderer> {
    teams::video_renderer(&output)
}

/// Queues the messages for the engine events of a TSMF poll as the session loop does, and returns the queue.
#[cfg(all(feature = "__test", feature = "tsmf"))]
#[doc(hidden)]
pub fn __test_queue_tsmf_events(
    session: ironrdp_rdpev::TsmfSession,
    player: ironrdp_rdpev_native::tsmf::TsmfPlayer,
    events: Vec<ironrdp_rdpev_native::engine::EngineEvent<ironrdp_rdpev::pdu::Guid>>,
) -> ironrdp_rdpev::PendingMessages {
    media_redirection::__test_queue_tsmf_events(session, player, events)
}

/// Creates the processor of each opening of the multimedia redirection channel as the session does, on `backend`
/// without audio, with the player of its renderers.
#[cfg(all(feature = "__test", feature = "mmr"))]
#[doc(hidden)]
pub fn __test_mmr_channels(
    backend: std::sync::Arc<dyn ironrdp_rdpev_native::engine::DecoderBackend>,
) -> impl FnMut() -> (Box<dyn ironrdp_dvc::DvcProcessor>, ironrdp_rdpev_native::mmr::MmrPlayer) {
    let mut channels = media_redirection::mmr::channels(backend, None);
    move || {
        let channel = channels();
        let player = channel.player.clone();
        (Box::new(channel), player)
    }
}

/// Returns the IDs in the set of open multimedia redirection channels that the session loop polls, as the processor
/// of one opening of the channel keeps it with the others, or `None` when `channel` is not such a processor.
#[cfg(all(feature = "__test", feature = "mmr"))]
#[doc(hidden)]
pub fn __test_mmr_open_channels(channel: &dyn ironrdp_dvc::DvcProcessor) -> Option<Vec<u32>> {
    let channel = ironrdp_core::AsAny::as_any(channel).downcast_ref::<media_redirection::mmr::MmrChannel>()?;
    let open = channel.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(open.iter().copied().collect())
}

/// Runs the session loop's media step for one multimedia redirection channel on a 10 by 10 desktop: shows what is due
/// at `now` and moves the requests that wait into `dvc_batch` when it holds no messages.
///
/// Returns whether `dvc_batch` now holds them, or `None` when `channel` is not a multimedia redirection channel.
#[cfg(all(feature = "__test", feature = "mmr"))]
#[doc(hidden)]
pub fn __test_mmr_present(
    channel: &mut dyn ironrdp_dvc::DvcProcessor,
    now: std::time::Instant,
    dvc_batch: &mut Option<ironrdp_dvc::DvcMessageBatch>,
) -> Option<bool> {
    let channel = ironrdp_core::AsAny::as_any_mut(channel).downcast_mut::<media_redirection::mmr::MmrChannel>()?;
    Some(media_redirection::mmr::present(channel, now, 10, 10, dvc_batch).1)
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

/// Builds the connector with `input_sender` and returns the effective volume mode and control handle attached to its playback backend.
#[cfg(all(feature = "__test", feature = "sound"))]
#[doc(hidden)]
pub fn __test_build_connector_playback(
    config: &config::Config,
    input_sender: &rdp::RdpInputSender,
) -> ironrdp_connector::ConnectorResult<(
    ironrdp_connector::ClientConnector,
    Option<(audio::VolumeMode, audio::PlaybackControl)>,
)> {
    rdp::__test_build_connector_playback(config, input_sender)
}

/// Builds the connector as [`__test_build_connector`] does, with `rdpdr_factory` building the RDPDR backends.
#[cfg(all(feature = "__test", feature = "rdpdr"))]
#[doc(hidden)]
pub fn __test_build_connector_with_rdpdr(
    config: &config::Config,
    rdpdr_factory: Box<dyn ironrdp_rdpdr::RdpdrBackendFactory + Send>,
) -> ironrdp_connector::ConnectorResult<ironrdp_connector::ClientConnector> {
    rdp::__test_build_connector_with_rdpdr(config, rdpdr_factory)
}

/// Builds the connector as [`__test_build_connector`] does, with `cliprdr_factory` building the clipboard backends.
#[cfg(all(feature = "__test", feature = "clipboard"))]
#[doc(hidden)]
pub fn __test_build_connector_with_clipboard(
    config: &config::Config,
    cliprdr_factory: Box<dyn ironrdp_cliprdr::backend::CliprdrBackendFactory + Send>,
) -> ironrdp_connector::ConnectorResult<ironrdp_connector::ClientConnector> {
    rdp::__test_build_connector_with_clipboard(config, None, cliprdr_factory)
}

/// Sends a clipboard backend message as the active session does and returns the dynamic channel batch, if any, and the stage outputs.
#[cfg(all(feature = "__test", feature = "clipboard"))]
#[doc(hidden)]
pub fn __test_process_clipboard_message(
    active_stage: &mut ironrdp_session::ActiveStage,
    message: ironrdp_cliprdr::backend::ClipboardMessage,
) -> ironrdp_session::SessionResult<(
    Option<ironrdp_dvc::DvcMessageBatch>,
    Vec<ironrdp_session::ActiveStageOutput>,
)> {
    rdp::__test_process_clipboard_message(active_stage, message)
}

/// Sends a RAIL input event as the active session does and returns the dynamic channel batch, if any, and the stage outputs.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_process_rail_input(
    active_stage: &mut ironrdp_session::ActiveStage,
    event: rail::RailInputEvent,
) -> (
    Option<ironrdp_dvc::DvcMessageBatch>,
    Vec<ironrdp_session::ActiveStageOutput>,
) {
    rdp::__test_process_rail_input(active_stage, event)
}

/// Hands what the RAIL dynamic channel received to the RAIL processor, as the active session does after each
/// iteration, and returns the dynamic channel batch, if any, and the stage outputs.
#[cfg(all(feature = "__test", feature = "rail-dvc"))]
#[doc(hidden)]
pub fn __test_pump_rail_dvc(
    active_stage: &mut ironrdp_session::ActiveStage,
) -> ironrdp_session::SessionResult<(
    Option<ironrdp_dvc::DvcMessageBatch>,
    Vec<ironrdp_session::ActiveStageOutput>,
)> {
    let mut outputs = Vec::new();
    let mut dvc_batch = None;
    // With no batch before them, tunneled answers take `dvc_batch`, so nothing goes to the second list.
    svc_transport::push(
        rail_dvc::pump(active_stage)?,
        &mut outputs,
        &mut dvc_batch,
        &mut Vec::new(),
    );
    Ok((dvc_batch, outputs))
}

/// Processes RAIL desktop synchronization orders as the active session does and returns the dynamic channel batch,
/// if any, and the stage outputs.
#[cfg(all(feature = "__test", feature = "rail-dvc"))]
#[doc(hidden)]
pub fn __test_rail_desktop_orders(
    active_stage: &mut ironrdp_session::ActiveStage,
    orders: Vec<ironrdp_pdu::window::WindowingOrder>,
) -> ironrdp_session::SessionResult<(
    Option<ironrdp_dvc::DvcMessageBatch>,
    Vec<ironrdp_session::ActiveStageOutput>,
)> {
    rdp::__test_rail_desktop_orders(active_stage, orders)
}

/// An input channel whose queue of ordered protocol events, which Remote Assistance control requests use, stays open.
#[cfg(feature = "__test")]
#[doc(hidden)]
pub fn __test_ordered_input_channel() -> (
    rdp::RdpInputSender,
    tokio::sync::mpsc::UnboundedReceiver<rdp::RdpInputEvent>,
) {
    rdp::__test_ordered_input_channel()
}

/// Creates the processor of one TWAIN channel instance with the handler `make_handler` builds around its responder,
/// and returns it with the receiver of the input events the responder queues for the session.
#[cfg(all(feature = "__test", feature = "twain"))]
#[doc(hidden)]
pub fn __test_twain_channel(
    make_handler: impl FnOnce(ironrdp_rdptwain_native::TwainResponder) -> Box<dyn ironrdp_rdptwain::TwainHandler>,
) -> (
    Box<dyn ironrdp_dvc::DvcProcessor>,
    tokio::sync::mpsc::Receiver<rdp::RdpInputEvent>,
) {
    rdp::__test_twain_channel(make_handler)
}

/// Opens the TCP connection to a Remote Assistance novice as the client does, racing `addresses`.
#[cfg(all(feature = "__test", feature = "remote-assistance"))]
#[doc(hidden)]
pub async fn __test_connect_remote_assistance(
    addresses: &[assistance::MachineAddress],
    attempt_timeout: Option<core::time::Duration>,
) -> ironrdp_connector::ConnectorResult<tokio::net::TcpStream> {
    rdp::__test_connect_remote_assistance(addresses, attempt_timeout).await
}

/// Sends a Remote Assistance control request as the active session does and returns the stage outputs.
#[cfg(all(feature = "__test", feature = "remote-assistance"))]
#[doc(hidden)]
pub fn __test_remote_assistance_control(
    active_stage: &mut ironrdp_session::ActiveStage,
    interact: bool,
) -> ironrdp_session::SessionResult<Vec<ironrdp_session::ActiveStageOutput>> {
    rdp::__test_remote_assistance_control(active_stage, interact)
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
mod svc_transport;
#[cfg(not(feature = "__test"))]
#[expect(
    unreachable_pub,
    reason = "items are pub for the integration test suite under the __test feature"
)]
mod timezone;
#[cfg(feature = "__test")]
#[doc(hidden)]
pub mod timezone;

#[cfg(feature = "usb")]
mod urbdrc;

mod ws;
