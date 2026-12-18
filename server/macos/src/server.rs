//! Wires the controller into an `RdpServer`.

use core::net::SocketAddr;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

use anyhow::Context as _;
use ironrdp_acceptor::RemoteAppCapabilities;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_graphics::zgfx::CompressionMode;
use ironrdp_pdu::rdp::capability_sets::{Rail, RailSupportLevel, WindowList, WindowSupportLevel};
use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_server::{
    ConnectionHandler, ConnectionInfo, ConnectionPolicy, Credentials, DesktopSize, DisplayContext, GfxContext,
    GfxDvcBridge, GfxServerFactory, GfxServerHandle, KeyboardEvent, MouseEvent, PostConnectionAction, RdpServer,
    RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerError, ServerErrorExt as _,
    ServerErrorKind, ServerEvent, ServerEventSender, ServerResult, TlsIdentityCtx,
};
use objc2::rc::autoreleasepool;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{info, warn};

use crate::config::{self, Action, Config, HELP};
use crate::controller::{ConnectionEnd, Controller, ControllerEvent, current_generation};
use crate::desktop::Desktop;
use crate::geometry::{Layout, MAX_DIMENSION, MAX_MONITORS};
use crate::native::{self, Permissions};
use crate::rail::RailFactory;

const CONTROLLER_QUEUE: usize = 256;
const CHANNEL_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "usage text and the permission report are command-line output"
)]
pub(crate) fn main() -> anyhow::Result<()> {
    let action = match config::parse() {
        Ok(action) => action,
        Err(error) => {
            eprint!("{HELP}");
            return Err(error);
        }
    };
    match action {
        Action::Help => {
            print!("{HELP}");
            Ok(())
        }
        Action::CheckPermissions => {
            let permissions = Permissions::query();
            println!(
                "{{\"screen_capture\":{},\"accessibility\":{},\"post_events\":{}}}",
                permissions.screen_capture, permissions.accessibility, permissions.post_events
            );
            Ok(())
        }
        Action::Serve(config) => {
            init_logging();
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("build runtime")?
                .block_on(serve(config))
        }
    }
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::builder()
        .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
        .with_env_var("IRONRDP_LOG")
        .from_env_lossy();
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .init();
}

