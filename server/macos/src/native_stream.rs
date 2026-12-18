use std::sync::{Arc, Mutex, Once, Weak};

use anyhow::{Context as _, anyhow, bail, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::{CFArray, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDataProvider, CGImage, CGPreflightScreenCaptureAccess, kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetDataSize, CVPixelBufferGetHeight,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, ns_string};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCFrameStatus, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoDisplayTime, SCStreamFrameInfoScaleFactor,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use tokio::sync::Notify;

use super::{Bounds, Capture, console_active, number, round_u32, stream_config};

/// Pixel representation produced by a [`WindowStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFormat {
    /// CPU-copied packed BGRA pixels for non-AVC clients and synthetic compositing.
    Bgra,
    /// Zero-copy 16-aligned full-range BT.709 NV12 (`420f`) GPU pixel buffer for VideoToolbox H.264.
    Avc420,
}

/// Thread-safe handle to an immutable ScreenCaptureKit `CVPixelBuffer`.
pub(crate) struct RetainedPixelBuffer(objc2_core_foundation::CFRetained<CVPixelBuffer>);

// SAFETY: ScreenCaptureKit delivers a distinct read-only `CVPixelBuffer` per sample callback and never
// mutates it afterwards; VideoToolbox and CoreVideo accept retained `CVPixelBuffer`s from any thread.
unsafe impl Send for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    pub(crate) fn as_pixel_buffer(&self) -> &CVPixelBuffer {
        &self.0
    }
}

/// A zero-copy captured window frame ready for hardware H.264 encoding.
pub(crate) struct VideoFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) aligned_width: u32,
    pub(crate) aligned_height: u32,
    pub(crate) buffer: RetainedPixelBuffer,
}

pub(crate) struct WindowStream {
    id: u32,
    pid: i32,
    format: CaptureFormat,
    width: u32,
    height: u32,
    aligned_width: u32,
    aligned_height: u32,
    discovery: Once,
    frames: Mutex<Frames>,
    running: Mutex<Option<Running>>,
}

struct Running {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
}

// SAFETY: SCStream has no queue affinity.
// Only ownership moves from the discovery callback to the controller for shutdown.
// Output callbacks access the frame slot through a weak reference and a mutex.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: The stream and output are retained through the stop request.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

impl WindowStream {
    pub(crate) fn new((id, pid, pixels): (u32, i32, Bounds), format: CaptureFormat, ready: Arc<Notify>) -> Arc<Self> {
        let aligned_width = match format {
            CaptureFormat::Avc420 => pixels.width.next_multiple_of(16),
            CaptureFormat::Bgra => pixels.width,
        };
        let aligned_height = match format {
            CaptureFormat::Avc420 => pixels.height.next_multiple_of(16),
            CaptureFormat::Bgra => pixels.height,
        };
        Arc::new(Self {
            id,
            pid,
            format,
            width: pixels.width,
            height: pixels.height,
            aligned_width,
            aligned_height,
            discovery: Once::new(),
            frames: Mutex::new(Frames {
                ready,
                display_time: 0,
                latest: None,
                latest_video: None,
                last_video_digest: None,
                alpha: None,
                failure: None,
            }),
            running: Mutex::default(),
        })
    }

    pub(crate) fn matches(&self, (id, pid, pixels): (u32, i32, Bounds), format: CaptureFormat) -> bool {
        self.id == id
            && self.pid == pid
            && self.format == format
            && self.width == pixels.width
            && self.height == pixels.height
    }

    pub(crate) fn format(&self) -> CaptureFormat {
        self.format
    }

    pub(crate) fn take(&self) -> Option<Capture> {
        self.frames.lock().ok()?.latest.take()
    }

    pub(crate) fn take_video(&self) -> Option<VideoFrame> {
        self.frames.lock().ok()?.latest_video.take()
    }

    pub(crate) fn has_video_frame(&self) -> bool {
        self.frames
            .lock()
            .ok()
            .is_some_and(|frames| frames.latest_video.is_some())
    }

    pub(crate) fn take_alpha(&self) -> Option<Vec<u8>> {
        self.frames.lock().ok()?.alpha.take()
    }

    pub(crate) fn restore_alpha(&self, alpha: Vec<u8>) {
        if let Ok(mut frames) = self.frames.lock()
            && frames.failure.is_none()
            && frames.alpha.is_none()
        {
            frames.alpha = Some(alpha);
            frames.ready.notify_one();
        }
    }

    pub(crate) fn has_alpha(&self) -> bool {
        self.frames.lock().ok().is_some_and(|frames| frames.alpha.is_some())
    }

