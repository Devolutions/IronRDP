//! Sends the composed desktop over the graphics pipeline (MS-RDPEGFX).
//!
//! An encoder thread per display session takes the damage the browser thread publishes and sends only what changed.
//! Small changes, such as a caret, typed text or a spinner, go out losslessly as ClearCodec tiles in microseconds.
//! Large changes, such as scrolling or video, go out as AVC420, with the regions set to the damage. Areas last sent
//! through H.264 are re-sent losslessly once the desktop settles, so text ends up sharp.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_dvc::{DvcMessage, DvcMessageBatch, encode_dvc_messages};
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer, MixedTilePayload};
use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_server::{GfxContext, GfxDvcBridge, GfxServerFactory, GfxServerHandle, ServerEvent, ServerEventSender};
use ironrdp_svc::ChannelFlags;
use tokio::sync::{Notify, Semaphore, mpsc::UnboundedSender, oneshot};

use crate::damage::{Damage, Rect};
use crate::frames::{Consumer, FrameStore, extract};

/// Highest quantizer the AVC420 encoder may use, which each region also reports. Above about 20, text visibly blurs.
const AVC420_MAX_QP: u8 = 20;
/// Matches the windowless frame rate CEF paints at.
const AVC420_FRAME_RATE: f32 = 60.0;
/// Damage up to this many pixels always goes out losslessly: ClearCodec encodes it in microseconds, while H.264 encodes
/// the whole surface for any change.
const LOSSLESS_ALWAYS_AREA: u64 = 16 * 1024;
/// Damage up to this many pixels goes out losslessly unless it is camera-like.
const LOSSLESS_MAX_AREA: u64 = 64 * 1024;
/// ClearCodec output above this many bytes per pixel, over at least [`LOSSLESS_ALWAYS_AREA`] pixels, means camera-like
/// content, which H.264 sends far smaller. Smaller frames say little: ClearCodec's headers dominate them.
const NATURAL_BYTES_PER_PIXEL: u64 = 2;
/// How long content counts as camera-like after ClearCodec last compressed it poorly.
const NATURAL_HOLD: Duration = Duration::from_millis(500);
/// How long the desktop must stay still before areas sent through H.264 are re-sent losslessly.
const REFINE_DELAY: Duration = Duration::from_millis(200);
/// Most pixels one lossless refinement frame carries, so new damage never waits long behind one.
const REFINE_BUDGET: u64 = 256 * 1024;
/// Largest ClearCodec tile.
const TILE_WIDTH: u32 = 1024;
const TILE_HEIGHT: u32 = 256;
/// How long the encoder thread sleeps with nothing to do before it looks again regardless.
const IDLE_WAIT: Duration = Duration::from_secs(1);
/// How long the encoder thread waits after a frame the pipeline refused, so a lasting refusal never spins.
const RETRY_WAIT: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub(crate) struct EgfxOutput {
    shared: Arc<Mutex<Shared>>,
    store: Arc<FrameStore>,
}

/// Per-connection state: everything here is replaced when a client disconnects.
struct Shared {
    events: Option<UnboundedSender<ServerEvent>>,
    connection_token: Arc<AtomicBool>,
    notify: Arc<Notify>,
    epoch: Arc<AtomicU64>,
    codec: Arc<Mutex<Codec>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            events: None,
            connection_token: Arc::new(AtomicBool::new(true)),
            notify: Arc::new(Notify::new()),
            epoch: Arc::new(AtomicU64::new(0)),
            codec: Arc::new(Mutex::new(Codec::new())),
        }
    }
}

impl EgfxOutput {
    pub(crate) fn new(store: Arc<FrameStore>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(Shared::default())),
            store,
        }
    }

    pub(crate) fn disconnected(&self) {
        let mut shared = self.shared.lock().expect("egfx state poisoned");
        shared.connection_token.store(false, Ordering::Release);
        let events = shared.events.take();
        *shared = Shared {
            events,
            ..Shared::default()
        };
        drop(shared);
        self.store.wake();
    }

    /// Starts sending the desktop over `handle`'s pipeline at `size`, until the returned presenter is dropped.
    pub(crate) fn presenter(&self, handle: Option<GfxServerHandle>, size: (u16, u16)) -> EgfxPresenter {
        let shared = self.shared.lock().expect("egfx state poisoned");
        let stop = Arc::new(AtomicBool::new(false));
        let bitmaps_done = Arc::new(AtomicBool::new(false));
        if let (Some(handle), Some(events)) = (&handle, &shared.events) {
            let worker = Worker {
                handle: Arc::clone(handle),
                events: events.clone(),
                token: Arc::clone(&shared.connection_token),
                epoch: Arc::clone(&shared.epoch),
                codec: Arc::clone(&shared.codec),
                store: Arc::clone(&self.store),
                stop: Arc::clone(&stop),
                bitmaps_done: Arc::clone(&bitmaps_done),
                size,
                permits: Arc::new(Semaphore::new(2)),
            };
            if let Err(error) = std::thread::Builder::new()
                .name("egfx-encoder".to_owned())
                .spawn(move || worker.run())
            {
                tracing::error!(%error, "Failed to start the EGFX encoder thread");
            }
        }
        EgfxPresenter {
            handle,
            notify: Arc::clone(&shared.notify),
            store: Arc::clone(&self.store),
            stop,
            bitmaps_done,
        }
    }

    pub(crate) fn factory(&self) -> Box<dyn GfxServerFactory> {
        Box::new(self.clone())
    }
}

