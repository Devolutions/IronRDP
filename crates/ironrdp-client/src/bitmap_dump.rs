//! Live bitmap update dumper producing MsRdpEx-compatible BMP frames and `frame_meta.psv` metadata.
//!
//! Each captured update writes a top-down 32bpp uncompressed BMP (`frame_NNNN.bmp`, following
//! [MsRdpEx Bitmap]) and appends a pipe-separated metadata row to `frame_meta.psv` (following
//! [MsRdpEx OutputMirror]):
//!
//! ```text
//! FrameTime|FrameSize|FrameFile|UpdatePos|UpdateSize
//! 0|1920x1080|frame_0000.bmp|0x0|1920x1080
//! 47|1920x1080|frame_0001.bmp|120x80|64x32
//! ```
//!
//! Pixel conversion and disk I/O run on a dedicated background thread so the RDP session loop does
//! not block on filesystem writes.
//!
//! [MsRdpEx Bitmap]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/Bitmap.c
//! [MsRdpEx OutputMirror]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/OutputMirror.c

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ironrdp_pdu::geometry::InclusiveRectangle;
use tracing::{error, trace, warn};

/// Header written to the first line of `frame_meta.psv`, matching [MsRdpEx OutputMirror].
///
/// [MsRdpEx OutputMirror]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/OutputMirror.c
pub const METADATA_HEADER: &str = "FrameTime|FrameSize|FrameFile|UpdatePos|UpdateSize";

/// File name of the pipe-separated metadata table in the dump output directory.
pub const METADATA_FILE_NAME: &str = "frame_meta.psv";

/// Maximum number of queued frame samples awaiting background encoding and disk writes.
const FRAME_QUEUE_CAPACITY: usize = 16;

/// Maximum queued pixel payload bytes awaiting disk writes before dropping overflowing frames.
///
/// One frame is always admitted when the queue is empty so ultra-high-resolution desktops do not
/// drop every update.
const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;

/// Process-local monotonic counter ensuring distinct generated session IDs within the same millisecond.
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

const BMP_INFO_HEADER_SIZE: u32 = 40 /* BITMAPINFOHEADER */;
const BMP_PIXEL_OFFSET: u32 = 14 /* BITMAPFILEHEADER */ + 40 /* BITMAPINFOHEADER */;

/// Configuration for dumping decoded RDP bitmap updates and `frame_meta.psv` metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapDumpConfig {
    /// Absolute base directory where bitmap files and `frame_meta.psv` are written.
    pub directory: PathBuf,
    /// Optional single-component session subdirectory under `directory`, matching the
    /// `<recordingPath>/<sessionId>/` layout of [MsRdpEx OutputMirror].
    ///
    /// [MsRdpEx OutputMirror]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/OutputMirror.c
    pub session_id: Option<String>,
}

impl BitmapDumpConfig {
    /// Creates a bitmap dump configuration writing into `directory`.
    #[must_use]
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            session_id: None,
        }
    }

    /// Places output files inside `<directory>/<session_id>/` when `session_id` is `Some`.
    #[must_use]
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// Validates this configuration and returns the resolved output directory.
    ///
    /// Rejects empty or relative base directories so dumps never land in an arbitrary working
    /// directory, matching ActiveX's `RecordingPath` validation.
    pub fn output_directory(&self) -> io::Result<PathBuf> {
        if self.directory.as_os_str().is_empty() || !self.directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bitmap dump directory must be an absolute path",
            ));
        }

        match self.session_id.as_deref() {
            Some(session_id) => {
                validate_session_id(session_id)?;
                Ok(self.directory.join(session_id))
            }
            None => Ok(self.directory.clone()),
        }
    }
}

/// Validates that `session_id` is a single safe path component with no traversal or control characters.
pub fn validate_session_id(session_id: &str) -> io::Result<()> {
    // Reject control characters and backslashes explicitly (`/` is already rejected by `Path::components`
    // on every platform, while `\` is treated as a normal character on Unix).
    if session_id.is_empty() || session_id.contains(['\0', '\r', '\n', '\\']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid bitmap dump session id",
        ));
    }

    let mut components = Path::new(session_id).components();
    let is_single_normal = matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if !is_single_normal {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bitmap dump session id must be a single path component",
        ));
    }

    Ok(())
}

