use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, ConnectionInfo, ConnectionPolicy, DesktopSize, DisplayContext, DisplayUpdate,
    KeyboardEvent, MouseEvent, PenEventPdu, PixelFormat, PostConnectionAction, RdpInputProtocolVersion, RdpServer,
    RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, RdpeiHandler, RdpeiServer, RdpeiServerFactory,
    ScReadyFeatures, ServerError, ServerEvent, ServerEventSender, ServerResult, TouchEventPdu,
};
use tokio::sync::watch;
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::audio::AudioInput;
use crate::camera::CameraInput;
use crate::clipboard::Clipboard;
use crate::cursor::CursorShape;
use crate::damage::Rect;
use crate::download::runtime::Downloads;
use crate::egfx::{EgfxOutput, EgfxPresenter};
use crate::frames::{Consumer, FrameStore};
use crate::location::{LocationInput, SessionViewConfig, base_zoom_for_scale};
use crate::pointer::Pointer;
use crate::print::runtime::Printers;
use crate::prompt_channel::PromptChannel;
use crate::pump::Pump;
use crate::sound::AudioOutput;
use crate::upload::runtime::{Uploads, router};
use crate::webauthn::WebAuthnInput;

/// The desktop's size, sent each time the browser thread publishes a change to the frame store.
#[derive(Clone, Copy)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
}

pub struct DisplayOutput {
    pub frames: watch::Receiver<Frame>,
    pub store: Arc<FrameStore>,
    pub cursors: watch::Receiver<CursorShape>,
    /// Wakes the browser thread for each queued command.
    pub pump: Arc<Pump>,
}

pub enum Command {
    Keyboard(KeyboardEvent),
    Mouse(MouseEvent),
    Touch(TouchEventPdu),
    Pen(PenEventPdu),
    CancelTouches,
    Resize(u16, u16),
    Reset(mpsc::SyncSender<()>),
}

#[derive(Clone)]
pub(crate) struct ChannelGuard {
    active: Arc<AtomicBool>,
    connection: Arc<AtomicBool>,
}

impl ChannelGuard {
    pub(crate) fn new(connection: &Arc<AtomicBool>) -> Self {
        Self {
            active: Arc::new(AtomicBool::new(true)),
            connection: Arc::clone(connection),
        }
    }

    pub(crate) fn invalidate(&self) {
        self.active.store(false, Ordering::Release);
    }

    pub(crate) fn is_current(&self) -> bool {
        self.active.load(Ordering::Acquire) && self.connection.load(Ordering::Acquire)
    }

    pub(crate) fn is_same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.active, &other.active)
    }

    pub(crate) fn close(&self, channel_id: u32) -> ServerEvent {
        let guard = self.clone();
        ServerEvent::CloseDynamicChannel {
            channel_id,
            is_current: Box::new(move || guard.is_current()),
        }
    }
}

pub struct Runtime {
    reactor: tokio::runtime::Runtime,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    terminate: tokio::signal::windows::CtrlBreak,
}

impl Runtime {
    pub fn new() -> anyhow::Result<Self> {
        let reactor = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        // Keep the receiver across timer ticks so SIGINT cannot fall between subscriptions.
        let interrupt = {
            let _guard = reactor.enter();
            #[cfg(unix)]
            let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
            #[cfg(windows)]
            let signal = tokio::signal::windows::ctrl_c()?;
            signal
        };
        let terminate = {
            let _guard = reactor.enter();
            #[cfg(unix)]
            let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            #[cfg(windows)]
            let signal = tokio::signal::windows::ctrl_break()?;
            signal
        };
        Ok(Self {
            reactor,
            interrupt,
            terminate,
        })
    }
}

#[derive(Clone)]
struct Bridge {
    commands: mpsc::SyncSender<Command>,
    pump: Arc<Pump>,
    frames: watch::Receiver<Frame>,
    store: Arc<FrameStore>,
    cursors: watch::Receiver<CursorShape>,
    session_view: watch::Sender<SessionViewConfig>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    downloads: Downloads,
    uploads: Uploads,
    printers: Printers,
    clipboard: Option<Clipboard>,
    egfx: EgfxOutput,
    sound: AudioOutput,
    audio: AudioInput,
    camera: CameraInput,
    location: LocationInput,
    webauthn: WebAuthnInput,
    prompts: PromptChannel,
    /// Whether the current connection logged on and reached the browser; only the connection handler's copy uses it.
    session_started: bool,
    /// When the last logged-on client disconnected, or the server started; `None` while a client is logged on.
    idle_since: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    exit_on_disconnect: bool,
}

