//! Media devices and video output behind the WebRTC redirection backend.
//!
//! The WebRTC stack moves encoded media: it sends Opus audio and H.264 video, and receives the same.
//! A [`MediaPlatform`] supplies the local devices that produce and play that media, and a [`VideoRenderer`] shows the
//! decoded remote video of the session's video elements.

use core::time::Duration;

/// Kind of a media device, as `enumerateDevices` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    AudioInput,
    AudioOutput,
    VideoInput,
}

impl DeviceKind {
    /// The `kind` string of a `MediaDeviceInfo`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AudioInput => "audioinput",
            Self::AudioOutput => "audiooutput",
            Self::VideoInput => "videoinput",
        }
    }
}

/// A local media device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDeviceInfo {
    pub kind: DeviceKind,
    /// Identifier the session passes back to open the device.
    pub device_id: String,
    /// Human-readable name.
    pub label: String,
    /// Whether this is the system default device of its kind.
    pub is_default: bool,
}

/// One encoded media frame: an Opus packet, or an H.264 access unit in Annex B format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    /// Media time the frame covers.
    pub duration: Duration,
}

/// Receives the frames a capture device produces, on the device's own thread.
pub type FrameSink = Box<dyn FnMut(EncodedFrame) + Send>;

/// Keeps a capture device running; dropping it stops the capture.
pub type CaptureGuard = Box<dyn Send>;

/// Video size and frame rate limits the session requested for a camera.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoConstraints {
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_frame_rate: Option<u32>,
}

/// Plays the decoded audio of one remote track.
pub trait AudioPlayout: Send {
    /// Plays one Opus packet of 48 kHz audio.
    fn play_opus(&mut self, packet: &[u8]);
}

/// A decoded video picture.
#[derive(Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA pixels, 4 bytes each, row after row without padding.
    pub rgba: Vec<u8>,
}

impl core::fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VideoFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Decodes the H.264 stream of one remote video track.
pub trait VideoDecoder: Send {
    /// Decodes one access unit in Annex B format, returning the picture when one is complete.
    fn decode(&mut self, access_unit: &[u8]) -> Option<VideoFrame>;
}

/// Local media devices and codecs.
pub trait MediaPlatform: Send + Sync {
    /// Lists the local devices.
    fn devices(&self) -> Vec<MediaDeviceInfo>;

    /// Starts capturing the microphone `device_id`, or the default one, as 20 ms Opus packets of 48 kHz mono audio.
    fn open_microphone(&self, device_id: Option<&str>, sink: FrameSink) -> Option<CaptureGuard>;

    /// Starts capturing the camera `device_id`, or the first one, as H.264 access units.
    fn open_camera(
        &self,
        device_id: Option<&str>,
        constraints: VideoConstraints,
        sink: FrameSink,
    ) -> Option<CaptureGuard>;

    /// Opens the speaker `device_id`, or the default one, for one remote audio track.
    fn open_speaker(&self, device_id: Option<&str>) -> Option<Box<dyn AudioPlayout>>;

    /// Creates an H.264 decoder for one remote video track.
    fn video_decoder(&self) -> Option<Box<dyn VideoDecoder>>;
}

/// A platform without media devices: calls still connect, and data channels work, but no audio or video flows.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoMedia;

impl MediaPlatform for NoMedia {
    fn devices(&self) -> Vec<MediaDeviceInfo> {
        Vec::new()
    }

    fn open_microphone(&self, _device_id: Option<&str>, _sink: FrameSink) -> Option<CaptureGuard> {
        None
    }

    fn open_camera(
        &self,
        _device_id: Option<&str>,
        _constraints: VideoConstraints,
        _sink: FrameSink,
    ) -> Option<CaptureGuard> {
        None
    }

    fn open_speaker(&self, _device_id: Option<&str>) -> Option<Box<dyn AudioPlayout>> {
        None
    }

    fn video_decoder(&self) -> Option<Box<dyn VideoDecoder>> {
        None
    }
}

/// How a video element fits its picture into its box, from `notifyObjectFitChanged`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ObjectFit {
    Fill,
    #[default]
    Contain,
    Cover,
}

/// A rectangle in session desktop pixels, the coordinates of the session's virtual desktop.
///
/// INVARIANT: `left <= right` and `top <= bottom`; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl SessionRect {
    /// Creates a rectangle, swapping the coordinates of a reversed one so that the invariant holds.
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left: left.min(right),
            top: top.min(bottom),
            right: left.max(right),
            bottom: top.max(bottom),
        }
    }

    pub fn left(&self) -> i32 {
        self.left
    }

    pub fn top(&self) -> i32 {
        self.top
    }

    pub fn right(&self) -> i32 {
        self.right
    }

    pub fn bottom(&self) -> i32 {
        self.bottom
    }

    pub fn width(&self) -> u32 {
        self.right.abs_diff(self.left)
    }

    pub fn height(&self) -> u32 {
        self.bottom.abs_diff(self.top)
    }
}

/// Where the session lays out a video element, from the [MS-RDPEGT] geometry mapping that its `renderHintId` names.
///
/// [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElementGeometry {
    /// The element's box, in which its picture is fitted.
    pub rect: SessionRect,
    /// The parts of the box the session shows; the element is drawn only inside them, and not at all when there are
    /// none.
    pub visible: Vec<SessionRect>,
}

/// What the session last said about one of its video elements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElementState {
    /// The element's `data-vdi_videoid` attribute, which the session uses to name the video.
    pub video_id: Option<String>,
    /// The object ID of the stream the element shows (its `srcObject`); a picture of another stream no longer
    /// applies.
    pub stream: Option<u64>,
    pub playing: bool,
    pub visible: bool,
    /// The element is mirrored horizontally (`scaleX(-1)`), as for a self view.
    pub mirrored: bool,
    pub object_fit: ObjectFit,
    /// The geometry mapping that places the element, from `notifyVisibilityChanged`.
    pub render_hint_id: Option<u64>,
    /// Where the session lays out the element, once the mapping that places it has geometry.
    pub geometry: Option<ElementGeometry>,
}

/// Shows the remote video of the session's video elements.
///
/// The session places its video elements over its own window; the renderer draws each element's pictures at its
/// [`ElementState::geometry`] in the session image, or where the front end chooses while it has none.
pub trait VideoRenderer: Send + Sync {
    /// A new picture for the element with this object ID.
    fn frame(&self, element_id: u64, frame: VideoFrame);

    /// The element's state changed.
    fn element_changed(&self, element_id: u64, state: &ElementState);

    /// The element is gone.
    fn element_removed(&self, element_id: u64);
}