impl ServerEventSender for EgfxOutput {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.shared.lock().expect("egfx state poisoned").events = Some(sender);
    }
}

impl GfxServerFactory for EgfxOutput {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        let shared = self.shared.lock().expect("egfx state poisoned");
        Box::new(Handler {
            notify: Arc::clone(&shared.notify),
            epoch: Arc::clone(&shared.epoch),
            store: Arc::clone(&self.store),
        })
    }

    fn build_server_with_handle(&self, ctx: GfxContext) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let server = GraphicsPipelineServer::new(self.build_gfx_handler(ctx));
        let handle = Arc::new(Mutex::new(server));
        Some((GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

struct Handler {
    notify: Arc<Notify>,
    epoch: Arc<AtomicU64>,
    store: Arc<FrameStore>,
}

impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
        self.store.wake();
    }

    fn on_frame_ack(&mut self, _frame_id: u32, _queue_depth: u32, _total_frames_decoded: u32) {
        self.store.wake();
    }

    fn on_close(&mut self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
        self.store.wake();
    }
}

/// The display session's view of the pipeline. Dropping it stops the session's encoder thread.
pub(crate) struct EgfxPresenter {
    handle: Option<GfxServerHandle>,
    notify: Arc<Notify>,
    store: Arc<FrameStore>,
    stop: Arc<AtomicBool>,
    bitmaps_done: Arc<AtomicBool>,
}

impl EgfxPresenter {
    /// Records whether the bitmap fallback has stopped sending the desktop, every bitmap it sent already written.
    ///
    /// The encoder thread sends nothing until then: a bitmap of older pixels written after the pipeline's frames
    /// would cover them, and the pipeline sends only what changes, so nothing would repaint that area.
    pub(crate) fn set_bitmaps_done(&self, done: bool) {
        if self.bitmaps_done.swap(done, Ordering::AcqRel) != done && done {
            self.store.wake();
        }
    }

    /// Whether the encoder thread sends the desktop, so the bitmap fallback must not.
    pub(crate) fn is_active(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| handle.lock().expect("egfx handle poisoned").is_ready())
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.handle.is_some()
    }

    /// Resolves when the pipeline opens or closes.
    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

impl Drop for EgfxPresenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.store.wake();
    }
}

/// What the client's surface holds and how to keep it current; it lives as long as the connection, because the
/// client's ClearCodec sequence and glyph cache do.
struct Codec {
    started: Instant,
    clear: ClearCodecEncoder,
    h264: Option<H264EncoderState>,
    /// The surface and the size it was created at.
    surface: Option<(u16, u16, u16)>,
    /// The capability exchange the surface was created in.
    surface_epoch: u64,
    /// The desktop as last copied from the store; the encoders read it.
    mirror: Vec<u8>,
    /// Areas copied into `mirror` that the client has not received.
    pending: Damage,
    /// Areas the client last received through H.264, to re-send losslessly once the desktop settles.
    lossy: Damage,
    lossy_at: Instant,
    /// When ClearCodec last compressed damage poorly.
    natural_at: Option<Instant>,
}

impl Codec {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            clear: ClearCodecEncoder::new(),
            h264: None,
            surface: None,
            surface_epoch: 0,
            mirror: Vec::new(),
            pending: Damage::default(),
            lossy: Damage::default(),
            lossy_at: now,
            natural_at: None,
        }
    }

    fn timestamp(&self) -> u32 {
        u32::try_from(self.started.elapsed().as_millis() & u128::from(u32::MAX)).unwrap_or(0)
    }

    fn is_natural(&self) -> bool {
        self.natural_at.is_some_and(|at| at.elapsed() < NATURAL_HOLD)
    }
}

enum Step {
    /// A frame is on its way to the client; the next waits until it is written.
    Sent(oneshot::Receiver<()>),
    Wait(Duration),
    Stop,
}

struct Worker {
    handle: GfxServerHandle,
    events: UnboundedSender<ServerEvent>,
    token: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
    codec: Arc<Mutex<Codec>>,
    store: Arc<FrameStore>,
    stop: Arc<AtomicBool>,
    /// See [`EgfxPresenter::set_bitmaps_done`].
    bitmaps_done: Arc<AtomicBool>,
    size: (u16, u16),
    permits: Arc<Semaphore>,
}