    pub(crate) fn invalidate_video_digest(&self) {
        if let Ok(mut frames) = self.frames.lock() {
            frames.last_video_digest = None;
        }
    }

    pub(crate) fn has_new_frame(&self, unchanged: impl FnOnce(&Capture) -> bool) -> bool {
        let Ok(mut frames) = self.frames.lock() else {
            return false;
        };
        if frames.latest_video.is_some() || frames.alpha.is_some() {
            return true;
        }
        // Empty the slot under the same lock so the next changed sample sends a notification.
        if frames.latest.as_ref().is_some_and(unchanged) {
            frames.latest = None;
        }
        frames.latest.is_some()
    }

    pub(crate) fn publish(&self, time: u64, image: Capture) {
        if let Ok(mut frames) = self.frames.lock()
            && frames.failure.is_none()
            && frames.display_time < time
        {
            frames.display_time = time;
            if frames.latest.replace(image).is_none() {
                frames.ready.notify_one();
            }
        }
    }

    pub(crate) fn publish_video(&self, time: u64, frame: VideoFrame, digest: Option<(u64, u64)>) {
        if let Ok(mut frames) = self.frames.lock()
            && frames.failure.is_none()
            && frames.display_time < time
        {
            frames.display_time = time;
            // ScreenCaptureKit repeats full-frame samples at display rate on idle windows.
            // Drop unchanged frames before they wake the controller or consume VideoToolbox and EGFX capacity.
            if digest.is_some() && frames.last_video_digest == digest {
                return;
            }
            frames.last_video_digest = digest;
            if frames.latest_video.replace(frame).is_none() {
                frames.ready.notify_one();
            }
        }
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.frames.lock().ok()?.failure.clone()
    }

    fn failed(&self, reason: String) {
        if let Ok(mut frames) = self.frames.lock() {
            frames.failure.get_or_insert(reason);
            frames.latest = None;
            frames.latest_video = None;
            frames.alpha = None;
        }
    }