impl Bridge {
    fn send(&self, command: Command) -> bool {
        // Input delivery is no longer required once shutdown starts.
        match self.commands.try_send(command) {
            Ok(()) => {
                self.pump.wake();
                true
            }
            Err(error) if !self.stop.load(Ordering::Acquire) => {
                tracing::error!(%error, "CEF input queue failed");
                self.failed.store(true, Ordering::Release);
                self.stop.store(true, Ordering::Release);
                false
            }
            Err(_) => false,
        }
    }

    fn size(&self) -> DesktopSize {
        let frame = self.frames.borrow();
        DesktopSize {
            width: frame.width,
            height: frame.height,
        }
    }
}

impl RdpServerInputHandler for Bridge {
    fn keyboard(&mut self, event: KeyboardEvent) {
        self.send(Command::Keyboard(event));
    }

    fn mouse(&mut self, event: MouseEvent) {
        self.send(Command::Mouse(event));
    }
}

struct TouchInput {
    bridge: Bridge,
}

impl ServerEventSender for TouchInput {
    fn set_sender(&mut self, _sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {}
}

impl RdpeiServerFactory for TouchInput {
    fn build_server(&self) -> RdpeiServer {
        RdpeiServer::new(Box::new(TouchHandler {
            bridge: self.bridge.clone(),
        }))
        .with_protocol_version(RdpInputProtocolVersion::V300)
        .with_supported_features(ScReadyFeatures::MULTIPEN_INJECTION_SUPPORTED)
    }
}

struct TouchHandler {
    bridge: Bridge,
}

impl RdpeiHandler for TouchHandler {
    fn touch(&mut self, pdu: TouchEventPdu) {
        self.bridge.send(Command::Touch(pdu));
    }

    fn pen(&mut self, pdu: PenEventPdu) {
        self.bridge.send(Command::Pen(pdu));
    }

    fn close(&mut self) {
        self.bridge.send(Command::CancelTouches);
    }
}

impl ConnectionHandler for Bridge {
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        // The server calls this only once the client has logged on, before the session loop starts.
        self.session_started = true;
        *self.idle_since.lock().expect("idle clock lock poisoned") = None;
        let _ = self.session_view.send_replace(SessionViewConfig {
            timezone: info.timezone_info.clone(),
            base_zoom: base_zoom_for_scale(info.desktop_scale_factor),
            desktop_scale_factor: info.desktop_scale_factor,
            keyboard: (info.keyboard_layout, info.keyboard_type.0, info.keyboard_subtype),
        });
    }

    fn on_disconnected(
        &mut self,
        _peer: SocketAddr,
        _duration: Duration,
        _error: Option<&ServerError>,
    ) -> PostConnectionAction {
        self.egfx.disconnected();
        self.sound.disconnected();
        self.audio.disconnected();
        self.camera.disconnected();
        self.location.disconnected();
        self.webauthn.disconnected();
        self.prompts.disconnected();
        let clipboard_failed = self.clipboard.as_ref().is_some_and(|clipboard| {
            if let Err(error) = clipboard.disconnected() {
                tracing::error!(%error, "Clipboard cleanup failed");
                self.stop.store(true, Ordering::Release);
                true
            } else {
                false
            }
        });
        self.uploads.disconnected();
        self.printers.disconnected();
        let pending = self.downloads.disconnected();
        // A connection that never logged on, such as one refused by NLA, delivered no input, clipboard, location or
        // view settings to the browser, so there is no session state to clear. Skipping the reset also keeps a refused logon from stopping the server while
        // CEF is still starting and cannot confirm the reset in time.
        let session_started = std::mem::take(&mut self.session_started);
        if session_started {
            *self.idle_since.lock().expect("idle clock lock poisoned") = Some(std::time::Instant::now());
            if self.exit_on_disconnect {
                tracing::info!("Stopping server after the client disconnected");
                self.stop.store(true, Ordering::Release);
            }
        }
        let reset_failed = if !session_started || self.stop.load(Ordering::Acquire) {
            false
        } else {
            let (completion, reset) = mpsc::sync_channel(0);
            self.send(Command::Reset(completion)) && reset.recv_timeout(Duration::from_secs(1)).is_err()
        };
        if reset_failed {
            tracing::error!("CEF clipboard reset did not complete before the next connection");
            self.stop.store(true, Ordering::Release);
        }
        if pending {
            // RDPDR events have no connection guard; never let a queued IRP reach another client.
            // UNTESTED: Acceptance must stop before another connection can consume the queued IRP.
            // Check real mid-transfer disconnect/reconnect when changing this fallback.
            tracing::warn!("Stopping server to fence an unacknowledged download IRP");
        }
        // Ending an active connection does not stop the listener.
        if pending || clipboard_failed || reset_failed || self.stop.load(Ordering::Acquire) {
            PostConnectionAction::Stop
        } else {
            PostConnectionAction::Continue
        }
    }
}