impl Worker {
    fn run(self) {
        loop {
            let seen = self.store.wakes();
            let step = {
                // Holding the codec keeps an encoder thread that is winding down from sending beside its successor.
                let mut codec = self.codec.lock().expect("egfx codec poisoned");
                if self.stop.load(Ordering::Acquire) {
                    return;
                }
                self.step(&mut codec)
            };
            match step {
                Step::Sent(written) => {
                    // An error means the connection dropped the frame, which the next step notices.
                    let _ = written.blocking_recv();
                }
                Step::Wait(timeout) => self.store.wait(seen, timeout),
                Step::Stop => return,
            }
        }
    }

    fn step(&self, codec: &mut Codec) -> Step {
        if !self.token.load(Ordering::Acquire) {
            return Step::Stop;
        }
        if !self.bitmaps_done.load(Ordering::Acquire) {
            return Step::Wait(IDLE_WAIT);
        }
        let (width, height) = self.size;
        let full = Rect::new(0, 0, u32::from(width), u32::from(height));
        let epoch = self.epoch.load(Ordering::Acquire);
        let (surface_id, avc420) = {
            let mut gfx = self.handle.lock().expect("egfx handle poisoned");
            if !gfx.is_ready() || gfx.channel_id().is_none() {
                codec.surface = None;
                return Step::Wait(IDLE_WAIT);
            }
            if gfx.should_backpressure() {
                return Step::Wait(IDLE_WAIT);
            }
            let existing = codec
                .surface
                .filter(|&(id, w, h)| {
                    codec.surface_epoch == epoch && (w, h) == self.size && gfx.get_surface(id).is_some()
                })
                .map(|(id, _, _)| id);
            let surface_id = match existing {
                Some(id) => id,
                None => {
                    gfx.resize(width, height);
                    let Some(id) = gfx.create_surface(width, height) else {
                        return Step::Wait(RETRY_WAIT);
                    };
                    gfx.map_surface_to_output(id, 0, 0);
                    codec.surface = Some((id, width, height));
                    codec.surface_epoch = epoch;
                    // The new surface is blank: everything goes out again.
                    codec.mirror.clear();
                    codec.pending.clear();
                    codec.lossy.clear();
                    codec.h264 = None;
                    id
                }
            };
            (surface_id, gfx.supports_avc420())
        };

        {
            let mut state = self.store.lock();
            if (state.width, state.height) != self.size {
                // The display session ends with a resize; the next one has its own encoder thread.
                return Step::Wait(IDLE_WAIT);
            }
            let rects = state.take(Consumer::Egfx);
            if codec.mirror.len() == state.pixels.len() {
                for rect in rects {
                    state.copy_rect(&mut codec.mirror, rect);
                    codec.pending.add(rect);
                }
            } else {
                codec.mirror.clone_from(&state.pixels);
                codec.pending.add(full);
            }
        }

        if codec.pending.is_empty() {
            return self.refine(codec, surface_id);
        }
        let rects = codec.pending.rects().to_vec();
        let area = codec.pending.area();
        let lossless = !avc420 || area <= LOSSLESS_ALWAYS_AREA || (area <= LOSSLESS_MAX_AREA && !codec.is_natural());
        let sent = if lossless {
            self.send_lossless(codec, surface_id, &rects)
        } else {
            self.send_avc420(codec, surface_id, &rects)
        };
        match sent {
            Some(written) => {
                codec.pending.clear();
                Step::Sent(written)
            }
            None => Step::Wait(RETRY_WAIT),
        }
    }

    /// Re-sends areas last sent through H.264 losslessly, a budget at a time, once the desktop has settled.
    fn refine(&self, codec: &mut Codec, surface_id: u16) -> Step {
        if codec.lossy.is_empty() {
            return Step::Wait(IDLE_WAIT);
        }
        let settled = codec.lossy_at.elapsed();
        if settled < REFINE_DELAY {
            return Step::Wait(REFINE_DELAY - settled);
        }
        let mut chunk = Vec::new();
        let mut rest = Vec::new();
        let mut budget = REFINE_BUDGET;
        for rect in codec.lossy.take() {
            let rows = u32::try_from(budget / u64::from(rect.width))
                .unwrap_or(u32::MAX)
                .min(rect.height);
            if rows == 0 {
                rest.push(rect);
                continue;
            }
            chunk.push(Rect::new(rect.x, rect.y, rect.width, rows));
            budget -= u64::from(rect.width) * u64::from(rows);
            if rows < rect.height {
                rest.push(Rect::new(rect.x, rect.y + rows, rect.width, rect.height - rows));
            }
        }
        let sent = self.send_lossless(codec, surface_id, &chunk);
        codec.lossy.extend(rest);
        match sent {
            Some(written) => Step::Sent(written),
            None => {
                codec.lossy.extend(chunk);
                Step::Wait(RETRY_WAIT)
            }
        }
    }