/// Default per-user recordings directory for bitmap dumps.
///
/// Uses `%LOCALAPPDATA%\IronRDP\recordings` on Windows, and `$XDG_DATA_HOME/ironrdp/recordings`
/// (falling back to `$HOME/.local/share/ironrdp/recordings`) elsewhere.
/// Empty or relative environment variables are ignored so dumps never land in the working directory.
#[must_use]
pub fn default_dump_directory() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };

    #[cfg(windows)]
    {
        absolute("LOCALAPPDATA").map(|dir| dir.join("IronRDP").join("recordings"))
    }

    #[cfg(not(windows))]
    {
        absolute("XDG_DATA_HOME")
            .or_else(|| absolute("HOME").map(|home| home.join(".local").join("share")))
            .map(|dir| dir.join("ironrdp").join("recordings"))
    }
}

/// Generates a collision-resistant session directory name when no explicit session ID was supplied.
#[must_use]
pub fn generate_session_id() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let sequence = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("session-{timestamp}-{}-{sequence}", std::process::id())
}

/// Computes the bounding rectangle of `regions`, clamped to a framebuffer of `width` by `height`.
///
/// Returns `None` when the framebuffer is empty or no valid region overlaps it.
#[must_use]
pub fn bounding_update_region(width: u16, height: u16, regions: &[InclusiveRectangle]) -> Option<InclusiveRectangle> {
    if width == 0 || height == 0 {
        return None;
    }

    let max_x = width - 1;
    let max_y = height - 1;
    let mut bounds: Option<InclusiveRectangle> = None;

    for region in regions {
        if !(region.left <= region.right && region.top <= region.bottom) {
            continue;
        }
        if !(region.left <= max_x && region.top <= max_y) {
            continue;
        }
        let clamped = InclusiveRectangle {
            left: region.left,
            top: region.top,
            right: region.right.min(max_x),
            bottom: region.bottom.min(max_y),
        };
        bounds = Some(match bounds {
            Some(current) => InclusiveRectangle {
                left: current.left.min(clamped.left),
                top: current.top.min(clamped.top),
                right: current.right.max(clamped.right),
                bottom: current.bottom.max(clamped.bottom),
            },
            None => clamped,
        });
    }

    bounds
}

/// Validates and converts an optional inclusive update region into `((x, y), (width, height))`.
///
/// When `update_region` is `None`, returns the full frame bounds `((0, 0), (width, height))`.
pub fn resolve_update_bounds(
    width: u16,
    height: u16,
    update_region: Option<InclusiveRectangle>,
) -> io::Result<((u16, u16), (u16, u16))> {
    if width == 0 || height == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bitmap dump frame dimensions must be non-zero",
        ));
    }

    match update_region {
        Some(region) => {
            if !(region.left <= region.right
                && region.top <= region.bottom
                && region.right < width
                && region.bottom < height)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bitmap dump update region exceeds frame bounds",
                ));
            }
            Ok((
                (region.left, region.top),
                (region.right - region.left + 1, region.bottom - region.top + 1),
            ))
        }
        None => Ok(((0, 0), (width, height))),
    }
}

/// Tracks framebuffer extent transitions across a session so the first frame after an initial
/// connect, resize, or Deactivation-Reactivation records full-frame metadata while subsequent
/// updates record the merged dirty bounding rectangle.
#[derive(Debug, Default)]
pub struct BitmapDumpTracker {
    extent: Option<(u16, u16)>,
}

impl BitmapDumpTracker {
    /// Creates a fresh tracker whose next frame will be recorded as a full-frame update.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the tracked framebuffer extent so the next update records a full frame.
    pub fn reset(&mut self) {
        self.extent = None;
    }

    /// Selects the `update_region` to record for a frame of `width` by `height`.
    ///
    /// Returns `None` (full frame) when the framebuffer extent changed or was reset, and otherwise
    /// returns the clamped union of `damage_regions` with `fallback_region` as fallback.
    pub fn next_update_region(
        &mut self,
        width: u16,
        height: u16,
        damage_regions: &[InclusiveRectangle],
        fallback_region: &InclusiveRectangle,
    ) -> Option<InclusiveRectangle> {
        let extent = (width, height);
        if self.extent != Some(extent) {
            self.extent = Some(extent);
            return None;
        }
        bounding_update_region(width, height, damage_regions)
            .or_else(|| bounding_update_region(width, height, core::slice::from_ref(fallback_region)))
    }
}