struct Updates {
    frames: watch::Receiver<Frame>,
    store: Arc<FrameStore>,
    cursors: watch::Receiver<CursorShape>,
    /// The client's scale, at which the cursors are drawn.
    session_view: watch::Receiver<SessionViewConfig>,
    pointer: Pointer,
    egfx: EgfxPresenter,
    /// The desktop size this session sends.
    size: (u16, u16),
    /// The desktop size the client was last activated at, which a resize through the graphics pipeline leaves as it
    /// is: the bitmap fallback draws on a desktop of this size.
    activated: (u16, u16),
    /// Whether the client lacks the current cursor: set for a new display session and when the cursor changes, since
    /// waiting for the change marks it seen.
    cursor_pending: bool,
    /// Whether the pipeline sent the desktop when this last looked, so a pipeline that closes leaves the bitmap
    /// fallback a whole desktop to send.
    egfx_active: bool,
    /// Until when the bitmap fallback waits for the pipeline of a client that advertised it.
    pipeline_grace: tokio::time::Instant,
}

/// How long the bitmap fallback waits, at the start of a display session, for a client that advertised the graphics
/// pipeline to open it. Windows App's msrdc keeps the bitmaps it got before the pipeline opened above the pipeline's
/// output: after a resize, the first desktop stays on screen over the new one.
const PIPELINE_GRACE: Duration = Duration::from_secs(2);

/// Whether the bitmap fallback holds the desktop back at `now`: the client advertised the pipeline (`attached`), the
/// pipeline does not carry the desktop yet, and the grace period runs. A pipeline that never opens leaves the desktop
/// to the bitmaps once the grace period ends.
fn awaits_pipeline(attached: bool, active: bool, now: tokio::time::Instant, grace: tokio::time::Instant) -> bool {
    attached && !active && now < grace
}

impl Updates {
    /// Takes the next damaged area for the bitmap fallback, while the graphics pipeline is not sending the desktop.
    fn next_bitmap(&mut self) -> Option<DisplayUpdate> {
        // The pipeline's handler takes the store's lock under the pipeline's, so this never takes them the other way.
        let egfx_active = self.egfx.is_active();
        // `next_update` runs only once the previous update is written, so no bitmap is left in flight.
        self.egfx.set_bitmaps_done(egfx_active);
        let mut state = self.store.lock();
        if egfx_active {
            self.egfx_active = true;
            let _ = state.take(Consumer::Bitmap);
            return None;
        }
        if awaits_pipeline(
            self.egfx.is_attached(),
            egfx_active,
            tokio::time::Instant::now(),
            self.pipeline_grace,
        ) {
            return None;
        }
        if std::mem::take(&mut self.egfx_active) {
            state.mark_full(Consumer::Bitmap);
        }
        if (state.width, state.height) != self.size {
            return None;
        }
        let mut rects = state.take(Consumer::Bitmap).into_iter();
        let first = rects.next()?;
        // One update covers the bounding box: the bitmap encoder prefers few large updates to many small ones.
        let rect = rects.fold(first, |area, rect| area.union(&rect));
        Some(bitmap_update(rect, state.extract(rect)))
    }
}