    fn send_lossless(&self, codec: &mut Codec, surface_id: u16, rects: &[Rect]) -> Option<oneshot::Receiver<()>> {
        let width = usize::from(self.size.0);
        // ClearCodec numbers every bitmap it encodes, and the client expects every number in turn: encode only once
        // the frame is sure to be sent, under the same lock.
        let mut gfx = self.handle.lock().expect("egfx handle poisoned");
        let channel_id = gfx.channel_id()?;
        if !gfx.is_ready() || gfx.should_backpressure() || gfx.get_surface(surface_id).is_none() {
            return None;
        }
        let mut tiles = Vec::new();
        let (mut pixels, mut bytes) = (0, 0);
        for &rect in rects {
            for tile in tiles_of(rect) {
                let bgra = extract(&codec.mirror, width, tile);
                // Tiles are at most TILE_WIDTH x TILE_HEIGHT.
                let data = codec.clear.encode(&bgra, tile.width as u16, tile.height as u16);
                pixels += tile.area();
                bytes += data.len() as u64;
                tiles.push(MixedTilePayload::ClearCodec {
                    destination: exclusive(tile),
                    bitmap_data: data,
                });
            }
        }
        let timestamp = codec.timestamp();
        if gfx.send_mixed_frame(surface_id, tiles, timestamp).is_none() {
            tracing::warn!("The graphics pipeline refused a ClearCodec frame");
            return None;
        }
        let messages = gfx.drain_output();
        drop(gfx);
        if LOSSLESS_ALWAYS_AREA < pixels && NATURAL_BYTES_PER_PIXEL * pixels < bytes {
            codec.natural_at = Some(Instant::now());
        }
        for rect in rects {
            codec.lossy.remove_covered(rect);
        }
        self.queue(channel_id, messages)
    }

    fn send_avc420(&self, codec: &mut Codec, surface_id: u16, rects: &[Rect]) -> Option<oneshot::Receiver<()>> {
        let (width, height) = self.size;
        let bitstream = match encode_avc420(&mut codec.h264, width, height, &codec.mirror, rects) {
            Ok(bitstream) if !bitstream.is_empty() => bitstream,
            Ok(_) => {
                tracing::warn!("OpenH264 produced an empty frame");
                codec.h264 = None;
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, "OpenH264 encode failed");
                codec.h264 = None;
                return None;
            }
        };
        let regions: Vec<Avc420Region> = rects
            .iter()
            .map(|rect| {
                let rect = exclusive(*rect);
                Avc420Region::new(rect.left, rect.top, rect.right, rect.bottom, AVC420_MAX_QP, 100)
            })
            .collect();
        let timestamp = codec.timestamp();
        let mut gfx = self.handle.lock().expect("egfx handle poisoned");
        let sent = gfx.channel_id().filter(|_| {
            gfx.is_ready()
                && gfx.get_surface(surface_id).is_some()
                && gfx
                    .send_avc420_frame(surface_id, &bitstream, &regions, timestamp)
                    .is_some()
        });
        let Some(channel_id) = sent else {
            // The client never sees this frame, so the next must not refer to it.
            codec.h264 = None;
            return None;
        };
        let messages = gfx.drain_output();
        drop(gfx);
        codec.lossy.extend(rects.iter().copied());
        codec.lossy_at = Instant::now();
        self.queue(channel_id, messages)
    }

    fn queue(&self, channel_id: u32, messages: Vec<DvcMessage>) -> Option<oneshot::Receiver<()>> {
        if messages.is_empty() {
            return None;
        }
        let messages = encode_dvc_messages(channel_id, messages, ChannelFlags::SHOW_PROTOCOL).ok()?;
        let batch = DvcMessageBatch::try_new(channel_id, messages).ok()?;
        let permit = loop {
            if let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() {
                break permit;
            }
            // The previous frame's permit goes back right after its completion fires.
            std::thread::sleep(Duration::from_millis(1));
        };
        let (completion, written) = oneshot::channel();
        let token = Arc::clone(&self.token);
        self.events
            .send(ServerEvent::DynamicChannelWithCompletion {
                batch,
                completion,
                permit,
                is_current: Box::new(move || token.load(Ordering::Acquire)),
            })
            .ok()?;
        Some(written)
    }
}

/// Splits `rect` into ClearCodec tiles.
fn tiles_of(rect: Rect) -> impl Iterator<Item = Rect> {
    (rect.y..rect.bottom())
        .step_by(TILE_HEIGHT as usize)
        .flat_map(move |y| {
            (rect.x..rect.right()).step_by(TILE_WIDTH as usize).map(move |x| {
                Rect::new(
                    x,
                    y,
                    TILE_WIDTH.min(rect.right() - x),
                    TILE_HEIGHT.min(rect.bottom() - y),
                )
            })
        })
}