    pub(crate) fn start_capture(self: &Arc<Self>) {
        self.discovery.call_once(|| {
            if !console_active() || !CGPreflightScreenCaptureAccess() {
                self.failed("active console and Screen Recording permission required".into());
                return;
            }
            let owner = Arc::downgrade(self);
            let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
                let Some(owner) = owner.upgrade() else { return };
                // SAFETY: ScreenCaptureKit lends both nullable arguments to the callback.
                if let Some(error) = unsafe { error.as_ref() } {
                    owner.failed(format!("window discovery failed: {error}"));
                    return;
                }
                // SAFETY: A non-null content object lives until this callback returns.
                let Some(content) = (unsafe { content.as_ref() }) else {
                    owner.failed("shareable content unavailable".into());
                    return;
                };
                if let Err(error) = owner.start(content) {
                    owner.failed(error.to_string());
                }
            });
            // Include covered windows and leave visibility decisions to the controller.
            // SAFETY: ScreenCaptureKit copies the block, which owns only a weak reference.
            unsafe {
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    true, false, &handler,
                )
            };
        });
    }

    fn output(self: &Arc<Self>) -> Retained<Output> {
        let output = Output::alloc().set_ivars(Arc::downgrade(self));
        // SAFETY: The NSObject subclass has initialized ivars and inherits init.
        unsafe { msg_send![super(output), init] }
    }

    fn start(self: &Arc<Self>, content: &SCShareableContent) -> anyhow::Result<()> {
        ensure!(
            console_active() && CGPreflightScreenCaptureAccess(),
            "active console and Screen Recording permission required"
        );
        // SAFETY: The framework supplied this snapshot to the discovery callback.
        let windows = unsafe { content.windows() };
        let window = windows
            .iter()
            // SAFETY: The window belongs to this snapshot.
            .find(|window| unsafe { window.windowID() } == self.id)
            .context("window unavailable for capture")?;
        // SAFETY: The window is retained while querying its owner.
        let app = unsafe { window.owningApplication() }.context("window owner unavailable")?;
        // SAFETY: The application is retained while querying its process ID.
        ensure!(unsafe { app.processID() } == self.pid, "window owner changed");

        // UNTESTED: Verify on a logged-in Mac that covering a document, opening sheets or showing menus
        // never adds another window's pixels to its stream.
        // SAFETY: Only this window from the discovery snapshot belongs to the filter.
        let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };
        ensure!(self.width != 0 && self.height != 0, "empty window capture size");
        let config = stream_config(
            usize::try_from(self.aligned_width)?,
            usize::try_from(self.aligned_height)?,
            false,
        );
        match self.format {
            CaptureFormat::Avc420 => {
                // SAFETY: The timescale is positive.
                let interval = unsafe { objc2_core_media::CMTime::new(1, 60) };
                // SAFETY: The configuration is private until the stream is created.
                unsafe { config.setMinimumFrameInterval(interval) };
                let dest = CGRect::new(
                    CGPoint::ZERO,
                    CGSize::new(f64::from(self.width), f64::from(self.height)),
                );
                // SAFETY: Places unstretched window pixels at (0, 0) inside the 16-aligned NV12 surface.
                unsafe { config.setDestinationRect(dest) };
                // SAFETY: MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 YUV420p for AVC420.
                unsafe { config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) };
                // SAFETY: `kCGDisplayStreamYCbCrMatrix_ITU_R_709_2` is an immutable `'static` CFString constant.
                let matrix = unsafe { kCGDisplayStreamYCbCrMatrix_ITU_R_709_2 };
                // SAFETY: The static matrix outlives the stream configuration.
                unsafe { config.setColorMatrix(matrix) };
                // SAFETY: Four buffers allow capture, GPU encode, and one pending frame without stalling SCStream.
                unsafe { config.setQueueDepth(4) };
            }
            CaptureFormat::Bgra => {
                // Capturing large windows at display rate stalls WindowServer queries on the BGRA path.
                if u64::from(self.width) * u64::from(self.height) >= 1024 * 1024 {
                    // SAFETY: The timescale is positive.
                    let interval = unsafe { objc2_core_media::CMTime::new(1, 30) };
                    // SAFETY: The configuration is private until the stream is created.
                    unsafe { config.setMinimumFrameInterval(interval) };
                }
                // SAFETY: This configuration belongs to the selected window and is not in use yet.
                unsafe { config.setPixelFormat(kCVPixelFormatType_32BGRA) };
                // SAFETY: Three buffers allow capture, delivery, and a pending frame without a long backlog.
                unsafe { config.setQueueDepth(3) };
            }
        }
        // SAFETY: The configuration is private until the stream is created.
        unsafe { config.setIgnoreShadowsSingleWindow(true) };
        // SAFETY: Children have independent streams.
        unsafe { config.setIncludeChildWindows(false) };
        // UNTESTED: Compare fine text at 200% with a Retina reference to detect upscaled point-sized capture.
        // SAFETY: Best requests backing detail before scaling into the requested pixel dimensions.
        unsafe { config.setCaptureResolution(SCCaptureResolutionType::Best) };
        // SAFETY: ScreenCaptureKit scales the entire independent window into destinationRect/surface.
        unsafe { config.setScalesToFit(true) };
        // SAFETY: Independently rounded dimensions must fill the target rectangle without letterboxing.
        unsafe { config.setPreservesAspectRatio(false) };
        let output = self.output();
        // SAFETY: The filter and configuration belong to this window and we retain the delegate.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        let queue = DispatchQueue::new("com.devolutions.ironrdp.window", DispatchQueueAttr::SERIAL);
        // SAFETY: The serial queue delivers screen samples to the retained output.
        let result = unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        };
        result.map_err(|error| anyhow!("cannot add window stream output: {error}"))?;
        let owner = Arc::downgrade(self);
        let starting = stream.clone();
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: A non-null error is valid until the callback returns.
            if let Some(error) = unsafe { error.as_ref() } {
                if let Some(owner) = owner.upgrade() {
                    owner.failed(format!("cannot start window stream: {error}"));
                }
            } else if owner.upgrade().is_none() {
                // A stop request can race startup if the client disconnects during discovery.
                // SAFETY: The block retains this stream until its successful start callback returns.
                unsafe { starting.stopCaptureWithCompletionHandler(None) };
            }
        });
        // UNTESTED: Close a window or disconnect during startup and check that its stream releases its buffers.
        // SAFETY: The stream has an output and ScreenCaptureKit copies the completion block.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        if self.format == CaptureFormat::Avc420 {
            self.capture_initial_alpha(&filter)?;
        }
        let running = Running {
            stream,
            _output: output,
        };
        *self
            .running
            .lock()
            .map_err(|_| anyhow!("window stream lock poisoned"))? = Some(running);
        Ok(())
    }

    /// Captures the window's opacity plane once so an `ARgb` H.264 surface preserves macOS rounded corners.
    fn capture_initial_alpha(self: &Arc<Self>, filter: &SCContentFilter) -> anyhow::Result<()> {
        let width = usize::try_from(self.width)?;
        let height = usize::try_from(self.height)?;
        let config = stream_config(width, height, false);
        // SAFETY: The configuration is private until passed to SCScreenshotManager.
        unsafe { config.setPixelFormat(kCVPixelFormatType_32BGRA) };
        // SAFETY: Match the window stream geometry and shadow settings exactly.
        unsafe { config.setIgnoreShadowsSingleWindow(true) };
        // SAFETY: Children have independent streams.
        unsafe { config.setIncludeChildWindows(false) };
        // SAFETY: Best matches the backing resolution used by the video stream.
        unsafe { config.setCaptureResolution(SCCaptureResolutionType::Best) };
        // SAFETY: Scale the independent window into the exact pixel dimensions.
        unsafe { config.setScalesToFit(true) };
        // SAFETY: Avoid letterboxing on independently rounded dimensions.
        unsafe { config.setPreservesAspectRatio(false) };
        let owner = Arc::downgrade(self);
        let id = self.id;
        let on_image = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
            let Some(owner) = owner.upgrade() else { return };
            // SAFETY: ScreenCaptureKit lends the non-null image for the duration of this callback.
            let alpha = unsafe { image.as_ref() }.and_then(|img| extract_alpha_plane(img, width, height));
            let alpha = match alpha {
                Some(alpha) => alpha,
                None => {
                    // SAFETY: ScreenCaptureKit lends the non-null error for the duration of this callback.
                    let reason = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                    tracing::debug!(
                        id,
                        ?reason,
                        "Initial window alpha capture unavailable; defaulting opaque"
                    );
                    vec![0xFF; width.saturating_mul(height)]
                }
            };
            if let Ok(mut frames) = owner.frames.lock()
                && frames.failure.is_none()
            {
                frames.alpha = Some(alpha);
                frames.ready.notify_one();
            }
        });
        // SAFETY: The filter, configuration, and handler are valid for the asynchronous capture request.
        unsafe {
            SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                filter,
                &config,
                Some(&on_image),
            );
        }
        Ok(())
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the ivars are thread-safe.
    #[unsafe(super = NSObject)]
    #[name = "IronRDPWindowStreamOutput"]
    #[ivars = Weak<WindowStream>]
    struct Output;

    // SAFETY: NSObject supplies the required methods.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: The selector and signature match SCStreamDelegate.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            if let Some(owner) = self.ivars().upgrade() {
                owner.failed(format!("window stream stopped: {error}"));
            }
        }
    }

    // SAFETY: The selector and signature match SCStreamOutput.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen
                && let Some(owner) = self.ivars().upgrade()
            {
                match owner.format {
                    CaptureFormat::Bgra => match read_sample(&owner, sample) {
                        Ok(Some((time, image))) => owner.publish(time, image),
                        Ok(None) => {}
                        Err(error) => owner.failed(error.to_string()),
                    },
                    CaptureFormat::Avc420 => match read_video_sample(&owner, sample) {
                        Ok(Some((time, frame, digest))) => owner.publish_video(time, frame, digest),
                        Ok(None) => {}
                        Err(error) => owner.failed(error.to_string()),
                    },
                }
            }
        }
    }
);

