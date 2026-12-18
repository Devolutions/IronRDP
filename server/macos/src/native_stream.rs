use core::ptr::NonNull;
use std::sync::{Arc, Mutex, Once, Weak};

use anyhow::{Context as _, anyhow, bail, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::{CFArray, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGPreflightScreenCaptureAccess,
    kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetDataSize, CVPixelBufferGetHeight,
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
pub(crate) struct RetainedPixelBuffer(CFRetained<CVPixelBuffer>);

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

    fn publish_initial_avc(&self, alpha: Vec<u8>, video: Option<(VideoFrame, Option<(u64, u64)>)>) {
        if let Ok(mut frames) = self.frames.lock()
            && frames.failure.is_none()
        {
            frames.alpha = Some(alpha);
            // Keep `display_time == 0` so the first live SCStream sample always supersedes the seed.
            if frames.display_time == 0
                && frames.latest_video.is_none()
                && let Some((frame, digest)) = video
            {
                frames.last_video_digest = digest;
                frames.latest_video = Some(frame);
            }
            frames.ready.notify_one();
        }
    }

    fn publish_initial_bgra(&self, image: Capture) {
        if let Ok(mut frames) = self.frames.lock()
            && frames.failure.is_none()
            && frames.display_time == 0
            && frames.latest.is_none()
        {
            frames.latest = Some(image);
            frames.ready.notify_one();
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
        self.capture_initial_frame(&filter)?;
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

    /// Captures a one-shot window image at stream startup.
    ///
    /// Static or suspended macOS windows (such as modal sheets or floating chrome) can emit only
    /// `SCFrameStatus::Idle` or `SCFrameStatus::Suspended` until redrawn, so this seeds frame 0
    /// alongside the `ARgb` rounded-corner opacity plane whenever `SCStream` has not yet delivered
    /// a live `Complete` sample.
    fn capture_initial_frame(self: &Arc<Self>, filter: &SCContentFilter) -> anyhow::Result<()> {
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
            let image = unsafe { image.as_ref() };
            match owner.format {
                CaptureFormat::Avc420 => {
                    let needs_video = owner.frames.lock().ok().is_some_and(|frames| {
                        frames.failure.is_none() && frames.display_time == 0 && frames.latest_video.is_none()
                    });
                    let alpha = image.and_then(|img| extract_alpha_plane(img, width, height));
                    let alpha = match alpha {
                        Some(alpha) => alpha,
                        None => {
                            // SAFETY: ScreenCaptureKit lends the non-null error for the duration of this callback.
                            let reason = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                            tracing::debug!(
                                id,
                                ?reason,
                                "Initial window capture unavailable; defaulting alpha opaque"
                            );
                            vec![0xFF; width.saturating_mul(height)]
                        }
                    };
                    let video = if needs_video {
                        image.and_then(|img| {
                            cgimage_to_nv12(
                                img,
                                owner.width,
                                owner.height,
                                owner.aligned_width,
                                owner.aligned_height,
                            )
                        })
                    } else {
                        None
                    };
                    owner.publish_initial_avc(alpha, video);
                }
                CaptureFormat::Bgra => {
                    let needs_bgra = owner.frames.lock().ok().is_some_and(|frames| {
                        frames.failure.is_none() && frames.display_time == 0 && frames.latest.is_none()
                    });
                    if needs_bgra && let Some(bgra) = image.and_then(|img| extract_bgra(img, width, height)) {
                        owner.publish_initial_bgra(Capture {
                            id: owner.id,
                            width: owner.width,
                            height: owner.height,
                            bgra,
                        });
                    }
                }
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

#[derive(Clone, Copy)]
struct ChannelOrder {
    r: usize,
    g: usize,
    b: usize,
    a: usize,
    has_alpha: bool,
}

fn cgimage_channel_order(image: &CGImage) -> Option<ChannelOrder> {
    let alpha_info = CGImage::alpha_info(Some(image));
    let byte_order = CGImage::byte_order_info(Some(image));
    let (alpha_first, has_alpha) = match alpha_info {
        CGImageAlphaInfo::PremultipliedFirst | CGImageAlphaInfo::First => (true, true),
        CGImageAlphaInfo::NoneSkipFirst => (true, false),
        CGImageAlphaInfo::PremultipliedLast | CGImageAlphaInfo::Last => (false, true),
        CGImageAlphaInfo::NoneSkipLast => (false, false),
        _ => return None,
    };
    let little = match byte_order {
        CGImageByteOrderInfo::Order32Little => true,
        CGImageByteOrderInfo::Order32Big | CGImageByteOrderInfo::OrderDefault => false,
        _ => return None,
    };
    Some(match (little, alpha_first) {
        // Little-endian ARGB in a u32 is [B, G, R, A] in memory.
        (true, true) => ChannelOrder {
            b: 0,
            g: 1,
            r: 2,
            a: 3,
            has_alpha,
        },
        // Little-endian RGBA in a u32 is [A, B, G, R] in memory.
        (true, false) => ChannelOrder {
            a: 0,
            b: 1,
            g: 2,
            r: 3,
            has_alpha,
        },
        // Big-endian ARGB is [A, R, G, B] in memory.
        (false, true) => ChannelOrder {
            a: 0,
            r: 1,
            g: 2,
            b: 3,
            has_alpha,
        },
        // Big-endian RGBA is [R, G, B, A] in memory.
        (false, false) => ChannelOrder {
            r: 0,
            g: 1,
            b: 2,
            a: 3,
            has_alpha,
        },
    })
}

fn with_cgimage_bytes<R>(
    image: &CGImage,
    expected_w: usize,
    expected_h: usize,
    f: impl FnOnce(&[u8], usize, ChannelOrder) -> Option<R>,
) -> Option<R> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let stride = CGImage::bytes_per_row(Some(image));
    if CGImage::bits_per_pixel(Some(image)) != 32
        || CGImage::bits_per_component(Some(image)) != 8
        || width != expected_w
        || height != expected_h
        || width == 0
        || height == 0
    {
        return None;
    }
    let order = cgimage_channel_order(image)?;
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
    f(bytes, stride, order)
}

fn extract_alpha_plane(image: &CGImage, expected_w: usize, expected_h: usize) -> Option<Vec<u8>> {
    with_cgimage_bytes(image, expected_w, expected_h, |bytes, stride, order| {
        let pixels = expected_w.checked_mul(expected_h)?;
        if !order.has_alpha {
            return Some(vec![0xFF; pixels]);
        }
        let row_bytes = expected_w.checked_mul(4)?;
        let mut alpha = Vec::with_capacity(pixels);
        for y in 0..expected_h {
            let row = &bytes[y * stride..y * stride + row_bytes];
            for pixel in row.chunks_exact(4) {
                alpha.push(pixel[order.a]);
            }
        }
        Some(alpha)
    })
}

fn extract_bgra(image: &CGImage, expected_w: usize, expected_h: usize) -> Option<Vec<u8>> {
    with_cgimage_bytes(image, expected_w, expected_h, |bytes, stride, order| {
        let row_bytes = expected_w.checked_mul(4)?;
        let mut bgra = Vec::with_capacity(row_bytes.checked_mul(expected_h)?);
        let already_bgra = order.b == 0 && order.g == 1 && order.r == 2 && order.a == 3 && order.has_alpha;
        for y in 0..expected_h {
            let row = &bytes[y * stride..y * stride + row_bytes];
            if already_bgra {
                bgra.extend_from_slice(row);
            } else {
                for pixel in row.chunks_exact(4) {
                    let a = if order.has_alpha { pixel[order.a] } else { 0xFF };
                    bgra.extend_from_slice(&[pixel[order.b], pixel[order.g], pixel[order.r], a]);
                }
            }
        }
        Some(bgra)
    })
}

/// Converts a 32-bit `CGImage` into a 16-aligned full-range BT.709 NV12 (`420f`) `VideoFrame`
/// using the [MS-RDPEGFX] §3.3.8.3.1 integer color conversion matrix.
///
/// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0
fn cgimage_to_nv12(
    image: &CGImage,
    width: u32,
    height: u32,
    aligned_width: u32,
    aligned_height: u32,
) -> Option<(VideoFrame, Option<(u64, u64)>)> {
    let w = usize::try_from(width).ok()?;
    let h = usize::try_from(height).ok()?;
    let aligned_w = usize::try_from(aligned_width).ok()?;
    let aligned_h = usize::try_from(aligned_height).ok()?;
    if aligned_w < w || aligned_h < h || !aligned_w.is_multiple_of(2) || !aligned_h.is_multiple_of(2) {
        return None;
    }
    let buffer = with_cgimage_bytes(image, w, h, |bytes, stride, order| {
        pixels_to_nv12_buffer(bytes, stride, order, w, h, aligned_w, aligned_h)
    })?;
    let digest = hash_nv12(&buffer, width, height);
    Some((
        VideoFrame {
            width,
            height,
            aligned_width,
            aligned_height,
            buffer: RetainedPixelBuffer(buffer),
        },
        digest,
    ))
}

fn pixels_to_nv12_buffer(
    src: &[u8],
    stride: usize,
    order: ChannelOrder,
    width: usize,
    height: usize,
    aligned_width: usize,
    aligned_height: usize,
) -> Option<CFRetained<CVPixelBuffer>> {
    let mut raw: *mut CVPixelBuffer = core::ptr::null_mut();
    // SAFETY: `raw` is a valid out pointer for a new 420f planar pixel buffer.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            aligned_width,
            aligned_height,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            None,
            NonNull::from(&mut raw),
        )
    };
    if status != kCVReturnSuccess {
        return None;
    }
    // SAFETY: `CVPixelBufferCreate` returned a newly allocated retained pixel buffer.
    let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw)?) };
    if CVPixelBufferGetPlaneCount(&buffer) < 2 {
        return None;
    }
    let flags = CVPixelBufferLockFlags::empty();
    // SAFETY: The locally owned buffer is unlocked before returning.
    if unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) } != kCVReturnSuccess {
        return None;
    }
    let ok = write_locked_nv12(
        &buffer,
        src,
        stride,
        order,
        width,
        height,
        aligned_width,
        aligned_height,
    );
    // SAFETY: No plane references escape `write_locked_nv12`.
    let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };
    (ok && unlocked == kCVReturnSuccess).then_some(buffer)
}