fn exclusive(rect: Rect) -> ExclusiveRectangle {
    // Rectangles lie within the desktop, whose sides fit in u16.
    ExclusiveRectangle {
        left: rect.x as u16,
        top: rect.y as u16,
        right: rect.right() as u16,
        bottom: rect.bottom() as u16,
    }
}

struct H264EncoderState {
    encoder: openh264::encoder::Encoder,
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
    aligned_width: usize,
    aligned_height: usize,
}

/// Encodes `bgra` as the next AVC420 frame, converting only `rects` unless the encoder is new.
fn encode_avc420(
    slot: &mut Option<H264EncoderState>,
    width: u16,
    height: u16,
    bgra: &[u8],
    rects: &[Rect],
) -> anyhow::Result<Vec<u8>> {
    let w = usize::from(width);
    let h = usize::from(height);
    // MS-RDPEGFX 2.2.4.4: AVC420 streams are coded at 16-pixel macroblock multiples
    // and cropped on the client through the region rectangle.
    let aligned_w = w.next_multiple_of(16);
    let aligned_h = h.next_multiple_of(16);
    let state = match slot {
        Some(existing) if (existing.aligned_width, existing.aligned_height) == (aligned_w, aligned_h) => {
            for rect in rects {
                existing.fill_bt709_full_i420(bgra, w, h, *rect);
            }
            existing
        }
        _ => {
            let mut state = H264EncoderState::new(aligned_w, aligned_h)?;
            state.fill_bt709_full_i420(bgra, w, h, Rect::new(0, 0, u32::from(width), u32::from(height)));
            slot.insert(state)
        }
    };
    let yuv = openh264::formats::YUVSlices::new(
        (&state.y_plane, &state.u_plane, &state.v_plane),
        (aligned_w, aligned_h),
        (aligned_w, aligned_w / 2, aligned_w / 2),
    );
    let bitstream = state.encoder.encode(&yuv)?.to_vec();
    Ok(bitstream)
}

/// Encoder settings for a browser surface of the given (16-aligned) size.
///
/// OpenH264's defaults target 120 kbit/s, which leaves a page's first frame visibly blurred. The bitrate here scales
/// with the surface, and the QP ceiling keeps text legible even when a frame exceeds it, until the lossless refinement
/// replaces it. The ceiling also needs a nonzero floor: OpenH264 replaces a range that starts at 0 with its own
/// defaults.
fn avc420_encoder_config(aligned_width: usize, aligned_height: usize) -> openh264::encoder::EncoderConfig {
    use openh264::encoder::{BitRate, EncoderConfig, FrameRate, QpRange};

    // 0.15 bits per pixel at 60 frames per second: about 19 Mbit/s at 1080p.
    let bits_per_second = aligned_width * aligned_height * 9;
    EncoderConfig::new()
        .skip_frames(false)
        .max_frame_rate(FrameRate::from_hz(AVC420_FRAME_RATE))
        .bitrate(BitRate::from_bps(u32::try_from(bits_per_second).unwrap_or(u32::MAX)))
        .qp(QpRange::new(1, AVC420_MAX_QP))
}

/// How many slices, and threads to encode them, a frame of `aligned_height` rows gets.
fn avc420_threads(aligned_height: usize) -> u16 {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    // Each slice spans whole macroblock rows; a slice of fewer than about four rows costs more than it saves.
    let rows = aligned_height / 16;
    u16::try_from(cores.min(4).min(rows / 4).max(1)).unwrap_or(1)
}

impl H264EncoderState {
    fn new(aligned_width: usize, aligned_height: usize) -> anyhow::Result<Self> {
        let config = avc420_encoder_config(aligned_width, aligned_height);
        let encoder = openh264::encoder::Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
        let luma_len = aligned_width * aligned_height;
        let chroma_len = (aligned_width / 2) * (aligned_height / 2);
        let mut state = Self {
            encoder,
            y_plane: vec![0; luma_len],
            u_plane: vec![128; chroma_len],
            v_plane: vec![128; chroma_len],
            aligned_width,
            aligned_height,
        };
        state.use_slice_threads()?;
        Ok(state)
    }