type VideoSample = (u64, VideoFrame, Option<(u64, u64)>);

fn read_video_sample(owner: &WindowStream, sample: &CMSampleBuffer) -> anyhow::Result<Option<VideoSample>> {
    // SAFETY: ScreenCaptureKit lends the sample for the duration of the output callback.
    if !unsafe { sample.is_valid() } {
        return Ok(None);
    }
    // SAFETY: The valid screen sample has an attachment dictionary for each image.
    let attachments = unsafe { sample.sample_attachments_array(false) }.context("missing stream frame metadata")?;
    // SAFETY: CFArray and CFDictionary are toll-free bridged and SCStreamFrameInfo keys are strings.
    let entries: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*core::ptr::from_ref::<CFArray>(&attachments).cast() };
    let info = entries.firstObject().context("missing stream frame info")?;
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let status = number(&info, unsafe { SCStreamFrameInfoStatus }).context("missing stream frame status")?;
    match SCFrameStatus(isize::try_from(status)?) {
        SCFrameStatus::Complete => {}
        SCFrameStatus::Stopped => bail!("window stream stopped"),
        _ => return Ok(None),
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let time = number(&info, unsafe { SCStreamFrameInfoDisplayTime }).context("missing stream frame time")?;
    // SAFETY: A complete screen sample carries a CoreVideo pixel buffer.
    let buffer = unsafe { sample.image_buffer() }.context("missing window pixel buffer")?;
    ensure!(
        CVPixelBufferGetPixelFormatType(&buffer) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        "unexpected video pixel format {:#x}",
        CVPixelBufferGetPixelFormatType(&buffer)
    );
    let buf_w = CVPixelBufferGetWidth(&buffer);
    let buf_h = CVPixelBufferGetHeight(&buffer);
    ensure!(
        buf_w == usize::try_from(owner.aligned_width)? && buf_h == usize::try_from(owner.aligned_height)?,
        "video pixel buffer is {buf_w}x{buf_h}, expected {}x{}",
        owner.aligned_width,
        owner.aligned_height
    );
    let digest = hash_nv12(&buffer, owner.width, owner.height);
    Ok(Some((
        u64::try_from(time)?,
        VideoFrame {
            width: owner.width,
            height: owner.height,
            aligned_width: owner.aligned_width,
            aligned_height: owner.aligned_height,
            buffer: RetainedPixelBuffer(buffer),
        },
        digest,
    )))
}

