//! DirectStream media channels: the video path behind the `Microsoft::Windows::RDS::DsGfx` dynamic channel.
//!
//! The DsGfx channel carries signalling only.
//! Its stream creation PDU names a DirectStream media channel (by default [`DEFAULT_GFX_MEDIA_CHANNEL`]), and the
//! video itself travels over that media channel, where the DirectStream stack decodes it.
//! The Windows App client reaches media channels through `IDirectStreamMediaControl`
//! (`RegisterCallback`, `OpenMediaChannelWithSink`, `CloseMediaChannel`, `GetMediaClock`, `SubmitReport`) and learns
//! of new ones through a media-channel-available callback.
//!
//! [`MediaChannels`] keeps that bookkeeping without I/O: a transport reports channels the peer offers through
//! [`MediaChannels::channel_available`], whose result feeds the DsGfx client's media-channel-available input, and
//! routes each decoded frame to the sink the DsGfx side opened the channel with.

use core::fmt;
use std::collections::{HashMap, HashSet};

/// Media channel the DsGfx stream creation PDU names when it names none.
pub const DEFAULT_GFX_MEDIA_CHANNEL: &str = "applicationsharing-video";

/// Layout of a decoded frame's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 32 bits per pixel in B, G, R, X byte order.
    Bgrx32,
    /// 32 bits per pixel in R, G, B, A byte order, as software H.264 decoders commonly return it.
    Rgba32,
    /// A luma plane followed by an interleaved half-resolution chroma plane, both `stride` bytes per row.
    Nv12,
}

/// One decoded video frame of a media channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row of the (first) plane.
    pub stride: u32,
    /// Pixel layout of `data`.
    pub format: PixelFormat,
    /// Presentation time on the media clock, in 100-nanosecond units.
    pub timestamp: u64,
    /// Pixel data.
    pub data: Vec<u8>,
}

/// Receives the decoded frames of one open media channel.
pub trait MediaFrameSink: Send {
    /// A frame was decoded on the channel.
    fn frame_received(&mut self, channel: &str, frame: VideoFrame);

    /// A frame of the RTP synchronization source `ssrc` was decoded on the channel.
    ///
    /// A media channel can carry several sources ([RFC 3550] section 3); a sink that tells them apart overrides
    /// this, and the default ignores the source.
    ///
    /// [RFC 3550]: https://www.rfc-editor.org/rfc/rfc3550#section-3
    fn source_frame_received(&mut self, channel: &str, ssrc: u32, frame: VideoFrame) {
        let _ = ssrc;
        self.frame_received(channel, frame);
    }
}

/// Error raised by [`MediaChannels`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    /// The peer has not offered a media channel with this name.
    NotAvailable(String),
    /// The media channel is already open.
    AlreadyOpen(String),
    /// The media channel is not open.
    NotOpen(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable(name) => write!(f, "media channel {name} is not available"),
            Self::AlreadyOpen(name) => write!(f, "media channel {name} is already open"),
            Self::NotOpen(name) => write!(f, "media channel {name} is not open"),
        }
    }
}

impl core::error::Error for MediaError {}

/// Media channels the peer offered and the sinks of those that are open.
#[derive(Default)]
pub struct MediaChannels {
    available: HashSet<String>,
    open: HashMap<String, Box<dyn MediaFrameSink>>,
}

impl fmt::Debug for MediaChannels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaChannels")
            .field("available", &self.available)
            .field("open", &self.open.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl MediaChannels {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that the peer offers a media channel.
    ///
    /// Returns `true` the first time a name is offered, when the DsGfx client must be told it is available.
    pub fn channel_available(&mut self, name: &str) -> bool {
        self.available.insert(name.to_owned())
    }

    /// Records that the peer withdrew a media channel, closing it if it was open.
    pub fn channel_removed(&mut self, name: &str) {
        self.available.remove(name);
        self.open.remove(name);
    }

    /// Whether the peer offers a media channel with this name.
    pub fn is_available(&self, name: &str) -> bool {
        self.available.contains(name)
    }

    /// Whether the media channel is open.
    pub fn is_open(&self, name: &str) -> bool {
        self.open.contains_key(name)
    }

    /// Opens an offered media channel, delivering its frames to `sink`.
    pub fn open(&mut self, name: &str, sink: Box<dyn MediaFrameSink>) -> Result<(), MediaError> {
        if !self.available.contains(name) {
            return Err(MediaError::NotAvailable(name.to_owned()));
        }
        if self.open.contains_key(name) {
            return Err(MediaError::AlreadyOpen(name.to_owned()));
        }
        self.open.insert(name.to_owned(), sink);
        Ok(())
    }

    /// Closes an open media channel and drops its sink.
    pub fn close(&mut self, name: &str) -> Result<(), MediaError> {
        self.open
            .remove(name)
            .map(drop)
            .ok_or_else(|| MediaError::NotOpen(name.to_owned()))
    }

    /// Hands a decoded frame to the channel's sink; frames of channels that are not open are dropped.
    ///
    /// Returns whether a sink received the frame.
    pub fn deliver(&mut self, name: &str, frame: VideoFrame) -> bool {
        match self.open.get_mut(name) {
            Some(sink) => {
                sink.frame_received(name, frame);
                true
            }
            None => false,
        }
    }

    /// Hands a decoded frame of the RTP synchronization source `ssrc` to the channel's sink, like
    /// [`MediaChannels::deliver`].
    pub fn deliver_from(&mut self, name: &str, ssrc: u32, frame: VideoFrame) -> bool {
        match self.open.get_mut(name) {
            Some(sink) => {
                sink.source_frame_received(name, ssrc, frame);
                true
            }
            None => false,
        }
    }
}