#[expect(clippy::too_many_arguments, reason = "internal planar pixel conversion helper")]
fn write_locked_nv12(
    buffer: &CVPixelBuffer,
    src: &[u8],
    stride: usize,
    order: ChannelOrder,
    width: usize,
    height: usize,
    aligned_width: usize,
    aligned_height: usize,
) -> bool {
    let y_base = CVPixelBufferGetBaseAddressOfPlane(buffer, 0).cast::<u8>();
    let uv_base = CVPixelBufferGetBaseAddressOfPlane(buffer, 1).cast::<u8>();
    let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
    let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
    let y_rows = CVPixelBufferGetHeightOfPlane(buffer, 0);
    let uv_rows = CVPixelBufferGetHeightOfPlane(buffer, 1);
    let chroma_rows = aligned_height / 2;
    if y_base.is_null()
        || uv_base.is_null()
        || y_stride < aligned_width
        || uv_stride < aligned_width
        || y_rows < aligned_height
        || uv_rows < chroma_rows
        || y_stride
            .checked_mul(aligned_height)
            .is_none_or(|n| isize::try_from(n).is_err())
        || uv_stride
            .checked_mul(chroma_rows)
            .is_none_or(|n| isize::try_from(n).is_err())
    {
        return false;
    }

    let row_bytes = width * 4;
    for y in 0..height {
        let src_row = &src[y * stride..y * stride + row_bytes];
        // SAFETY: `y < aligned_height <= y_rows`, so `y * y_stride` stays within the locked Y plane.
        let dst_ptr = unsafe { y_base.add(y * y_stride) };
        // SAFETY: `aligned_width <= y_stride`, and the Y plane is exclusively write-locked.
        let dst_row = unsafe { core::slice::from_raw_parts_mut(dst_ptr, aligned_width) };
        for (dst, pixel) in dst_row[..width].iter_mut().zip(src_row.chunks_exact(4)) {
            let r = i32::from(pixel[order.r]);
            let g = i32::from(pixel[order.g]);
            let b = i32::from(pixel[order.b]);
            *dst = u8::try_from(((54 * r + 183 * g + 18 * b) >> 8).clamp(0, 255)).expect("clamped u8");
        }
        dst_row[width..].fill(0);
    }
    for y in height..aligned_height {
        // SAFETY: `y < aligned_height <= y_rows`, so `y * y_stride` stays within the locked Y plane.
        let dst_ptr = unsafe { y_base.add(y * y_stride) };
        // SAFETY: `aligned_width <= y_stride`, and the Y plane is exclusively write-locked.
        let dst_row = unsafe { core::slice::from_raw_parts_mut(dst_ptr, aligned_width) };
        dst_row.fill(0);
    }

    let active_chroma_h = height.div_ceil(2);
    let active_chroma_w = width.div_ceil(2);
    for cy in 0..active_chroma_h {
        let y0 = cy * 2;
        let y1 = (y0 + 1).min(height - 1);
        let row0 = &src[y0 * stride..y0 * stride + row_bytes];
        let row1 = &src[y1 * stride..y1 * stride + row_bytes];
        // SAFETY: `cy < chroma_rows <= uv_rows`, so `cy * uv_stride` stays within the locked UV plane.
        let dst_ptr = unsafe { uv_base.add(cy * uv_stride) };
        // SAFETY: `aligned_width <= uv_stride`, and the UV plane is exclusively write-locked.
        let dst_row = unsafe { core::slice::from_raw_parts_mut(dst_ptr, aligned_width) };
        for cx in 0..active_chroma_w {
            let x0 = cx * 2;
            let x1 = (x0 + 1).min(width - 1);
            let p00 = &row0[x0 * 4..x0 * 4 + 4];
            let p01 = &row0[x1 * 4..x1 * 4 + 4];
            let p10 = &row1[x0 * 4..x0 * 4 + 4];
            let p11 = &row1[x1 * 4..x1 * 4 + 4];
            let r = (i32::from(p00[order.r])
                + i32::from(p01[order.r])
                + i32::from(p10[order.r])
                + i32::from(p11[order.r])
                + 2)
                >> 2;
            let g = (i32::from(p00[order.g])
                + i32::from(p01[order.g])
                + i32::from(p10[order.g])
                + i32::from(p11[order.g])
                + 2)
                >> 2;
            let b = (i32::from(p00[order.b])
                + i32::from(p01[order.b])
                + i32::from(p10[order.b])
                + i32::from(p11[order.b])
                + 2)
                >> 2;
            let u = u8::try_from((((-29 * r - 99 * g + 128 * b) >> 8) + 128).clamp(0, 255)).expect("clamped u8");
            let v = u8::try_from((((128 * r - 116 * g - 12 * b) >> 8) + 128).clamp(0, 255)).expect("clamped u8");
            dst_row[cx * 2] = u;
            dst_row[cx * 2 + 1] = v;
        }
        dst_row[active_chroma_w * 2..].fill(128);
    }
    for cy in active_chroma_h..chroma_rows {
        // SAFETY: `cy < chroma_rows <= uv_rows`, so `cy * uv_stride` stays within the locked UV plane.
        let dst_ptr = unsafe { uv_base.add(cy * uv_stride) };
        // SAFETY: `aligned_width <= uv_stride`, and the UV plane is exclusively write-locked.
        let dst_row = unsafe { core::slice::from_raw_parts_mut(dst_ptr, aligned_width) };
        dst_row.fill(128);
    }
    true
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

    // oracle: mutant static or suspended windows that emit no SCStream Complete frame stall until capture timeout
    #[tokio::test]
    async fn initial_frame_seeds_idle_streams_and_yields_to_live_samples() {
        let ready = Arc::new(Notify::new());
        let bgra_stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Bgra, Arc::clone(&ready));
        bgra_stream.publish_initial_bgra(frame(1));
        tokio::select! {
            biased;
            () = ready.notified() => {}
            () = core::future::ready(()) => panic!("seeded BGRA frame must wake controller"),
        }
        // Live SCStream sample with display_time > 0 supersedes the seeded frame.
        bgra_stream.publish(10, frame(2));
        assert_eq!(bgra_stream.take().unwrap().bgra, [2; 8]);
        // Late initial screenshot after a live sample must not overwrite it.
        bgra_stream.publish_initial_bgra(frame(3));
        assert!(bgra_stream.take().is_none());

        let ready = Arc::new(Notify::new());
        let avc_stream = WindowStream::new((7, 42, TARGET), CaptureFormat::Avc420, Arc::clone(&ready));
        let make_video = |luma: u8| {
            let mut raw = core::ptr::null_mut();
            // SAFETY: `raw` is a valid out pointer for a 16x16 420f pixel buffer.
            let status = unsafe {
                CVPixelBufferCreate(
                    None,
                    16,
                    16,
                    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                    None,
                    NonNull::from(&mut raw),
                )
            };
            assert_eq!(status, kCVReturnSuccess);
            // SAFETY: CoreVideo returned a new owned pixel buffer.
            let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
            let flags = CVPixelBufferLockFlags::empty();
            // SAFETY: Locally owned buffer, unlocked below.
            let locked = unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) };
            assert_eq!(locked, kCVReturnSuccess);
            let y_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0).cast::<u8>();
            // SAFETY: First byte of the 16x16 Y plane is write-locked.
            unsafe { *y_base = luma };
            // SAFETY: Matches the lock above.
            let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };
            assert_eq!(unlocked, kCVReturnSuccess);
            let digest = hash_nv12(&buffer, 2, 1);
            (
                VideoFrame {
                    width: 2,
                    height: 1,
                    aligned_width: 16,
                    aligned_height: 16,
                    buffer: RetainedPixelBuffer(buffer),
                },
                digest,
            )
        };
        let (seed_frame, seed_digest) = make_video(42);
        avc_stream.publish_initial_avc(vec![0x80, 0xFF], Some((seed_frame, seed_digest)));
        tokio::select! {
            biased;
            () = ready.notified() => {}
            () = core::future::ready(()) => panic!("seeded AVC420 frame must wake controller"),
        }
        assert_eq!(avc_stream.take_alpha().as_deref(), Some([0x80, 0xFF].as_slice()));
        assert!(avc_stream.take_video().is_some());

        // A live SCStream sample supersedes the seed and prevents a late seed from overwriting video,
        // while still allowing late alpha delivery.
        let (live_frame, live_digest) = make_video(99);
        avc_stream.publish_video(100, live_frame, live_digest);
        let (late_seed, late_digest) = make_video(11);
        avc_stream.publish_initial_avc(vec![0x40, 0xC0], Some((late_seed, late_digest)));
        assert_eq!(avc_stream.take_alpha().as_deref(), Some([0x40, 0xC0].as_slice()));
        let taken = avc_stream.take_video().expect("live video frame preserved");
        assert_eq!(hash_nv12(taken.buffer.as_pixel_buffer(), 2, 1), live_digest);
    }

    // oracle: spec MS-RDPEGFX §3.3.8.3.1 (full-range BT.709 RGB-to-YCbCr integer matrix and 16-pixel alignment)
    #[test]
    fn cgimage_to_nv12_converts_bgra_and_pads_to_16_pixel_alignment() {
        use objc2_core_graphics::{CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace};

        // 5x3 BGRA image: row 0 = pure red, row 1 = pure green, row 2 = pure blue (with varied alpha).
        let width = 5usize;
        let height = 3usize;
        let mut bgra = vec![0u8; width * height * 4];
        for x in 0..width {
            // Row 0: pure red (B=0, G=0, R=255, A=0x80)
            let i0 = x * 4;
            bgra[i0..i0 + 4].copy_from_slice(&[0, 0, 255, 0x80]);
            // Row 1: pure green (B=0, G=255, R=0, A=0xC0)
            let i1 = (width + x) * 4;
            bgra[i1..i1 + 4].copy_from_slice(&[0, 255, 0, 0xC0]);
            // Row 2: pure blue (B=255, G=0, R=0, A=0xFF)
            let i2 = (2 * width + x) * 4;
            bgra[i2..i2 + 4].copy_from_slice(&[255, 0, 0, 0xFF]);
        }
        let color_space = CGColorSpace::new_device_rgb().expect("RGB color space");
        let bitmap_info = CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0;
        // SAFETY: `bgra` outlives `ctx` and has `width * height * 4` bytes.
        let ctx = unsafe {
            CGBitmapContextCreate(
                bgra.as_mut_ptr().cast(),
                width,
                height,
                8,
                width * 4,
                Some(&color_space),
                bitmap_info,
            )
        }
        .expect("bitmap context");
        let image = CGBitmapContextCreateImage(Some(&ctx)).expect("CGImage");

        let alpha = extract_alpha_plane(&image, width, height).expect("alpha plane");
        assert_eq!(alpha[0], 0x80);
        assert_eq!(alpha[width], 0xC0);
        assert_eq!(alpha[2 * width], 0xFF);
        assert_eq!(extract_bgra(&image, width, height).as_deref(), Some(bgra.as_slice()));

        let (video, digest) = cgimage_to_nv12(&image, 5, 3, 16, 16).expect("NV12 conversion");
        assert!(digest.is_some());
        let buf = video.buffer.as_pixel_buffer();
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: Read-locked locally and unlocked below.
        let locked = unsafe { CVPixelBufferLockBaseAddress(buf, flags) };
        assert_eq!(locked, kCVReturnSuccess);
        let y_base = CVPixelBufferGetBaseAddressOfPlane(buf, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(buf, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 1);

        let y_at = |x: usize, y: usize| {
            // SAFETY: Coordinates stay within the read-locked 16x16 Y plane.
            let ptr = unsafe { y_base.add(y * y_stride + x) };
            // SAFETY: `ptr` points to an initialized byte in the read-locked Y plane.
            unsafe { *ptr }
        };
        let uv_at = |cx: usize, cy: usize| {
            // SAFETY: Coordinates stay within the read-locked 16x8 UV plane.
            let ptr = unsafe { uv_base.add(cy * uv_stride + cx * 2) };
            // SAFETY: `ptr..ptr + 2` stays within the read-locked UV plane row.
            let pair = unsafe { core::slice::from_raw_parts(ptr, 2) };
            (pair[0], pair[1])
        };

        // MS-RDPEGFX §3.3.8.3.1 exact integer luma:
        // Red (255,0,0): (54*255)>>8 = 53; Green (0,255,0): (183*255)>>8 = 182; Blue (0,0,255): (18*255)>>8 = 17.
        assert_eq!(y_at(0, 0), 53);
        assert_eq!(y_at(4, 1), 182);
        assert_eq!(y_at(4, 2), 17);
        // Padding outside 5x3 must be black (Y=0, U=128, V=128).
        assert_eq!(y_at(5, 0), 0);
        assert_eq!(y_at(0, 3), 0);
        // Odd bottom row 2 (pure blue, clamped y1=2): U = ((128*255)>>8)+128 = 255, V = ((-12*255)>>8)+128 = 116.
        assert_eq!(uv_at(0, 1), (255, 116));
        assert_eq!(uv_at(2, 1), (255, 116));
        // Chroma padding outside ceil(5/2)=3 x ceil(3/2)=2 must be neutral (128, 128).
        assert_eq!(uv_at(3, 0), (128, 128));
        assert_eq!(uv_at(0, 2), (128, 128));

        // SAFETY: Matches the read lock above.
        assert_eq!(unsafe { CVPixelBufferUnlockBaseAddress(buf, flags) }, kCVReturnSuccess);
    }
}