async fn serve(config: Config) -> anyhow::Result<()> {
    anyhow::ensure!(
        native::console_active(),
        "server requires an active console login as a non-root user"
    );
    let permissions = Permissions::query();
    info!(?permissions, "macOS privacy permissions");
    if config.desktop.is_some() {
        anyhow::ensure!(
            permissions.screen_capture && permissions.control_allowed(),
            "desktop sharing requires Screen Recording, Accessibility and event posting permissions"
        );
    }
    if !permissions.screen_capture {
        warn!("Screen Recording is not granted; native applications cannot be published");
    }
    if !permissions.control_allowed() {
        warn!("Accessibility is not granted; input and window control will fail");
    }

    let identity = TlsIdentityCtx::init_from_paths(&config.cert, &config.key).context("load TLS identity")?;
    let acceptor = identity.make_acceptor().context("build TLS acceptor")?;
    let credentials = Credentials {
        username: config.username.clone(),
        password: config.password.clone(),
        domain: None,
    };
    let bind = config.bind;
    let config = Arc::new(config);

    let local = tokio::task::LocalSet::new();
    let builder = RdpServer::builder()
        .with_addr(bind)
        .with_hybrid(acceptor, identity.pub_key);
    let builder = if let Some(options) = config.desktop {
        let mut desktop = Desktop::new(options)?;
        info!(%bind, size = ?desktop.size().await, cursor = options.show_cursor, "Serving desktop");
        builder
            .with_input_handler(desktop.clone())
            .with_display_handler(desktop.clone())
            .with_connection_handler(Some(Box::new(desktop)))
    } else {
        let (width, height) = native::main_display_size();
        let size = DesktopSize { width, height };
        let (tx, rx) = mpsc::channel(CONTROLLER_QUEUE);
        let (end, ended) = watch::channel(None);
        let controller = Controller::new(Arc::clone(&config), tx.clone(), native::console_active);
        let graphics = Gfx(tx.clone(), controller.gfx_handler.clone());
        local.spawn_local(controller.run(rx, ended));
        info!(%bind, width, height, aliases = ?config.publications.keys().collect::<Vec<_>>(), "Serving RemoteApp");
        builder
            .with_input_handler(Input(tx.clone(), end.clone()))
            .with_display_handler(Display {
                tx: tx.clone(),
                size,
                end: end.clone(),
            })
            .with_honor_client_monitor_layout(true)
            .with_honor_client_desktop_size(Some(DesktopSize {
                width: MAX_DIMENSION,
                height: MAX_DIMENSION,
            }))
            .with_remote_app(Some(remote_app_capabilities(config.client_keyboard_layout)))
            .with_static_channel_factory(Box::new(RailFactory { controller: tx.clone() }))
            .with_gfx_factory(Some(Box::new(graphics)))
            .with_connection_handler(Some(Box::new(Connections { end, tx })))
    };
    let builder = if config.clipboard_text || config.clipboard_rich || config.clipboard_files {
        let clipboard = crate::clipboard::Factory::new(&config);
        info!(
            text = config.clipboard_text || config.clipboard_rich,
            rich = config.clipboard_rich,
            files = config.clipboard_files,
            "Sharing the console user's clipboard"
        );
        builder
            .with_max_static_channel_message_size(clipboard.max_message_size())
            .with_cliprdr_factory(Some(Box::new(clipboard)))
    } else {
        builder
    };
    let mut server = builder.with_connection_policy(ConnectionPolicy::Reject).build();
    server.set_credentials(Some(credentials));

    // Tokio has no AppKit event loop to drain temporary objects from window and application lookups.
    // Limit the pool to one poll so it never spans a suspension.
    let mut running = core::pin::pin!(local.run_until(server.run()));
    core::future::poll_fn(|cx| autoreleasepool(|_| running.as_mut().poll(cx)))
        .await
        .context("RDP server failed")
}

fn remote_app_capabilities(client_keyboard_layout: bool) -> RemoteAppCapabilities {
    let mut support_level = RailSupportLevel::SUPPORTED
        | RailSupportLevel::HANDSHAKE_EX_SUPPORTED
        | RailSupportLevel::SHELL_INTEGRATION_SUPPORTED
        | RailSupportLevel::HIDE_MINIMIZED_APPS_SUPPORTED
        | RailSupportLevel::WINDOW_CLOAKING_SUPPORTED;
    support_level.set(RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED, client_keyboard_layout);
    RemoteAppCapabilities {
        rail: Rail { support_level },
        window_list: WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            // UNTESTED: mstsc rejects even uncached icons with zero cache capacity.
            // Check a native app with both icon sizes in mstsc when changing these limits.
            num_icon_caches: 3,
            num_icon_cache_entries: 12,
        },
    }
}

pub(crate) struct Input(
    pub(crate) mpsc::Sender<ControllerEvent>,
    pub(crate) watch::Sender<Option<ConnectionEnd>>,
);

impl Input {
    fn send(&self, event: ControllerEvent) {
        if let Err(error) = self.0.try_send(event) {
            match error.into_inner() {
                ControllerEvent::Keyboard(KeyboardEvent::Released { .. } | KeyboardEvent::UnicodeReleased(_))
                | ControllerEvent::Mouse(MouseEvent::Button { pressed: false, .. }, _) => {
                    warn!("Controller missed an input release; disconnecting the client");
                    self.1
                        .send_replace(Some(ConnectionEnd::LostRelease(current_generation())));
                }
                _ => warn!("Controller is backlogged; dropping input"),
            }
        }
    }
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        self.send(ControllerEvent::Keyboard(event));
    }

    fn mouse(&mut self, event: MouseEvent) {
        self.send(ControllerEvent::Mouse(event, tokio::time::Instant::now()));
    }
}