fn bitmap_update(rect: Rect, data: Vec<u8>) -> DisplayUpdate {
    // Damage lies within the desktop, whose sides fit in u16.
    DisplayUpdate::Bitmap(BitmapUpdate {
        x: rect.x as u16,
        y: rect.y as u16,
        width: NonZeroU16::new(rect.width as u16).expect("nonempty damage"),
        height: NonZeroU16::new(rect.height as u16).expect("nonempty damage"),
        format: PixelFormat::BgrA32,
        stride: NonZeroUsize::new(rect.width as usize * 4).expect("nonempty damage"),
        data: Bytes::from(data),
    })
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        loop {
            let frame = *self.frames.borrow_and_update();
            if self.size != (frame.width, frame.height) {
                self.size = (frame.width, frame.height);
                // While the pipeline carries the desktop, it restarts at the new size instead of the connection
                // reactivating (MS-RDPEDISP 1.3).
                if self.egfx.resize(self.size) {
                    return Ok(Some(DisplayUpdate::GraphicsResize(DesktopSize {
                        width: frame.width,
                        height: frame.height,
                    })));
                }
            }
            if self.activated != self.size && !self.egfx.is_active() {
                // The connection reactivates at the new size and asks for a new display session. This also covers a
                // pipeline that closes after it resized: the bitmap fallback needs the client's desktop at its size.
                return Ok(Some(DisplayUpdate::Resize(DesktopSize {
                    width: self.size.0,
                    height: self.size.1,
                })));
            }
            if std::mem::take(&mut self.cursor_pending)
                || self.cursors.has_changed().unwrap_or(false)
                || self.session_view.has_changed().unwrap_or(false)
            {
                let cursor = self.cursors.borrow_and_update().clone();
                let scale = self
                    .session_view
                    .borrow_and_update()
                    .desktop_scale_factor
                    .unwrap_or(100);
                return Ok(Some(self.pointer.show(cursor, scale)));
            }
            if let Some(update) = self.next_bitmap() {
                return Ok(Some(update));
            }
            let egfx_attached = self.egfx.is_attached();
            let awaiting_pipeline = awaits_pipeline(
                egfx_attached,
                self.egfx.is_active(),
                tokio::time::Instant::now(),
                self.pipeline_grace,
            );
            let next_frame = self.pointer.next_frame();
            tokio::select! {
                changed = self.cursors.changed() => {
                    if changed.is_err() {
                        return Ok(None);
                    }
                    self.cursor_pending = true;
                }
                changed = self.session_view.changed() => {
                    if changed.is_err() {
                        return Ok(None);
                    }
                    self.cursor_pending = true;
                }
                () = tokio::time::sleep_until(next_frame.unwrap_or_else(tokio::time::Instant::now)), if next_frame.is_some() => {
                    return Ok(Some(self.pointer.advance()));
                }
                changed = self.frames.changed() => {
                    if changed.is_err() {
                        return Ok(None);
                    }
                }
                () = self.egfx.notified(), if egfx_attached => {}
                () = tokio::time::sleep_until(self.pipeline_grace), if awaiting_pipeline => {}
            }
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Bridge {
    async fn size(&mut self) -> DesktopSize {
        Bridge::size(self)
    }

    async fn request_initial_size(&mut self, size: DesktopSize) -> DesktopSize {
        if (320..=3840).contains(&size.width) && (240..=2160).contains(&size.height) {
            self.send(Command::Resize(size.width, size.height));
            let wait = async {
                while {
                    let frame = self.frames.borrow();
                    (frame.width, frame.height) != (size.width, size.height)
                } {
                    if self.frames.changed().await.is_err() {
                        break;
                    }
                }
            };
            if tokio::time::timeout(Duration::from_secs(5), wait).await.is_err() {
                tracing::error!("Initial CEF resize timed out");
                self.failed.store(true, Ordering::Release);
                self.stop.store(true, Ordering::Release);
            }
        } else {
            tracing::warn!(
                width = size.width,
                height = size.height,
                "Rejected unsupported initial desktop size"
            );
        }
        Bridge::size(self)
    }

    async fn updates(&mut self, context: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.audio.connected();
        self.camera.connected();
        self.webauthn.connected();
        let size = Bridge::size(self);
        let size = (size.width, size.height);
        Ok(Box::new(Updates {
            frames: self.frames.clone(),
            store: Arc::clone(&self.store),
            cursors: self.cursors.clone(),
            session_view: self.session_view.subscribe(),
            pointer: Pointer::new(context.pointer_cache_size, context.max_pointer_size),
            egfx: self.egfx.presenter(context.gfx_handle, size),
            size,
            activated: size,
            cursor_pending: true,
            // Each display session starts from a whole desktop, whichever path sends it.
            egfx_active: true,
            pipeline_grace: tokio::time::Instant::now() + PIPELINE_GRACE,
        }))
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        // A client asks for whatever its window measures, such as a maximized window on a monitor larger than the
        // browser supports, or several monitors in one desktop. The browser shows one view, so it takes the size of
        // the whole layout, clamped to what it supports; the client scrolls or scales whatever does not fit.
        // A client moved to a monitor of another scale sends a layout with that scale.
        if let Some(scale) = layout
            .monitors()
            .iter()
            .find(|monitor| monitor.is_primary())
            .and_then(|monitor| monitor.desktop_scale_factor())
        {
            self.session_view.send_if_modified(|view| {
                if view.desktop_scale_factor == Some(scale) {
                    return false;
                }
                view.desktop_scale_factor = Some(scale);
                view.base_zoom = base_zoom_for_scale(Some(scale));
                true
            });
        }
        let (requested_width, requested_height) = layout.desktop_size();
        let width = requested_width.clamp(320, 3840);
        let height = requested_height.clamp(240, 2160);
        if (width, height) != (requested_width, requested_height) || layout.monitors().len() != 1 {
            tracing::warn!(
                requested_width,
                requested_height,
                monitors = layout.monitors().len(),
                width,
                height,
                "Fitted an unsupported desktop layout"
            );
        }
        self.send(Command::Resize(
            u16::try_from(width).expect("bounded width"),
            u16::try_from(height).expect("bounded height"),
        ));
    }
}

/// Device redirection offered to the client.
pub struct Redirection {
    pub downloads: Downloads,
    pub uploads: Uploads,
    pub printers: Printers,
    pub clipboard: Option<Clipboard>,
    pub sound: AudioOutput,
    pub audio: AudioInput,
    pub camera: CameraInput,
    pub location: LocationInput,
    pub session_view: watch::Sender<SessionViewConfig>,
    pub webauthn: WebAuthnInput,
    /// Hands the questions pages ask to clients that draw them.
    pub prompts: PromptChannel,
}

/// Where the server listens, the certificate it presents, whom it lets log on, and when it stops on its own.
pub struct Listener {
    pub addr: SocketAddr,
    /// A named pipe or Unix socket to accept on instead of `addr`.
    pub local: Option<String>,
    pub identity: TlsIdentity,
    pub credentials: ironrdp_server::Credentials,
    pub lifetime: Lifetime,
}

/// When the server stops without a signal.
pub struct Lifetime {
    /// Stop when a logged-on client disconnects.
    pub exit_on_disconnect: bool,
    /// Stop once no client has been logged on for this long.
    pub idle_timeout: Option<Duration>,
}

/// The certificate chain the server presents over TLS and the private key that signs for it.
pub struct TlsIdentity {
    /// The leaf certificate first, then any intermediates.
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl TlsIdentity {
    /// Generates a self-signed identity for `localhost` and `127.0.0.1` that lasts one run.
    pub fn generate() -> anyhow::Result<Self> {
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])?;
        Ok(Self {
            chain: vec![identity.cert.der().clone()],
            key: PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
        })
    }

    /// Loads a PEM certificate chain, leaf first, and the leaf's PEM private key (PKCS#8, PKCS#1 or SEC1).
    pub fn load(cert: &Path, key: &Path) -> anyhow::Result<Self> {
        let chain = CertificateDer::pem_file_iter(cert)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .with_context(|| format!("failed to read TLS certificate {}", cert.display()))?;
        anyhow::ensure!(
            !chain.is_empty(),
            "TLS certificate file {} holds no certificate",
            cert.display()
        );
        let identity = Self {
            chain,
            key: PrivateKeyDer::from_pem_file(key)
                .with_context(|| format!("failed to read TLS private key {}", key.display()))?,
        };
        // rustls rejects a key that does not match the leaf certificate.
        identity.server_config().with_context(|| {
            format!(
                "TLS private key {} does not fit certificate {}",
                key.display(),
                cert.display()
            )
        })?;
        identity.public_key()?;
        Ok(identity)
    }

    fn server_config(&self) -> anyhow::Result<tokio_rustls::rustls::ServerConfig> {
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        Ok(tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(self.chain.clone(), self.key.clone_key())?)
    }

    /// The leaf certificate's subject public key, which CredSSP binds the logon to.
    fn public_key(&self) -> anyhow::Result<Vec<u8>> {
        use x509_cert::der::Decode as _;

        let leaf = x509_cert::Certificate::from_der(&self.chain[0]).context("failed to parse TLS certificate")?;
        Ok(leaf
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .as_bytes()
            .context("TLS certificate public key is not a whole number of bytes")?
            .to_owned())
    }

    /// The leaf certificate in PEM, as clients pin it from `server.pem`.
    fn leaf_pem(&self) -> String {
        pem::encode(&pem::Pem::new("CERTIFICATE", self.chain[0].to_vec()))
    }
}

pub fn start(
    runtime: Runtime,
    listener: Listener,
    artifacts: PathBuf,
    commands: mpsc::SyncSender<Command>,
    display: DisplayOutput,
    stop: Arc<AtomicBool>,
    redirection: Redirection,
) -> std::thread::JoinHandle<anyhow::Result<()>> {
    std::thread::spawn(move || {
        let result = run(
            runtime,
            listener,
            artifacts,
            commands,
            display,
            Arc::clone(&stop),
            redirection,
        );
        if let Err(error) = &result {
            tracing::error!(%error, "RDP server failed");
        }
        stop.store(true, Ordering::Release);
        result
    })
}

fn run(
    runtime: Runtime,
    Listener {
        addr,
        local,
        identity,
        credentials,
        lifetime,
    }: Listener,
    artifacts: PathBuf,
    commands: mpsc::SyncSender<Command>,
    display: DisplayOutput,
    stop: Arc<AtomicBool>,
    redirection: Redirection,
) -> anyhow::Result<()> {
    let DisplayOutput {
        frames,
        store,
        cursors,
        pump,
    } = display;
    let Redirection {
        downloads,
        uploads,
        printers,
        clipboard,
        mut sound,
        mut audio,
        mut camera,
        location,
        session_view,
        mut webauthn,
        mut prompts,
    } = redirection;
    let Runtime {
        reactor,
        mut interrupt,
        mut terminate,
    } = runtime;
    reactor.block_on(async move {
        std::fs::write(artifacts.join("server.pem"), identity.leaf_pem())?;
        // CredSSP binds the logon to the TLS session through the certificate's subject public key.
        let public_key = identity.public_key()?;
        let mut reconnect_random = [0u8; 16];
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(&mut reconnect_random)
            .map_err(|_| anyhow::anyhow!("failed to generate RDP auto-reconnect secret"))?;
        let config = identity.server_config()?;
        let mut egfx = EgfxOutput::new(Arc::clone(&store));
        let failed = Arc::new(AtomicBool::new(false));
        let idle_since = Arc::new(std::sync::Mutex::new(Some(std::time::Instant::now())));
        let bridge = Bridge {
            commands,
            pump,
            frames,
            store,
            cursors,
            session_view,
            stop: Arc::clone(&stop),
            failed: Arc::clone(&failed),
            downloads: downloads.clone(),
            uploads: uploads.clone(),
            printers: printers.clone(),
            clipboard: clipboard.clone(),
            egfx: egfx.clone(),
            sound: sound.clone(),
            audio: audio.clone(),
            camera: camera.clone(),
            location: location.clone(),
            webauthn: webauthn.clone(),
            prompts: prompts.clone(),
            session_started: false,
            idle_since: Arc::clone(&idle_since),
            exit_on_disconnect: lifetime.exit_on_disconnect,
        };
        let mut server = RdpServer::builder()
            .with_addr(addr)
            // NLA: a client must log on before it gets a session, so other local users and processes cannot.
            .with_hybrid(tokio_rustls::TlsAcceptor::from(Arc::new(config)), public_key)
            .with_input_handler(bridge.clone())
            .with_display_handler(bridge.clone())
            .with_connection_handler(Some(Box::new(bridge.clone())))
            .with_connection_policy(ConnectionPolicy::Reject)
            .with_auto_reconnect_cookie(Some(ServerAutoReconnect {
                logon_id: 1,
                random_bits: reconnect_random,
            }))
            .with_gfx_factory(Some(egfx.factory()))
            .with_dynamic_channel_factory(Box::new(location))
            .with_dynamic_channel_factory(Box::new(prompts.clone()))
            .with_rdpdr_factory(Some(crate::print::runtime::router(
                router(downloads.factory(), uploads.clone()),
                printers.clone(),
            )))
            .with_cliprdr_factory(clipboard.as_ref().map(Clipboard::factory))
            .with_sound_factory(sound.factory())
            .with_rdpei_factory(Some(Box::new(TouchInput { bridge })))
            .with_honor_client_desktop_size(Some(DesktopSize {
                width: 3840,
                height: 2160,
            }))
            .build();
        server.set_credentials(Some(credentials));
        egfx.set_sender(server.event_sender().clone());
        sound.set_sender(server.event_sender().clone());
        audio.set_sender(server.event_sender().clone());
        camera.set_sender(server.event_sender().clone());
        webauthn.set_sender(server.event_sender().clone());
        prompts.set_sender(server.event_sender().clone());
        let handle = server.handle().clone();
        let disconnect = server.error_info_disconnect_handle();
        let signal_failed = Arc::clone(&failed);
        let control = tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Acquire) {
                    // Report shutdown to an active client and stop the listener if it is idle.
                    if let Err(error) = disconnect.disconnect(ErrorInfo::ProtocolIndependentCode(
                        ProtocolIndependentCode::ServerShutdown,
                    )) {
                        tracing::error!(%error, "Failed to request client disconnect");
                        signal_failed.store(true, Ordering::Release);
                    }
                    if let Err(error) = handle.quit("browser server stopped") {
                        tracing::error!(%error, "Failed to request RDP shutdown");
                        signal_failed.store(true, Ordering::Release);
                    }
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                    _ = interrupt.recv() => { stop.store(true, Ordering::Release); }
                    _ = terminate.recv() => { stop.store(true, Ordering::Release); }
                }
                if let Some(timeout) = lifetime.idle_timeout
                    && idle_since
                        .lock()
                        .expect("idle clock lock poisoned")
                        .is_some_and(|since| since.elapsed() >= timeout)
                {
                    tracing::info!(
                        seconds = timeout.as_secs(),
                        "Stopping server after no client logged on in time"
                    );
                    stop.store(true, Ordering::Release);
                }
                if let Some(clipboard) = &clipboard {
                    clipboard.tick();
                }
                audio.tick();
                camera.tick();
                webauthn.tick();
            }
        });
        let result = match local {
            Some(endpoint) => {
                let serving = async {
                    let mut source = crate::local::LocalSource::bind(&endpoint)
                        .with_context(|| format!("failed to listen on {endpoint}"))?;
                    std::fs::write(artifacts.join("server.pipe"), &endpoint)?;
                    tracing::info!(%endpoint, "Browser RDP server ready");
                    server.serve(&mut source).await.map_err(anyhow::Error::from)
                };
                serving.await
            }
            None => {
                let handle = server.handle().clone();
                let ready = async {
                    let addr = handle.local_addr().await?.context("RDP listener has no address")?;
                    std::fs::write(artifacts.join("server.addr"), addr.to_string())?;
                    tracing::info!(%addr, "Browser RDP server ready");
                    Ok::<(), anyhow::Error>(())
                };
                let serving = async { server.run().await.map_err(anyhow::Error::from) };
                tokio::try_join!(serving, ready).map(|_| ())
            }
        };
        control.abort();
        anyhow::ensure!(!failed.load(Ordering::Acquire), "RDP bridge failed; see the server log");
        result.map(|_| ())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: reference Windows App msrdc 1.2.7430 (bitmaps sent before the graphics pipeline opened stay above its output after a resize)
    #[test]
    fn bitmaps_wait_for_an_advertised_pipeline_only_during_the_grace_period() {
        let now = tokio::time::Instant::now();
        let grace = now + PIPELINE_GRACE;
        assert!(awaits_pipeline(true, false, now, grace));
        assert!(
            !awaits_pipeline(true, false, grace, grace),
            "a pipeline that never opens leaves the bitmaps"
        );
        assert!(
            !awaits_pipeline(true, true, now, grace),
            "an open pipeline carries the desktop"
        );
        assert!(
            !awaits_pipeline(false, false, now, grace),
            "a client without the pipeline gets bitmaps at once"
        );
    }
}