/// Writes a 32bpp top-down uncompressed BMP file (`biHeight = -height`, BGRA pixel order) matching
/// [MsRdpEx Bitmap].
///
/// Fails with `AlreadyExists` if `path` already exists, and sets owner-only permissions on Unix.
///
/// [MsRdpEx Bitmap]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/Bitmap.c
pub fn write_bmp_32bpp_top_down(path: &Path, width: u16, height: u16, bgra_pixels: &[u8]) -> io::Result<()> {
    let image_size = u32::try_from(bgra_pixels.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bitmap image exceeds BMP size limit"))?;
    let file_size = image_size
        .checked_add(BMP_PIXEL_OFFSET)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bitmap file exceeds BMP size limit"))?;

    #[expect(
        clippy::as_conversions,
        reason = "BMP_PIXEL_OFFSET is 54, which fits in usize on every target"
    )]
    let mut header = [0u8; BMP_PIXEL_OFFSET as usize];
    header[0..2].copy_from_slice(b"BM"); // bfType
    header[2..6].copy_from_slice(&file_size.to_le_bytes()); // bfSize
    header[10..14].copy_from_slice(&BMP_PIXEL_OFFSET.to_le_bytes()); // bfOffBits
    header[14..18].copy_from_slice(&BMP_INFO_HEADER_SIZE.to_le_bytes()); // biSize
    header[18..22].copy_from_slice(&i32::from(width).to_le_bytes()); // biWidth
    header[22..26].copy_from_slice(&(-i32::from(height)).to_le_bytes()); // biHeight (negative = top-down)
    header[26..28].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    header[28..30].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
    header[34..38].copy_from_slice(&image_size.to_le_bytes()); // biSizeImage

    let mut file = create_private(path)?;
    file.write_all(&header)?;
    file.write_all(bgra_pixels)
}

/// Appends one `frame_meta.psv` row and flushes `out`, matching [MsRdpEx OutputMirror].
///
/// [MsRdpEx OutputMirror]: https://github.com/Devolutions/MsRdpEx/blob/2f573d3b00e9/dll/OutputMirror.c
pub fn write_metadata_row(
    out: &mut dyn io::Write,
    timestamp_ms: u64,
    width: u16,
    height: u16,
    file_name: &str,
    update_pos: (u16, u16),
    update_size: (u16, u16),
) -> io::Result<()> {
    writeln!(
        out,
        "{timestamp_ms}|{width}x{height}|{file_name}|{}x{}|{}x{}",
        update_pos.0, update_pos.1, update_size.0, update_size.1,
    )?;
    out.flush()
}

/// Summary returned by [`BitmapDumper::finish`] once all queued frames have been flushed to disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapDumpSummary {
    /// Directory containing the dumped BMP files and `frame_meta.psv`.
    pub directory: PathBuf,
    /// Total number of frames written to disk.
    pub frame_count: u64,
    /// Number of frames dropped because the background write queue was full or exceeded its byte budget.
    pub dropped_frames: u64,
}

/// Background bitmap dump writer that persists `frame_NNNN.bmp` files and `frame_meta.psv`.
pub struct BitmapDumper {
    directory: PathBuf,
    sender: Option<mpsc::SyncSender<FrameSample>>,
    worker: Option<JoinHandle<io::Result<u64>>>,
    /// INVARIANT: Tracks the total `rgba_pixels.len()` across all queued and in-flight samples.
    queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: usize,
    first_frame_at: Option<Instant>,
    dropped_frames: u64,
    /// Whether one or more frames were dropped since the last successfully enqueued frame.
    ///
    /// INVARIANT: When `true`, the next enqueued frame widens its recorded `UpdatePos|UpdateSize`
    /// to the full framebuffer so delta-oriented metadata consumers do not miss dropped changes.
    pending_drop: bool,
}

struct FrameSample {
    timestamp_ms: u64,
    width: u16,
    height: u16,
    update_pos: (u16, u16),
    update_size: (u16, u16),
    /// Tightly packed RGBA8888 pixels (`width * height * 4` bytes), converted to BGRA on the worker thread.
    rgba_pixels: Vec<u8>,
}

impl BitmapDumper {
    /// Creates the output directory, initializes `frame_meta.psv`, and starts the background writer thread.
    pub fn new(config: &BitmapDumpConfig) -> io::Result<Self> {
        Self::new_inner(
            config,
            FRAME_QUEUE_CAPACITY,
            MAX_QUEUED_BYTES,
            #[cfg(feature = "__test")]
            None,
        )
    }