fn read_sample(owner: &WindowStream, sample: &CMSampleBuffer) -> anyhow::Result<Option<(u64, Capture)>> {
    // SAFETY: ScreenCaptureKit lends the sample for the duration of the output callback.
    if !unsafe { sample.is_valid() } {
        return Ok(None);
    }
    // SAFETY: The valid screen sample has an attachment dictionary for each image.
    let attachments = unsafe { sample.sample_attachments_array(false) }.context("missing stream frame metadata")?;
    // SAFETY: CFArray and CFDictionary are toll-free bridged and SCStreamFrameInfo keys are strings.
    let entries: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*core::ptr::from_ref::<CFArray>(&attachments).cast() };
    let info = entries.firstObject().context("missing stream frame info")?;
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let status = number(&info, unsafe { SCStreamFrameInfoStatus }).context("missing stream frame status")?;
    match SCFrameStatus(isize::try_from(status)?) {
        SCFrameStatus::Complete => {}
        SCFrameStatus::Stopped => bail!("window stream stopped"),
        _ => return Ok(None),
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let time = number(&info, unsafe { SCStreamFrameInfoDisplayTime }).context("missing stream frame time")?;
    let content = content_rect(&info).context("invalid window content rectangle")?;
    ensure!(
        content.width == owner.width && content.height == owner.height,
        "window stream content is {}x{}, expected {}x{}",
        content.width,
        content.height,
        owner.width,
        owner.height
    );
    // SAFETY: A complete screen sample carries a CoreVideo pixel buffer.
    let buffer = unsafe { sample.image_buffer() }.context("missing window pixel buffer")?;
    let bgra = copy_pixels(&buffer, content).context("invalid window pixel buffer")?;
    Ok(Some((
        u64::try_from(time)?,
        Capture {
            id: owner.id,
            width: owner.width,
            height: owner.height,
            bgra,
        },
    )))
}

/// Computes a 128-bit digest over the active luma and chroma pixels of an NV12 pixel buffer.
///
/// Only the visible `width` by `height` region is hashed so 16-pixel encoder padding and row
/// strides cannot trigger false updates.
fn hash_nv12(buffer: &CVPixelBuffer, width: u32, height: u32) -> Option<(u64, u64)> {
    let active_w = usize::try_from(width).ok()?;
    let active_h = usize::try_from(height).ok()?;
    if CVPixelBufferGetPlaneCount(buffer) < 2 {
        return None;
    }
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: The retained buffer stays alive through the matching unlock below.
    if unsafe { CVPixelBufferLockBaseAddress(buffer, flags) } != kCVReturnSuccess {
        return None;
    }
    let digest = hash_locked_nv12(buffer, active_w, active_h);
    // SAFETY: No reference into the locked planes escapes `hash_locked_nv12`.
    let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(buffer, flags) };
    (unlocked == kCVReturnSuccess).then_some(digest).flatten()
}

fn hash_locked_nv12(buffer: &CVPixelBuffer, active_w: usize, active_h: usize) -> Option<(u64, u64)> {
    let mut state = [
        0x243F_6A88_85A3_08D3u64,
        0x1319_8A2E_0370_7344,
        0xA409_3822_299F_31D0,
        0x082E_FA98_EC4E_6C89,
    ];
    let planes = [
        (0usize, active_w, active_h, 1usize),
        (1usize, active_w.div_ceil(2) * 2, active_h.div_ceil(2), 2usize),
    ];
    for (plane, cols_wanted, rows_wanted, bytes_per_sample) in planes {
        let base = CVPixelBufferGetBaseAddressOfPlane(buffer, plane);
        if base.is_null() {
            return None;
        }
        let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane);
        let plane_cols = CVPixelBufferGetWidthOfPlane(buffer, plane).checked_mul(bytes_per_sample)?;
        let plane_rows = CVPixelBufferGetHeightOfPlane(buffer, plane);
        let cols = cols_wanted.min(plane_cols);
        let rows = rows_wanted.min(plane_rows);
        let len = rows.checked_mul(stride)?;
        if stride < cols || isize::try_from(len).is_err() {
            return None;
        }
        for row_idx in 0..rows {
            // SAFETY: `row_idx * stride <= rows * stride`, which stays within the read-locked plane.
            let line = unsafe { base.cast::<u8>().add(row_idx * stride) };
            // SAFETY: `cols <= stride`, so `line..line + cols` stays within this initialized row.
            let row = unsafe { core::slice::from_raw_parts(line, cols) };
            mix_bytes(&mut state, row);
        }
        state[plane] ^= 0x517C_C1B7_2722_0A95;
    }
    Some((
        splitmix64(state[0] ^ state[2].rotate_left(31)),
        splitmix64(state[1] ^ state[3].rotate_left(29)),
    ))
}