    /// Splits each frame into slices that OpenH264 encodes on as many threads.
    ///
    /// The `openh264` crate encodes a single slice, which leaves OpenH264's threads idle. It sets its parameters on
    /// the first encode, so this encodes a blank frame the client never sees, then changes the slice layout, which
    /// makes OpenH264 start over with an IDR frame.
    fn use_slice_threads(&mut self) -> anyhow::Result<()> {
        use openh264_sys2::{ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SEncParamExt, SM_FIXEDSLCNUM_SLICE};

        let threads = avc420_threads(self.aligned_height);
        if threads <= 1 {
            return Ok(());
        }
        let yuv = openh264::formats::YUVSlices::new(
            (&self.y_plane, &self.u_plane, &self.v_plane),
            (self.aligned_width, self.aligned_height),
            (self.aligned_width, self.aligned_width / 2, self.aligned_width / 2),
        );
        self.encoder.encode(&yuv)?;
        let mut params = SEncParamExt::default();
        // SAFETY: the encoder is initialized by the encode above, and the option takes an `SEncParamExt`, which
        // OpenH264 copies and validates; only the threading and slice layout change.
        unsafe {
            let api = self.encoder.raw_api();
            anyhow::ensure!(
                api.get_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast()) == 0,
                "OpenH264 did not report its parameters"
            );
            params.iMultipleThreadIdc = threads;
            let slices = &mut params.sSpatialLayers[0].sSliceArgument;
            slices.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
            slices.uiSliceNum = u32::from(threads);
            anyhow::ensure!(
                api.set_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, (&raw mut params).cast()) == 0,
                "OpenH264 refused the slice layout"
            );
        }
        self.encoder.force_intra_frame();
        Ok(())
    }

    /// Converts `rect` of the BGRA desktop into the 16-pixel-padded full-range BT.709 I420 planes per MS-RDPEGFX
    /// 3.3.8.3.1, widened to whole chroma samples and, at the desktop's edges, to the padding.
    fn fill_bt709_full_i420(&mut self, bgra: &[u8], width: usize, height: usize, rect: Rect) {
        let src_stride = width * 4;
        let aligned_w = self.aligned_width;
        let half_w = aligned_w / 2;
        let x_end = if width <= rect.right() as usize {
            half_w
        } else {
            (rect.right() as usize).div_ceil(2)
        };
        let y_end = if height <= rect.bottom() as usize {
            self.aligned_height / 2
        } else {
            (rect.bottom() as usize).div_ceil(2)
        };

        for by in rect.y as usize / 2..y_end {
            let y0 = (by * 2).min(height - 1);
            let y1 = (by * 2 + 1).min(height - 1);
            let row0 = &bgra[y0 * src_stride..(y0 + 1) * src_stride];
            let row1 = &bgra[y1 * src_stride..(y1 + 1) * src_stride];
            let luma_row0 = by * 2 * aligned_w;
            let luma_row1 = (by * 2 + 1) * aligned_w;
            let chroma_row = by * half_w;

            for bx in rect.x as usize / 2..x_end {
                let x0 = (bx * 2).min(width - 1) * 4;
                let x1 = (bx * 2 + 1).min(width - 1) * 4;
                let pixels = [
                    &row0[x0..x0 + 3],
                    &row0[x1..x1 + 3],
                    &row1[x0..x0 + 3],
                    &row1[x1..x1 + 3],
                ];
                let [y00, y01, y10, y11] = pixels.map(|bgr| bt709_full_luma(bgr[2], bgr[1], bgr[0]));
                self.y_plane[luma_row0 + bx * 2] = y00;
                self.y_plane[luma_row0 + bx * 2 + 1] = y01;
                self.y_plane[luma_row1 + bx * 2] = y10;
                self.y_plane[luma_row1 + bx * 2 + 1] = y11;

                // Chroma is linear in RGB, so converting the four pixels' sum once matches averaging four conversions.
                let sum = |channel: usize| pixels.iter().map(|bgr| i32::from(bgr[channel])).sum::<i32>();
                let (u, v) = bt709_full_chroma_of_sum(sum(2), sum(1), sum(0));
                self.u_plane[chroma_row + bx] = u;
                self.v_plane[chroma_row + bx] = v;
            }
        }
    }
}

fn bt709_full_luma(r: u8, g: u8, b: u8) -> u8 {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    clamp_u8((54 * r + 183 * g + 18 * b) >> 8)
}

/// The chroma of the average of four pixels, from the sums of their channels.
fn bt709_full_chroma_of_sum(r: i32, g: i32, b: i32) -> (u8, u8) {
    (
        clamp_u8(((-29 * r - 99 * g + 128 * b + 512) >> 10) + 128),
        clamp_u8(((128 * r - 116 * g - 12 * b + 512) >> 10) + 128),
    )
}

