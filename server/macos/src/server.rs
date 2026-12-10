//! Wires the controller into an `RdpServer`.

use core::net::SocketAddr;
use core::time::Duration;
use std::sync::Arc;

use anyhow::Context as _;
use ironrdp_acceptor::RemoteAppCapabilities;
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::GraphicsPipelineHandler;
use ironrdp_pdu::rdp::capability_sets::{Rail, RailSupportLevel, WindowList, WindowSupportLevel};
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_server::{
    ConnectionHandler, ConnectionPolicy, Credentials, DesktopSize, DisplayContext, GfxContext, GfxServerFactory,
    KeyboardEvent, MouseEvent, PostConnectionAction, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates,
    RdpServerInputHandler, ServerError, ServerErrorExt as _, ServerErrorKind, ServerEvent, ServerEventSender,
    ServerResult, TlsIdentityCtx,
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::{self, Action, Config, HELP};
use crate::controller::{Controller, ControllerEvent, current_generation};
use crate::native::{self, Permissions};
use crate::rail::RailFactory;

const CONTROLLER_QUEUE: usize = 256;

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
            tokio::runtime::Builder::new_current_thread()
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
    let permissions = Permissions::query();
    info!(?permissions, "macOS privacy permissions");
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

    let (tx, rx) = mpsc::channel(CONTROLLER_QUEUE);
    let controller = Controller::new(Arc::clone(&config), tx.clone());
    let local = tokio::task::LocalSet::new();
    local.spawn_local(controller.run(rx));

    let (width, height) = native::main_display_size();
    let mut server = RdpServer::builder()
        .with_addr(bind)
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(Input(tx.clone()))
        .with_display_handler(Display {
            tx: tx.clone(),
            size: DesktopSize { width, height },
        })
        .with_remote_app(Some(remote_app_capabilities()))
        .with_static_channel_factory(Box::new(RailFactory { controller: tx.clone() }))
        .with_gfx_factory(Some(Box::new(Gfx(tx.clone()))))
        .with_connection_handler(Some(Box::new(Connections(tx))))
        .with_connection_policy(ConnectionPolicy::Reject)
        .build();
    server.set_credentials(Some(credentials));

    info!(%bind, width, height, aliases = ?config.publications.keys().collect::<Vec<_>>(), "Serving RemoteApp");
    local
        .run_until(async move { server.run().await })
        .await
        .context("RDP server failed")
}

fn remote_app_capabilities() -> RemoteAppCapabilities {
    RemoteAppCapabilities {
        rail: Rail {
            support_level: RailSupportLevel::SUPPORTED | RailSupportLevel::HANDSHAKE_EX_SUPPORTED,
        },
        window_list: WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: 0,
            num_icon_cache_entries: 0,
        },
    }
}

struct Input(mpsc::Sender<ControllerEvent>);

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        if self.0.try_send(ControllerEvent::Keyboard(event)).is_err() {
            warn!("Controller is backlogged; dropping keyboard input");
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        if self.0.try_send(ControllerEvent::Mouse(event)).is_err() {
            warn!("Controller is backlogged; dropping mouse input");
        }
    }
}

struct Display {
    tx: mpsc::Sender<ControllerEvent>,
    size: DesktopSize,
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        if ctx.gfx_handle.is_none() {
            warn!("Rejecting a client without the graphics pipeline");
            return Err(ServerError::new(
                "graphics pipeline required",
                ServerErrorKind::ErrorInfo(ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::ServerDeniedConnection,
                )),
            ));
        }
        self.tx
            .send(ControllerEvent::Graphics {
                generation: current_generation(),
                handle: ctx.gfx_handle,
            })
            .await
            .map_err(|_| ServerError::reason("display", "controller stopped"))?;
        Ok(Box::new(NoDesktopUpdates))
    }
}

/// RemoteApp windows arrive through graphics pipeline surfaces, never as desktop bitmaps.
struct NoDesktopUpdates;

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for NoDesktopUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<ironrdp_server::DisplayUpdate>> {
        core::future::pending().await
    }
}

struct Gfx(mpsc::Sender<ControllerEvent>);

impl ServerEventSender for Gfx {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if self.0.try_send(ControllerEvent::ServerEvents(sender)).is_err() {
            warn!("Controller did not receive the server event sender");
        }
    }
}

impl GfxServerFactory for Gfx {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(GfxHandler)
    }
}

struct GfxHandler;

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        info!(?negotiated, "Graphics pipeline ready");
    }

    fn max_frames_in_flight(&self) -> u32 {
        // Each uncompressed window strip is its own frame.
        32
    }
}

struct Connections(mpsc::Sender<ControllerEvent>);

impl ConnectionHandler for Connections {
    fn on_remote_app_capabilities(&mut self, capabilities: Option<&RemoteAppCapabilities>) -> ServerResult<()> {
        if capabilities.is_none() {
            warn!("Rejecting a client that did not negotiate RemoteApp");
            return Err(ServerError::new(
                "RemoteApp required",
                ServerErrorKind::ErrorInfo(ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::ServerDeniedConnection,
                )),
            ));
        }
        Ok(())
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&ServerError>,
    ) -> PostConnectionAction {
        info!(%peer, ?duration, error = error.map(ToString::to_string), "Connection ended");
        if self
            .0
            .try_send(ControllerEvent::Disconnected {
                generation: current_generation(),
            })
            .is_err()
        {
            warn!("Controller did not receive the disconnect");
        }
        PostConnectionAction::Continue
    }
}