fn mix_bytes(state: &mut [u64; 4], bytes: &[u8]) {
    const P0: u64 = 0x9E37_79B9_7F4A_7C15;
    const P1: u64 = 0xBF58_476D_1CE4_E5B9;
    const P2: u64 = 0x94D0_49BB_1331_11EB;
    const P3: u64 = 0xD6E8_FEB8_6659_FD93;
    let chunks = bytes.chunks_exact(32);
    let remainder = chunks.remainder();
    for chunk in chunks {
        let w0 = u64::from_ne_bytes(chunk[0..8].try_into().expect("32-byte chunk"));
        let w1 = u64::from_ne_bytes(chunk[8..16].try_into().expect("32-byte chunk"));
        let w2 = u64::from_ne_bytes(chunk[16..24].try_into().expect("32-byte chunk"));
        let w3 = u64::from_ne_bytes(chunk[24..32].try_into().expect("32-byte chunk"));
        state[0] = (state[0] ^ w0).wrapping_mul(P0);
        state[1] = (state[1] ^ w1).wrapping_mul(P1);
        state[2] = (state[2] ^ w2).wrapping_mul(P2);
        state[3] = (state[3] ^ w3).wrapping_mul(P3);
    }
    let words = remainder.chunks_exact(8);
    let tail = words.remainder();
    for (idx, word) in words.enumerate() {
        let w = u64::from_ne_bytes(word.try_into().expect("8-byte chunk"));
        state[idx] = (state[idx] ^ w).wrapping_mul(P0);
    }
    if !tail.is_empty() {
        let mut buf = [0u8; 8];
        buf[..tail.len()].copy_from_slice(tail);
        state[3] = (state[3] ^ u64::from_ne_bytes(buf)).wrapping_mul(P3);
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[derive(Clone, Copy)]
struct PixelRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn content_rect(info: &NSDictionary<NSString, AnyObject>) -> Option<PixelRect> {
    // SAFETY: The attachment keys are immutable ScreenCaptureKit constants.
    let scale = info.objectForKey(unsafe { SCStreamFrameInfoScaleFactor })?;
    let scale = scale.downcast::<NSNumber>().ok()?.doubleValue();
    if !(1.0..=4.0).contains(&scale) {
        return None;
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let value = info.objectForKey(unsafe { SCStreamFrameInfoContentRect })?;
    let dict = value.downcast::<NSDictionary>().ok()?;
    // SAFETY: The CGRect dictionary has NSString keys and we check each value's class.
    let dict: &NSDictionary<NSString, AnyObject> = unsafe { &*Retained::as_ptr(&dict).cast() };
    // The rectangle is already scaled into surface points, not the window's original points.
    let pixels = |key: &NSString| {
        let value = dict.objectForKey(key)?.downcast::<NSNumber>().ok()?.doubleValue() * scale;
        (0.0..=f64::from(u32::MAX)).contains(&value).then(|| round_u32(value))
    };
    Some(PixelRect {
        x: pixels(ns_string!("X"))?,
        y: pixels(ns_string!("Y"))?,
        width: pixels(ns_string!("Width"))?,
        height: pixels(ns_string!("Height"))?,
    })
}

fn copy_pixels(buffer: &CVPixelBuffer, content: PixelRect) -> Option<Vec<u8>> {
    let x = usize::try_from(content.x).ok()?;
    let y = usize::try_from(content.y).ok()?;
    let width = usize::try_from(content.width).ok()?;
    let height = usize::try_from(content.height).ok()?;
    let bottom = y.checked_add(height)?;
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA
        || CVPixelBufferGetWidth(buffer) < x.checked_add(width)?
        || CVPixelBufferGetHeight(buffer) < bottom
        || width == 0
        || height == 0
    {
        return None;
    }
    let row = width.checked_mul(4)?;
    let offset = x.checked_mul(4)?;
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let len = stride.checked_mul(bottom)?;
    if stride < offset.checked_add(row)? || CVPixelBufferGetDataSize(buffer) < len || isize::try_from(len).is_err() {
        return None;
    }
    let mut bytes = Vec::with_capacity(row * height);
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: The retained buffer stays alive through the matching unlock.
    if unsafe { CVPixelBufferLockBaseAddress(buffer, flags) } != kCVReturnSuccess {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(buffer);
    if !base.is_null() {
        for line_index in y..bottom {
            // SAFETY: Each packed BGRA row fits in the checked read-locked allocation.
            let line = unsafe { base.cast::<u8>().add(line_index * stride + offset) };
            // SAFETY: Read only the initialized pixels, not the padding at the end of the row.
            bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(line, row) });
        }
    }
    // SAFETY: No reference into the buffer escapes the read lock.
    let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(buffer, flags) };
    (!base.is_null() && unlocked == kCVReturnSuccess).then_some(bytes)
}

struct Frames {
    ready: Arc<Notify>,
    display_time: u64,
    latest: Option<Capture>,
    latest_video: Option<VideoFrame>,
    last_video_digest: Option<(u64, u64)>,
    alpha: Option<Vec<u8>>,
    failure: Option<String>,
}

fn extract_alpha_plane(image: &CGImage, expected_w: usize, expected_h: usize) -> Option<Vec<u8>> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let stride = CGImage::bytes_per_row(Some(image));
    if CGImage::bits_per_pixel(Some(image)) != 32 || width != expected_w || height != expected_h {
        return None;
    }
    let row_bytes = width.checked_mul(4)?;
    let total_bytes = stride.checked_mul(height)?;
    if stride < row_bytes {
        return None;
    }
    let provider = CGImage::data_provider(Some(image))?;
    let data = CGDataProvider::data(Some(&provider))?;
    let len = usize::try_from(data.length()).ok()?;
    let ptr = data.byte_ptr();
    if ptr.is_null() || len < total_bytes {
        return None;
    }
    // SAFETY: `data` is retained for this function and owns `len >= total_bytes` immutable bytes.
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    let mut alpha = Vec::with_capacity(width.checked_mul(height)?);
    for y in 0..height {
        let row = &bytes[y * stride..y * stride + row_bytes];
        for pixel in row.chunks_exact(4) {
            alpha.push(pixel[3]);
        }
    }
    Some(alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> Capture {
        Capture {
            id: 7,
            width: 2,
            height: 1,
            bgra: vec![value; 8],
        }
    }

    // oracle: mutant a retained ScreenCaptureKit output keeps the stream alive after disconnect
    #[test]
    fn a_pending_callback_does_not_keep_its_stream_alive() {
        let stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Bgra, Arc::default());
        let output = stream.output();
        let weak = Arc::downgrade(&stream);
        drop(stream);
        assert!(weak.upgrade().is_none());
        drop(output);
    }

    // oracle: reference CoreVideo packed BGRA with two four-byte pixels and four padding bytes per row
    #[test]
    fn a_stream_frame_contains_every_pixel_without_row_padding() {
        use core::ptr::NonNull;

        use objc2_core_foundation::CFRetained;
        use objc2_core_video::CVPixelBufferCreateWithBytes;

        let mut pixels = [
            1u8, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0,
        ];
        let mut raw = core::ptr::null_mut();
        // SAFETY: The two twelve-byte rows outlive the buffer and raw is a valid out pointer.
        let result = unsafe {
            CVPixelBufferCreateWithBytes(
                None,
                2,
                2,
                kCVPixelFormatType_32BGRA,
                NonNull::from(&mut pixels).cast(),
                12,
                None,
                core::ptr::null_mut(),
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(result, kCVReturnSuccess);
        // SAFETY: CoreVideo returned a new owned pixel buffer.
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
        let bounds = PixelRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        assert_eq!(copy_pixels(&buffer, bounds).unwrap(), (1..=16).collect::<Vec<u8>>());
        assert!(copy_pixels(&buffer, PixelRect { x: 1, ..bounds }).is_none());

        // oracle: reference the bottom-right pixel of the same image at two pixels per point
        let half = NSNumber::new_f64(0.5);
        let rect = NSDictionary::<NSString, NSNumber>::from_slices(
            &[
                ns_string!("X"),
                ns_string!("Y"),
                ns_string!("Width"),
                ns_string!("Height"),
            ],
            &[&half, &half, &half, &half],
        );
        // SAFETY: Both keys are immutable ScreenCaptureKit constants.
        let key = unsafe { SCStreamFrameInfoContentRect };
        // SAFETY: As above.
        let scale = unsafe { SCStreamFrameInfoScaleFactor };
        let info = NSDictionary::<NSString, AnyObject>::from_slices(&[key, scale], &[&rect, &NSNumber::new_u32(2)]);
        let content = content_rect(&info).unwrap();
        assert_eq!(copy_pixels(&buffer, content).unwrap(), [13, 14, 15, 16]);
    }

    const TARGET: Bounds = Bounds {
        x: 0,
        y: 0,
        width: 2,
        height: 1,
    };

    // oracle: mutant moving an obscured document restarts its stream or a replacement inherits the old stream
    #[test]
    fn only_a_move_preserves_stream_identity() {
        let stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Bgra, Arc::default());
        let moved = Bounds {
            x: -810,
            y: 38,
            ..TARGET
        };
        assert!(stream.matches((7, 42, moved), CaptureFormat::Bgra));
        assert!(!stream.matches((7, 42, TARGET), CaptureFormat::Avc420));
        assert!(!stream.matches((8, 42, TARGET), CaptureFormat::Bgra));
        assert!(!stream.matches((7, 43, TARGET), CaptureFormat::Bgra));
        assert!(!stream.matches((7, 42, Bounds { width: 3, ..TARGET }), CaptureFormat::Bgra));
        assert!(!stream.matches((7, 42, Bounds { height: 2, ..TARGET }), CaptureFormat::Bgra));
    }

    // oracle: mutant a late sample revives a failed stream or masks the first failure
    #[test]
    fn a_stopped_stream_discards_pending_and_late_frames() {
        let stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Bgra, Arc::default());
        stream.publish(10, frame(1));
        stream.failed("capture interrupted".into());
        stream.publish(12, frame(2));
        stream.failed("stream stopped".into());
        assert_eq!(stream.failure().as_deref(), Some("capture interrupted"));
        assert!(stream.take().is_none());
    }

    // oracle: mutant the only complete frame of a static document expires during graphics backpressure
    // oracle: reference Preview continued painting after the final wheel event with no further input.
    #[tokio::test]
    async fn a_slow_reader_gets_the_newest_complete_frame_once() {
        let ready = Arc::new(Notify::new());
        let stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Bgra, Arc::clone(&ready));
        stream.publish(10, frame(1));
        stream.publish(14, frame(2));
        stream.publish(12, frame(3));
        tokio::select! {
            biased;
            () = ready.notified() => {}
            () = core::future::ready(()) => panic!("frame needs another desktop poll"),
        }
        assert_eq!(stream.take().unwrap().bgra, [2; 8]);
        assert!(stream.take().is_none());
        assert!(stream.failure().is_none());
    }

    // oracle: reference CoreVideo 420f planar NV12 buffer with encoder alignment padding and single-pixel mutations
    #[test]
    fn nv12_digest_ignores_padding_and_detects_single_pixel_changes() {
        use core::ptr::NonNull;

        use objc2_core_foundation::CFRetained;
        use objc2_core_video::CVPixelBufferCreate;

        let mut raw = core::ptr::null_mut();
        // SAFETY: `raw` is a valid out pointer for a 32x16 420f pixel buffer.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                32,
                16,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        // SAFETY: CoreVideo returned a new owned pixel buffer.
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };

        let write_byte = |plane: usize, x: usize, y: usize, value: u8| {
            let flags = CVPixelBufferLockFlags::empty();
            // SAFETY: The buffer is owned locally and unlocked before returning.
            let locked = unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) };
            assert_eq!(locked, kCVReturnSuccess);
            let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
            // SAFETY: Coordinates stay within the allocated 32x16 planar buffer.
            let ptr = unsafe { base.add(y * stride + x) };
            // SAFETY: The plane is exclusively write-locked for this test buffer.
            unsafe { *ptr = value };
            // SAFETY: Matches the lock above.
            let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };
            assert_eq!(unlocked, kCVReturnSuccess);
        };

        // Visible region is 18x10 inside the 32x16 16-aligned buffer.
        let initial = hash_nv12(&buffer, 18, 10).expect("valid NV12 digest");
        // Mutating padding outside the visible 18x10 area must not change the digest.
        write_byte(0, 20, 0, 0xFF);
        write_byte(0, 0, 12, 0xFF);
        write_byte(1, 20, 0, 0xFF);
        assert_eq!(hash_nv12(&buffer, 18, 10), Some(initial));

        // Mutating a single visible luma pixel must change the digest.
        write_byte(0, 17, 9, 0x7F);
        let after_luma = hash_nv12(&buffer, 18, 10).expect("valid NV12 digest");
        assert_ne!(after_luma, initial);

        // Mutating a single visible chroma byte must change the digest.
        write_byte(1, 17, 4, 0x55);
        let after_chroma = hash_nv12(&buffer, 18, 10).expect("valid NV12 digest");
        assert_ne!(after_chroma, after_luma);
    }
}