struct Display {
    tx: mpsc::Sender<ControllerEvent>,
    size: DesktopSize,
    end: watch::Sender<Option<ConnectionEnd>>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        // mstsc clips its reported work area to the negotiated desktop, even for individual windows.
        if 200 <= client_size.width && 200 <= client_size.height {
            self.size = DesktopSize {
                width: client_size.width.min(MAX_DIMENSION),
                height: client_size.height.min(MAX_DIMENSION),
            };
        }
        self.size
    }

    async fn monitor_count(&mut self) -> u32 {
        MAX_MONITORS
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        let generation = current_generation();
        if self
            .tx
            .try_send(ControllerEvent::Layout {
                generation,
                request: layout,
            })
            .is_err()
        {
            warn!("Controller missed a display change; disconnecting the client");
            self.end.send_replace(Some(ConnectionEnd::LostRelease(generation)));
        }
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let Some(handle) = ctx.gfx_handle else {
            warn!("Rejecting a client without the graphics pipeline");
            return Err(ServerError::new(
                "graphics pipeline required",
                ServerErrorKind::ErrorInfo(ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::ServerDeniedConnection,
                )),
            ));
        };
        handle
            .lock()
            .expect("graphics pipeline lock poisoned")
            .set_output_dimensions(self.size.width, self.size.height);
        let (pointer, updates) = watch::channel(None);
        let (resize, sizes) = watch::channel(self.size);
        self.tx
            .send(ControllerEvent::Graphics {
                generation: current_generation(),
                handle,
                resize,
                pointer: (ctx.pointer_cache_size != 0).then_some(pointer),
                deadline: tokio::time::Instant::now() + CHANNEL_STARTUP_TIMEOUT,
            })
            .await
            .map_err(|_| ServerError::reason("display", "controller stopped"))?;
        Ok(Box::new(DisplayUpdates {
            pointer: updates,
            sizes,
        }))
    }
}

/// RemoteApp windows arrive through graphics pipeline surfaces, never as desktop bitmaps.
struct DisplayUpdates {
    pointer: watch::Receiver<Option<ironrdp_server::RGBAPointer>>,
    sizes: watch::Receiver<DesktopSize>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for DisplayUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<ironrdp_server::DisplayUpdate>> {
        use ironrdp_server::DisplayUpdate;
        tokio::select! {
            Ok(()) = self.sizes.changed() => Ok(Some(DisplayUpdate::GraphicsResize(*self.sizes.borrow_and_update()))),
            Ok(()) = self.pointer.changed() => Ok(Some(match self.pointer.borrow_and_update().clone() {
                Some(shape) => DisplayUpdate::RGBAPointer(shape),
                None => DisplayUpdate::DefaultPointer,
            })),
            else => core::future::pending().await,
        }
    }
}

struct Gfx(mpsc::Sender<ControllerEvent>, GfxHandler);

impl ServerEventSender for Gfx {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if self.0.try_send(ControllerEvent::ServerEvents(sender)).is_err() {
            warn!("Controller did not receive the server event sender");
        }
    }
}

impl GfxServerFactory for Gfx {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(self.1.clone())
    }

    fn build_server_with_handle(&self, _ctx: GfxContext) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        // ZGFX Auto skips H.264 PDUs automatically while compressing non-H.264 graphics PDUs.
        let server = Arc::new(std::sync::Mutex::new(GraphicsPipelineServer::with_compression(
            Box::new(self.1.clone()),
            CompressionMode::Auto,
        )));
        Some((GfxDvcBridge::new(Arc::clone(&server)), server))
    }
}

#[derive(Clone, Default)]
pub(crate) struct GfxHandler {
    epoch: Arc<AtomicU64>,
    ready: Arc<Notify>,
}

impl GfxHandler {
    pub(crate) fn new(ready: Arc<Notify>) -> Self {
        Self {
            epoch: Arc::default(),
            ready,
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        info!(?pdu, "EGFX client capabilities advertised");
        self.epoch.fetch_add(1, Ordering::Release);
        self.ready.notify_one();
    }

    fn on_close(&mut self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.ready.notify_one();
    }

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        info!(?negotiated, "Graphics pipeline ready");
        self.ready.notify_one();
    }