fn clamp_u8(value: i32) -> u8 {
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

#[cfg(test)]
mod tests {
    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::pdu::{CapabilitiesV8Flags, CapabilitiesV81Flags, GfxPdu};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::*;

    struct Fixture {
        output: EgfxOutput,
        store: Arc<FrameStore>,
        server: GfxServerHandle,
        events: UnboundedReceiver<ServerEvent>,
    }

    fn fixture(width: u16, height: u16, flags: Option<CapabilitiesV81Flags>) -> Fixture {
        let store = Arc::new(FrameStore::new(
            width,
            height,
            vec![0x80; usize::from(width) * usize::from(height) * 4],
        ));
        let mut output = EgfxOutput::new(Arc::clone(&store));
        let (sender, events) = unbounded_channel();
        output.set_sender(sender);
        let handler = {
            let shared = output.shared.lock().unwrap();
            Handler {
                notify: Arc::clone(&shared.notify),
                epoch: Arc::clone(&shared.epoch),
                store: Arc::clone(&store),
            }
        };
        let server = Arc::new(Mutex::new(GraphicsPipelineServer::new(Box::new(handler))));
        {
            let mut gfx = server.lock().unwrap();
            gfx.start(7).unwrap();
            let set = match flags {
                Some(flags) => CapabilitySet::V8_1 { flags },
                None => CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                },
            };
            let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[set]));
            gfx.process(7, &encode_vec(&advertise).unwrap()).unwrap();
            assert!(gfx.is_ready());
        }
        Fixture {
            output,
            store,
            server,
            events,
        }
    }

    impl Fixture {
        fn worker(&self) -> Worker {
            let shared = self.output.shared.lock().unwrap();
            let state = self.store.lock();
            Worker {
                handle: Arc::clone(&self.server),
                events: shared.events.clone().unwrap(),
                token: Arc::clone(&shared.connection_token),
                epoch: Arc::clone(&shared.epoch),
                codec: Arc::clone(&shared.codec),
                store: Arc::clone(&self.store),
                stop: Arc::new(AtomicBool::new(false)),
                bitmaps_done: Arc::new(AtomicBool::new(true)),
                size: (state.width, state.height),
                permits: Arc::new(Semaphore::new(2)),
            }
        }

        fn step(&self, worker: &Worker) -> Step {
            let mut codec = worker.codec.lock().unwrap();
            worker.step(&mut codec)
        }

        /// Takes the queued frame batch, completes it as the connection would, and returns its bytes.
        fn written(&mut self) -> Vec<u8> {
            let ServerEvent::DynamicChannelWithCompletion {
                batch,
                completion,
                is_current,
                ..
            } = self.events.try_recv().expect("queued EGFX batch")
            else {
                panic!("expected DynamicChannelWithCompletion");
            };
            assert_eq!(batch.channel_id(), 7);
            assert!(is_current());
            let _ = completion.send(());
            batch
                .into_messages()
                .into_iter()
                .flat_map(|message| message.encode_unframed_pdu().unwrap())
                .collect()
        }

        fn publish(&self, rect: Rect, value: u8) {
            let mut state = self.store.lock();
            let width = usize::from(state.width);
            for y in rect.y..rect.bottom() {
                let start = (y as usize * width + rect.x as usize) * 4;
                state.pixels[start..start + rect.width as usize * 4].fill(value);
            }
            state.publish(&[rect]);
        }
    }

    // oracle: spec MS-RDPEGFX 2.2.4.1 and 3.3.5; mutant sending whole frames for small damage or skipping the surface.
    #[test]
    fn small_damage_goes_out_as_clearcodec_tiles_of_just_the_damage() {
        let mut fixture = fixture(640, 480, Some(CapabilitiesV81Flags::AVC420_ENABLED));
        let worker = fixture.worker();
        // The first frame creates the surface and sends the whole desktop.
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        let first = fixture.written();
        assert!(matches!(fixture.step(&worker), Step::Wait(_)));

        fixture.publish(Rect::new(10, 20, 30, 16), 0x20);
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        let small = fixture.written();
        assert!(small.len() < 600, "{} bytes for a 30x16 change", small.len());
        assert!(small.len() < first.len());
        assert!(matches!(fixture.step(&worker), Step::Wait(_)));
    }

    // oracle: mutant that stops refining H.264 output, or refines before the desktop settles.
    #[test]
    fn large_damage_goes_out_as_avc420_then_is_refined_losslessly() {
        let mut fixture = fixture(640, 480, Some(CapabilitiesV81Flags::AVC420_ENABLED));
        let worker = fixture.worker();
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        fixture.written();
        assert!(
            !worker.codec.lock().unwrap().lossy.is_empty(),
            "a full desktop goes out as H.264"
        );

        let Step::Wait(delay) = fixture.step(&worker) else {
            panic!("refinement must wait for the desktop to settle");
        };
        assert!(delay <= REFINE_DELAY);
        std::thread::sleep(REFINE_DELAY);
        // 640x480 needs two refinement frames of at most REFINE_BUDGET pixels.
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        fixture.written();
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        fixture.written();
        assert!(worker.codec.lock().unwrap().lossy.is_empty());
        assert!(matches!(fixture.step(&worker), Step::Wait(IDLE_WAIT)));
    }

    // oracle: spec MS-RDPEGFX 3.3.5; mutant failing to fall back without AVC420 or to recreate the surface.
    #[test]
    fn falls_back_to_clearcodec_without_avc420_and_repaints_after_capabilities_change() {
        let mut fixture = fixture(64, 48, None);
        let worker = fixture.worker();
        assert!(!fixture.server.lock().unwrap().supports_avc420());
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        fixture.written();
        assert!(worker.codec.lock().unwrap().lossy.is_empty());
        assert!(matches!(fixture.step(&worker), Step::Wait(_)));

        // A client re-advertising its capabilities clears the server's surfaces, so everything goes out again.
        let advertise = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        }]));
        fixture
            .server
            .lock()
            .unwrap()
            .process(7, &encode_vec(&advertise).unwrap())
            .unwrap();
        assert!(matches!(fixture.step(&worker), Step::Sent(_)));
        fixture.written();
    }

    // oracle: mutant failing to invalidate queued frames on disconnect.
    #[test]
    fn disconnect_invalidates_queued_frames_and_stops_the_worker() {
        let fixture = fixture(64, 48, None);
        let worker = fixture.worker();
        let mut events = fixture.events;
        assert!(matches!(
            {
                let mut codec = worker.codec.lock().unwrap();
                worker.step(&mut codec)
            },
            Step::Sent(_)
        ));
        let ServerEvent::DynamicChannelWithCompletion { is_current, .. } = events.try_recv().unwrap() else {
            panic!("expected DynamicChannelWithCompletion");
        };
        fixture.output.disconnected();
        assert!(!is_current(), "disconnect must invalidate queued EGFX frame batches");
        let mut codec = worker.codec.lock().unwrap();
        assert!(matches!(worker.step(&mut codec), Step::Stop));
    }

    // oracle: mutant converting outside the damage or forgetting the padding at the desktop's edges.
    #[test]
    fn converts_only_the_damage_widened_to_chroma_samples_and_padding() {
        let mut state = H264EncoderState::new(32, 32).unwrap();
        let (width, height) = (21, 19);
        let bgra = [255u8, 255, 255, 255].repeat(width * height);
        state.fill_bt709_full_i420(&bgra, width, height, Rect::new(3, 3, 2, 2));
        let lit: Vec<(usize, usize)> = (0..32 * 32)
            .filter(|&index| state.y_plane[index] == 254)
            .map(|index| (index % 32, index / 32))
            .collect();
        assert_eq!(
            lit,
            [
                (2, 2),
                (3, 2),
                (4, 2),
                (5, 2),
                (2, 3),
                (3, 3),
                (4, 3),
                (5, 3),
                (2, 4),
                (3, 4),
                (4, 4),
                (5, 4),
                (2, 5),
                (3, 5),
                (4, 5),
                (5, 5)
            ]
        );

        assert_eq!(
            (state.u_plane[16 + 1], state.v_plane[16 + 1]),
            (128, 128),
            "white has no chroma"
        );
        assert_eq!(
            (state.u_plane[0], state.v_plane[0]),
            (128, 128),
            "outside the damage stays untouched"
        );
        // BT.709 full range: pure red is U 99, V 255; pure blue is U 255, V 116.
        let red = [0u8, 0, 255, 255].repeat(width * height);
        state.fill_bt709_full_i420(&red, width, height, Rect::new(0, 0, 2, 2));
        assert_eq!((state.y_plane[0], state.u_plane[0], state.v_plane[0]), (53, 99, 255));
        let blue = [255u8, 0, 0, 255].repeat(width * height);
        state.fill_bt709_full_i420(&blue, width, height, Rect::new(0, 0, 2, 2));
        assert_eq!((state.y_plane[0], state.u_plane[0], state.v_plane[0]), (17, 255, 116));

        state.fill_bt709_full_i420(&bgra, width, height, Rect::new(20, 18, 1, 1));
        assert_eq!(state.y_plane[31 * 32 + 31], 254, "the padding repeats the edge pixel");

        // Non-16-aligned dimensions (21x19) pad to 32x32 without failing.
        let mut slot = None;
        let full = Rect::new(0, 0, 21, 19);
        let bitstream = encode_avc420(&mut slot, 21, 19, &bgra, &[full]).expect("padded AVC420 encode");
        assert!(!bitstream.is_empty());
        assert_eq!(slot.as_ref().unwrap().aligned_width, 32);
        assert_eq!(slot.as_ref().unwrap().aligned_height, 32);
    }

    #[test]
    fn tiles_cover_the_rectangle_within_the_tile_limits() {
        let rect = Rect::new(5, 7, 2100, 300);
        let tiles: Vec<Rect> = tiles_of(rect).collect();
        assert_eq!(tiles.len(), 6);
        assert!(
            tiles
                .iter()
                .all(|tile| tile.width <= TILE_WIDTH && tile.height <= TILE_HEIGHT)
        );
        assert_eq!(tiles.iter().map(Rect::area).sum::<u64>(), rect.area());
    }
}