    /// Creates a dumper with explicit queue limits and an optional per-frame worker hook for integration tests.
    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub fn __test_new_with_limits(
        config: &BitmapDumpConfig,
        queue_capacity: usize,
        max_queued_bytes: usize,
        before_write: Option<Box<dyn FnMut(u64) + Send>>,
    ) -> io::Result<Self> {
        Self::new_inner(config, queue_capacity, max_queued_bytes, before_write)
    }

    fn new_inner(
        config: &BitmapDumpConfig,
        queue_capacity: usize,
        max_queued_bytes: usize,
        #[cfg(feature = "__test")] before_write: Option<Box<dyn FnMut(u64) + Send>>,
    ) -> io::Result<Self> {
        let directory = config.output_directory()?;
        fs::create_dir_all(&directory)?;

        let mut metadata = create_private(&directory.join(METADATA_FILE_NAME))?;
        writeln!(metadata, "{METADATA_HEADER}")?;
        metadata.flush()?;

        let (sender, receiver) = mpsc::sync_channel(queue_capacity);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let worker_bytes = Arc::clone(&queued_bytes);
        let worker_dir = directory.clone();
        let worker = thread::Builder::new()
            .name("ironrdp-bitmap-dump".to_owned())
            .spawn(move || {
                run_worker(
                    &worker_dir,
                    metadata,
                    receiver,
                    &worker_bytes,
                    #[cfg(feature = "__test")]
                    before_write,
                )
            })?;

        Ok(Self {
            directory,
            sender: Some(sender),
            worker: Some(worker),
            queued_bytes,
            max_queued_bytes,
            first_frame_at: None,
            dropped_frames: 0,
            pending_drop: false,
        })
    }

    /// Resolved output directory receiving the BMP files and `frame_meta.psv`.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Number of frames dropped so far because the background write queue was full or over its byte budget.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Current queued and in-flight pixel bytes, exposed for deterministic integration tests.
    #[cfg(feature = "__test")]
    #[doc(hidden)]
    #[must_use]
    pub fn __test_queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }

    /// Queues an RGBA8888 framebuffer snapshot with a monotonic timestamp relative to the first frame.
    ///
    /// When `update_region` is `None`, the metadata records a full-frame update (`0x0` with `width` by `height`).
    pub fn dump_rgba_frame(
        &mut self,
        width: u16,
        height: u16,
        rgba_pixels: &[u8],
        update_region: Option<InclusiveRectangle>,
    ) -> io::Result<()> {
        let now = Instant::now();
        let first = *self.first_frame_at.get_or_insert(now);
        let timestamp_ms = u64::try_from(now.saturating_duration_since(first).as_millis()).unwrap_or(u64::MAX);
        self.dump_rgba_frame_at(timestamp_ms, width, height, rgba_pixels, update_region)
    }

    /// Queues an RGBA8888 framebuffer snapshot with an explicit `timestamp_ms` value for `FrameTime`.
    ///
    /// When `update_region` is `None`, the metadata records a full-frame update (`0x0` with `width` by `height`).
    pub fn dump_rgba_frame_at(
        &mut self,
        timestamp_ms: u64,
        width: u16,
        height: u16,
        rgba_pixels: &[u8],
        update_region: Option<InclusiveRectangle>,
    ) -> io::Result<()> {
        let (update_pos, update_size) = resolve_update_bounds(width, height, update_region)?;

        let expected_len = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|pixels| pixels.checked_mul(4 /* BGRA32 bytes per pixel */))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bitmap dump frame size overflow"))?;
        if rgba_pixels.len() != expected_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bitmap dump pixel buffer length does not match frame dimensions",
            ));
        }

        if self.sender.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bitmap dumper has already finished",
            ));
        }

        let frame_bytes = rgba_pixels.len();
        if !try_reserve_queue_bytes(&self.queued_bytes, frame_bytes, self.max_queued_bytes) {
            self.record_drop();
            return Ok(());
        }

        let (update_pos, update_size) = if self.pending_drop {
            ((0, 0), (width, height))
        } else {
            (update_pos, update_size)
        };

        let mut owned_pixels = Vec::new();
        if owned_pixels.try_reserve_exact(frame_bytes).is_err() {
            self.queued_bytes.fetch_sub(frame_bytes, Ordering::AcqRel);
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "unable to allocate bitmap dump frame buffer",
            ));
        }
        owned_pixels.extend_from_slice(rgba_pixels);

        let sample = FrameSample {
            timestamp_ms,
            width,
            height,
            update_pos,
            update_size,
            rgba_pixels: owned_pixels,
        };

        let send_result = self
            .sender
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "bitmap dumper has already finished"))?
            .try_send(sample);
        match send_result {
            Ok(()) => {
                self.pending_drop = false;
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.queued_bytes.fetch_sub(frame_bytes, Ordering::AcqRel);
                self.record_drop();
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.queued_bytes.fetch_sub(frame_bytes, Ordering::AcqRel);
                self.sender.take();
                // Disconnected means the receiver was already dropped because `run_worker` exited.
                match self.join_worker() {
                    Err(error) => Err(error),
                    Ok(_) => Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "bitmap dump writer stopped unexpectedly",
                    )),
                }
            }
        }
    }

    /// Flushes all queued frames, joins the writer thread, and returns the dump summary.
    pub fn finish(mut self) -> io::Result<BitmapDumpSummary> {
        self.sender.take();
        let frame_count = self.join_worker()?;
        Ok(BitmapDumpSummary {
            directory: self.directory.clone(),
            frame_count,
            dropped_frames: self.dropped_frames,
        })
    }

    fn record_drop(&mut self) {
        self.pending_drop = true;
        self.dropped_frames = self.dropped_frames.saturating_add(1);
        if self.dropped_frames == 1 {
            warn!(
                directory = %self.directory.display(),
                "Bitmap dump queue is full; dropping overflowing frames to avoid stalling the session",
            );
        } else {
            trace!(
                dropped_frames = self.dropped_frames,
                "Dropped bitmap dump frame while writer queue is full",
            );
        }
    }

    fn join_worker(&mut self) -> io::Result<u64> {
        let Some(worker) = self.worker.take() else {
            return Ok(0);
        };
        match worker.join() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("bitmap dump writer thread panicked")),
        }
    }
}