    fn on_frame_ack(&mut self, _frame_id: u32, _queue_depth: u32, _total_frames_decoded: u32) {
        self.ready.notify_one();
    }

    fn max_frames_in_flight(&self) -> u32 {
        crate::controller::MAX_STRIPS_PER_BATCH
    }
}

struct Connections {
    end: watch::Sender<Option<ConnectionEnd>>,
    tx: mpsc::Sender<ControllerEvent>,
}

impl ConnectionHandler for Connections {
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        info!(
            size = ?info.client_desktop_size,
            desktop_scale = ?info.desktop_scale_factor,
            device_scale = ?info.device_scale_factor,
            monitors = ?info.client_monitors,
            attributes = ?info.client_monitors_ex,
            "RemoteApp client display"
        );
        let generation = current_generation();
        if self
            .tx
            .try_send(ControllerEvent::Client {
                generation,
                klid: info.keyboard_layout,
                layout: Layout::initial(info),
            })
            .is_err()
        {
            warn!("Controller missed the client layout; disconnecting the client");
            self.end.send_replace(Some(ConnectionEnd::LostRelease(generation)));
        }
    }

    fn on_client_info(&mut self, flags: ClientInfoFlags) -> ServerResult<()> {
        if !flags.contains(ClientInfoFlags::RAIL | ClientInfoFlags::HIDEF_RAIL_SUPPORTED) {
            return Err(ServerError::reason("client info", "Enhanced RemoteApp required"));
        }
        Ok(())
    }

    fn on_remote_app_capabilities(&mut self, capabilities: Option<&RemoteAppCapabilities>) -> ServerResult<()> {
        let Some(caps) = capabilities.filter(|caps| caps.window_list.support_level == WindowSupportLevel::SupportedEx)
        else {
            warn!("Rejecting a client without extended RemoteApp window support");
            return Err(ServerError::new(
                "extended RemoteApp window support required",
                ServerErrorKind::ErrorInfo(ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::ServerDeniedConnection,
                )),
            ));
        };

        if !native::console_active() {
            return Err(ServerError::new(
                "server user does not own the active console",
                ServerErrorKind::ErrorInfo(ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::ServerDeniedConnection,
                )),
            ));
        }
        self.tx
            .try_send(ControllerEvent::Capabilities {
                generation: current_generation(),
                rail: caps.rail.support_level,
            })
            .map_err(|_| ServerError::reason("RemoteApp", "could not deliver client capabilities"))
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&ServerError>,
    ) -> PostConnectionAction {
        info!(%peer, ?duration, error = error.map(ToString::to_string), "Connection ended");
        self.end
            .send_replace(Some(ConnectionEnd::Disconnected(current_generation())));
        PostConnectionAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1 Info Packet and MS-RDPERP §3.3.5.1.3 Processing Client Info PDU
    #[test]
    fn enhanced_only_server_requires_both_client_info_flags() {
        let (tx, _rx) = watch::channel(None);
        let mut handler = Connections {
            end: tx,
            tx: mpsc::channel(1).0,
        };
        assert!(handler.on_client_info(ClientInfoFlags::RAIL).is_err());
        assert!(handler.on_client_info(ClientInfoFlags::HIDEF_RAIL_SUPPORTED).is_err());
        handler
            .on_client_info(ClientInfoFlags::RAIL | ClientInfoFlags::HIDEF_RAIL_SUPPORTED)
            .unwrap();
    }

    // oracle: spec MS-RDPERP §2.2.1.3.1.2.1 New or Existing Window (ClientAreaWidth and ClientAreaHeight)
    #[test]
    fn client_area_orders_require_extended_window_support() {
        let (tx, _rx) = watch::channel(None);
        let mut handler = Connections {
            end: tx,
            tx: mpsc::channel(1).0,
        };
        let mut caps = remote_app_capabilities(false);
        caps.window_list.support_level = WindowSupportLevel::Supported;
        assert!(handler.on_remote_app_capabilities(Some(&caps)).is_err());
    }
}