impl Drop for BitmapDumper {
    fn drop(&mut self) {
        self.sender.take();
        if let Err(error) = self.join_worker() {
            error!(directory = %self.directory.display(), %error, "Bitmap dump writer failed");
        }
    }
}

fn try_reserve_queue_bytes(queued_bytes: &AtomicUsize, frame_bytes: usize, max_queued_bytes: usize) -> bool {
    let mut current = queued_bytes.load(Ordering::Acquire);
    loop {
        let Some(next) = current.checked_add(frame_bytes) else {
            return false;
        };
        if current != 0 && max_queued_bytes < next {
            return false;
        }
        match queued_bytes.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

fn run_worker(
    directory: &Path,
    mut metadata: File,
    receiver: mpsc::Receiver<FrameSample>,
    queued_bytes: &AtomicUsize,
    #[cfg(feature = "__test")] mut before_write: Option<Box<dyn FnMut(u64) + Send>>,
) -> io::Result<u64> {
    let mut frame_index: u64 = 0;

    while let Ok(mut sample) = receiver.recv() {
        #[cfg(feature = "__test")]
        if let Some(hook) = before_write.as_mut() {
            hook(frame_index);
        }
        let frame_bytes = sample.rgba_pixels.len();
        let write_result = (|| -> io::Result<()> {
            for pixel in sample.rgba_pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }

            let file_name = format!("frame_{frame_index:04}.bmp");
            write_bmp_32bpp_top_down(
                &directory.join(&file_name),
                sample.width,
                sample.height,
                &sample.rgba_pixels,
            )?;
            write_metadata_row(
                &mut metadata,
                sample.timestamp_ms,
                sample.width,
                sample.height,
                &file_name,
                sample.update_pos,
                sample.update_size,
            )
        })();
        drop(sample);
        queued_bytes.fetch_sub(frame_bytes, Ordering::AcqRel);
        write_result?;
        frame_index += 1;
    }

    Ok(frame_index)
}

/// Creates a new file readable only by its owner on Unix, failing if the file already exists.
///
/// Desktop bitmaps may contain sensitive on-screen content, so files must not inherit a permissive
/// umask on Unix.
fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options.mode(0o600);
    }
    options.open(path)
}
