//! DirectStream graphics: the `Microsoft::Windows::RDS::DsGfx` dynamic channel and the video of its streams.
//!
//! When an Azure Virtual Desktop session runs over DirectStream and the answer offers a video media channel, the
//! client receives that channel's SRTP video, depacketizes and decodes it with the client's H.264 decoder
//! ([`crate::h264::H264DecoderFactory`]), one decoder per RTP source, and registers the DsGfx channel, whose server
//! PDUs say which media channel each stream uses and where its video goes.
//! The latest decoded picture of each running stream is painted into the session image at the stream's target
//! rectangle, the way the graphics pipeline paints its surfaces, so front ends see ordinary graphics updates.
//! The output the server sizes is stretched over the session image, and a picture whose size differs from its
//! stream's is scaled to it after its macroblock padding is cropped.
//! A stream that shows no picture within the timeout the server negotiates ends the session with a
//! [`StreamTimeout`] error, as Windows App disconnects.
//! The graphics pipeline then also advertises the extended capability sets 12.1 and 12.2 with the DirectStream encoder
//! local context, as Windows App does after logging in to DirectStream.
//!
//! The channel is off by default: enable it with
//! [`ConfigBuilder::with_direct_stream_graphics`](crate::config::ConfigBuilder::with_direct_stream_graphics) or the
//! `.rdp` property `ironrdp_avd_directstream_media:i:1`.
//! See `crates/ironrdp-directstream/PROTOCOL.md`, including its "DsGfx channel" section, for the protocol.

use core::fmt;
use core::pin::Pin;
use core::time::Duration;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ironrdp_core::impl_as_any;
use ironrdp_directstream::dsgfx::client::{
    DsGfxClient, DsGfxHandler, NegotiatedCapabilities, StreamTimeouts, TargetRect,
};
use ironrdp_directstream::dsgfx::pdu::{Size, StreamCreatePdu, StreamId};
use ironrdp_directstream::media::{MediaChannels, MediaError, MediaFrameSink, PixelFormat, VideoFrame};
use ironrdp_directstream::rtp::{AccessUnit, MAX_ACCESS_UNIT};
use ironrdp_directstream_tokio::{DirectStreamConnection, VideoDecoder, spawn_video_receiver};
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::{CapabilitySet, Guid};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_propertyset::PropertySet;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};
use tokio::sync::Notify;
use tracing::{debug, info, trace, warn};

use crate::config::Config;
use crate::h264::H264DecoderFactory;

/// `.rdp` property that turns DirectStream graphics on, overriding the configuration; off by default.
pub(crate) const PROPERTY: &str = "ironrdp_avd_directstream_media";

/// Disconnect code Windows App reports when a stream showed no picture within its initial timeout.
pub const STREAM_TIMEOUT_DISCONNECT_REASON: u32 = 527;

/// A DirectStream stream showed no picture within the initial timeout the server negotiated.
///
/// Windows App disconnects with [`STREAM_TIMEOUT_DISCONNECT_REASON`]; the session loop ends the session with this
/// error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTimeout {
    /// The stream that timed out.
    pub stream_id: StreamId,
    /// The initial timeout it exceeded, in milliseconds.
    pub initial_timeout_ms: u32,
}

impl StreamTimeout {
    /// The disconnect code Windows App reports, [`STREAM_TIMEOUT_DISCONNECT_REASON`].
    pub fn disconnect_reason(&self) -> u32 {
        STREAM_TIMEOUT_DISCONNECT_REASON
    }
}

impl fmt::Display for StreamTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DirectStream stream {:?} showed no picture within {} ms (disconnect reason {})",
            self.stream_id, self.initial_timeout_ms, STREAM_TIMEOUT_DISCONNECT_REASON
        )
    }
}

impl core::error::Error for StreamTimeout {}

/// The DsGfx channel of a DirectStream session, with the media channels of its streams.
///
/// It reports a media channel the transport offers to [`DsGfxClient::media_channel_available`] once for each stream
/// the server announces on it, opens a media channel with a sink when the server starts the first stream on it, and
/// closes it when the server stops or destroys the last running stream on it.
pub struct DirectStreamGraphicsChannel {
    client: DsGfxClient,
    shared: Arc<Shared>,
}

impl fmt::Debug for DirectStreamGraphicsChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectStreamGraphicsChannel")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl DirectStreamGraphicsChannel {
    /// Creates the channel for the media channels `offered` that the transport registered in `media`.
    pub fn new(media: Arc<Mutex<MediaChannels>>, offered: Vec<String>) -> Self {
        let shared = Arc::new(Shared::default());
        let handler = StreamPresenter {
            media,
            shared: Arc::clone(&shared),
            offered,
            open_channels: Vec::new(),
        };
        Self {
            client: DsGfxClient::new(Box::new(handler)),
            shared,
        }
    }

    /// Signalled whenever a stream decodes a picture, so the session loop wakes up to paint it.
    pub fn frame_ready(&self) -> Arc<Notify> {
        Arc::clone(&self.shared.frame_ready)
    }

    /// The next time [`DirectStreamGraphicsChannel::check_timeouts`] has something to do, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        let state = self.shared.lock();
        state
            .streams
            .values()
            .filter_map(|stream| stream.deadline)
            .chain(state.disconnect.as_ref().map(|(_, at)| *at))
            .min()
    }

    /// Runs the stream timeouts the server negotiated, as of `now`.
    ///
    /// A stream whose initial timeout expired without a picture fails at once, or, when the server asked for a report
    /// first, after the disconnect grace period.
    ///
    /// # Errors
    ///
    /// Returns the stream that timed out once the session must end.
    pub fn check_timeouts(&self, now: Instant) -> Result<(), StreamTimeout> {
        let mut state = self.shared.lock();
        if let Some((timeout, at)) = &state.disconnect {
            return if *at <= now { Err(timeout.clone()) } else { Ok(()) };
        }
        let Some(timeouts) = state.timeouts else {
            return Ok(());
        };
        let Some((stream_id, deadline)) = state
            .streams
            .iter()
            .filter_map(|(stream_id, stream)| Some((*stream_id, stream.deadline?)))
            .filter(|(_, deadline)| *deadline <= now)
            .min_by_key(|(_, deadline)| *deadline)
        else {
            return Ok(());
        };
        let timeout = StreamTimeout {
            stream_id,
            initial_timeout_ms: timeouts.initial_timeout_ms,
        };
        if !timeouts.report_before_disconnect {
            return Err(timeout);
        }
        // UNTESTED: Windows App submits a `Media API Timeout` report through DirectStream here; the DirectStream
        // transport of this client has no report submission, so the report is only logged.
        warn!(
            ?stream_id,
            "Media API Timeout: a DirectStream stream showed no picture in time"
        );
        for stream in state.streams.values_mut() {
            stream.deadline = None;
        }
        let at = deadline + Duration::from_millis(u64::from(timeouts.disconnect_grace_period_ms));
        state.disconnect = Some((timeout.clone(), at));
        if at <= now { Err(timeout) } else { Ok(()) }
    }

    /// Takes the latest picture of each running stream that is not painted yet, fitted to its target rectangle and
    /// clipped to an image of `image_width` by `image_height` pixels, as RGBA updates with exclusive right and bottom
    /// edges.
    ///
    /// The latest picture is kept, so a stream that moves, an output the server resizes, or an image whose size
    /// changed since the last call gets its picture painted again without waiting for another one.
    pub fn take_updates(&self, image_width: u16, image_height: u16) -> Vec<(ExclusiveRectangle, Vec<u8>)> {
        let mut state = self.shared.lock();
        let output = state.output;
        let image_size = (image_width, image_height);
        let image_resized = state.image_size.replace(image_size) != Some(image_size);
        state
            .streams
            .values_mut()
            .filter_map(|stream| {
                let unpainted = core::mem::take(&mut stream.unpainted);
                if !(unpainted || image_resized) {
                    return None;
                }
                let target = stream.target?;
                let frame = stream.frame.as_ref()?;
                render(target, output, frame, image_width, image_height)
            })
            .collect()
    }

    /// Reports to the client the offered media channels that streams announced since the last call.
    fn report_available_channels(&mut self) {
        let names = core::mem::take(&mut self.shared.lock().available);
        for name in names {
            self.client.media_channel_available(name.as_bytes());
        }
    }
}

impl_as_any!(DirectStreamGraphicsChannel);

impl DvcProcessor for DirectStreamGraphicsChannel {
    fn channel_name(&self) -> &str {
        ironrdp_directstream::dsgfx::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.client.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let messages = self.client.process(channel_id, payload)?;
        self.report_available_channels();
        Ok(messages)
    }

    fn close(&mut self, channel_id: u32) {
        self.client.close(channel_id);
        self.shared.lock().available.clear();
    }
}

impl DvcClientProcessor for DirectStreamGraphicsChannel {}

/// State the stream presenter, the media sinks, and the session loop share.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    frame_ready: Arc<Notify>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    /// Announced streams, by identifier.
    streams: HashMap<StreamId, SharedStream>,
    /// The stream timeouts the server negotiated.
    timeouts: Option<StreamTimeouts>,
    /// A stream that timed out, and when its disconnect grace period ends.
    disconnect: Option<(StreamTimeout, Instant)>,
    /// The output size the server last set, in the coordinates of the target rectangles.
    output: Option<Size>,
    /// The size of the image the session loop last asked updates for.
    image_size: Option<(u16, u16)>,
    /// For each media channel, the stream each RTP source feeds.
    sources: HashMap<String, HashMap<u32, StreamId>>,
    /// Start order of the next stream that starts.
    next_start: u64,
    /// Offered media channels to report available, one for each stream announced on them.
    ///
    /// The client marks one stream per report, and forgets a report once a stream start used it, so each new stream
    /// needs its own report, whether or not another stream used the channel before.
    available: Vec<String>,
}

impl State {
    /// The stream a picture of `ssrc` on `channel` belongs to, assigning a new source to a running stream.
    ///
    /// A new source goes to the earliest started stream on the channel that has no source yet, or, when only one
    /// stream runs on the channel, replaces that stream's source.
    fn route(&mut self, channel: &str, ssrc: Option<u32>) -> Option<StreamId> {
        let mut running: Vec<(u64, StreamId)> = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.media_channel == channel)
            .filter_map(|(stream_id, stream)| Some((stream.running?, *stream_id)))
            .collect();
        running.sort_unstable();
        let Some(ssrc) = ssrc else {
            return running.first().map(|(_, stream_id)| *stream_id);
        };
        let sources = self.sources.entry(channel.to_owned()).or_default();
        if let Some(stream_id) = sources.get(&ssrc) {
            return Some(*stream_id);
        }
        let stream_id = match running.as_slice() {
            [(_, only)] => {
                sources.retain(|_, stream_id| stream_id != only);
                *only
            }
            _ => running
                .iter()
                .map(|(_, stream_id)| *stream_id)
                .find(|stream_id| !sources.values().any(|fed| fed == stream_id))?,
        };
        debug!(channel, ssrc, ?stream_id, "DirectStream RTP source feeds a stream");
        sources.insert(ssrc, stream_id);
        Some(stream_id)
    }

    fn forget_sources_of(&mut self, stream_id: StreamId) {
        for sources in self.sources.values_mut() {
            sources.retain(|_, fed| *fed != stream_id);
        }
    }
}

struct SharedStream {
    media_channel: String,
    /// Where the stream goes, once a stream start presented it.
    target: Option<TargetRect>,
    /// The stream's start order while it runs.
    running: Option<u64>,
    /// The latest decoded picture while the stream runs, kept to paint it again.
    frame: Option<VideoFrame>,
    /// Whether the picture or where it goes changed since the session loop last painted it.
    unpainted: bool,
    /// When the stream's initial timeout expires, until its first picture.
    deadline: Option<Instant>,
}

impl SharedStream {
    /// A stream on `media_channel` that is neither placed nor running and has no picture yet.
    fn new(media_channel: String, deadline: Option<Instant>) -> Self {
        Self {
            media_channel,
            target: None,
            running: None,
            frame: None,
            unpainted: false,
            deadline,
        }
    }
}

/// Opens and closes media channels as the DsGfx client asks, and keeps each stream's target rectangle.
///
/// INVARIANT: `shared`'s lock is never held while `media` is locked here, because a media sink runs with `media`
/// locked and then takes `shared`'s lock.
struct StreamPresenter {
    media: Arc<Mutex<MediaChannels>>,
    shared: Arc<Shared>,
    offered: Vec<String>,
    /// Media channels this presenter opened.
    open_channels: Vec<String>,
}

impl StreamPresenter {
    /// Stops presenting a stream's pictures, closing its media channel when no other running stream uses it.
    fn stop(&mut self, stream_id: StreamId) {
        let channel = {
            let mut state = self.shared.lock();
            let Some(stream) = state.streams.get_mut(&stream_id) else {
                return;
            };
            stream.running = None;
            stream.frame = None;
            stream.unpainted = false;
            stream.deadline = None;
            let channel = stream.media_channel.clone();
            state.forget_sources_of(stream_id);
            let in_use = state
                .streams
                .values()
                .any(|stream| stream.running.is_some() && stream.media_channel == channel);
            if in_use {
                return;
            }
            channel
        };
        let Some(index) = self.open_channels.iter().position(|open| *open == channel) else {
            return;
        };
        self.open_channels.swap_remove(index);
        let result = self
            .media
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .close(&channel);
        if let Err(error) = result {
            debug!(%error, "DirectStream media channel was already closed");
        }
        self.shared.lock().sources.remove(&channel);
    }
}

impl DsGfxHandler for StreamPresenter {
    fn capabilities_confirmed(&mut self, capabilities: &NegotiatedCapabilities) {
        debug!(?capabilities, "DirectStream graphics capabilities confirmed");
        self.shared.lock().timeouts = capabilities.stream_timeouts;
    }

    fn stream_announced(&mut self, stream: &StreamCreatePdu) {
        let media_channel = String::from_utf8_lossy(stream.media_channel_name()).into_owned();
        debug!(stream_id = ?stream.stream_id, surface_id = stream.surface_id, %media_channel, "DirectStream stream announced");
        let mut state = self.shared.lock();
        let deadline = state
            .timeouts
            .map(|timeouts| Instant::now() + Duration::from_millis(u64::from(timeouts.initial_timeout_ms)));
        if self.offered.contains(&media_channel) {
            state.available.push(media_channel.clone());
        }
        state
            .streams
            .insert(stream.stream_id, SharedStream::new(media_channel, deadline));
    }

    fn present_stream(&mut self, stream_id: StreamId, media_channel_name: &[u8], target: TargetRect) {
        let media_channel = String::from_utf8_lossy(media_channel_name).into_owned();
        debug!(?stream_id, %media_channel, ?target, "Presenting a DirectStream stream");
        let mut state = self.shared.lock();
        let stream = state
            .streams
            .entry(stream_id)
            .or_insert_with(|| SharedStream::new(media_channel, None));
        stream.target = Some(target);
        stream.unpainted = true;
    }

    fn move_stream(&mut self, stream_id: StreamId, target: TargetRect) {
        if let Some(stream) = self.shared.lock().streams.get_mut(&stream_id) {
            stream.target = Some(target);
            stream.unpainted = true;
        }
    }

    fn start_stream(&mut self, stream_id: StreamId) {
        let channel = {
            let mut state = self.shared.lock();
            let start = state.next_start;
            let Some(stream) = state.streams.get_mut(&stream_id) else {
                warn!(?stream_id, "Not starting a DirectStream stream that was not announced");
                return;
            };
            if stream.running.is_some() {
                return;
            }
            stream.running = Some(start);
            let channel = stream.media_channel.clone();
            state.next_start += 1;
            channel
        };
        if self.open_channels.contains(&channel) {
            debug!(?stream_id, media_channel = %channel, "DirectStream stream joins its open media channel");
            return;
        }
        let sink = ChannelSink {
            shared: Arc::clone(&self.shared),
        };
        let result = self
            .media
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .open(&channel, Box::new(sink));
        match result {
            Ok(()) => {
                debug!(?stream_id, media_channel = %channel, "Opened the DirectStream media channel");
                self.open_channels.push(channel);
            }
            // Like Windows App, a receiver finding its media channel already open leaves it as it is.
            Err(MediaError::AlreadyOpen(_)) => {
                debug!(?stream_id, media_channel = %channel, "DirectStream media channel already open");
            }
            Err(error) => {
                warn!(%error, ?stream_id, "Unable to open the DirectStream media channel");
                if let Some(stream) = self.shared.lock().streams.get_mut(&stream_id) {
                    stream.running = None;
                }
            }
        }
    }

    fn stop_stream(&mut self, stream_id: StreamId) {
        debug!(?stream_id, "Stopping a DirectStream stream");
        self.stop(stream_id);
    }

    fn destroy_stream(&mut self, stream_id: StreamId) {
        debug!(?stream_id, "Destroying a DirectStream stream");
        self.stop(stream_id);
        self.shared.lock().streams.remove(&stream_id);
    }

    fn resize_output(&mut self, size: Size) {
        debug!(width = size.cx, height = size.cy, "DirectStream graphics output size");
        let mut state = self.shared.lock();
        if state.output != Some(size) {
            for stream in state.streams.values_mut() {
                stream.unpainted = true;
            }
        }
        state.output = Some(size);
    }
}

/// Receives the decoded pictures of one media channel and hands each to the stream its RTP source feeds, keeping only
/// the latest picture of each stream.
struct ChannelSink {
    shared: Arc<Shared>,
}

impl ChannelSink {
    fn picture(&self, channel: &str, ssrc: Option<u32>, frame: VideoFrame) {
        {
            let mut state = self.shared.lock();
            let Some(stream_id) = state.route(channel, ssrc) else {
                trace!(
                    channel,
                    ?ssrc,
                    "Dropping a DirectStream picture no running stream takes"
                );
                return;
            };
            let Some(stream) = state.streams.get_mut(&stream_id) else {
                return;
            };
            if stream.unpainted && stream.frame.is_some() {
                trace!(channel, "Replacing an unpainted DirectStream picture");
            }
            stream.frame = Some(frame);
            stream.unpainted = true;
            stream.deadline = None;
        }
        self.shared.frame_ready.notify_one();
    }
}

impl MediaFrameSink for ChannelSink {
    fn frame_received(&mut self, channel: &str, frame: VideoFrame) {
        self.picture(channel, None, frame);
    }

    fn source_frame_received(&mut self, channel: &str, ssrc: u32, frame: VideoFrame) {
        self.picture(channel, Some(ssrc), frame);
    }
}

/// Width of the macroblocks an H.264 picture is padded to.
const MACROBLOCK_SIZE: i64 = 16;

/// The part of a picture extent that shows: the target extent when the picture only pads it to whole macroblocks,
/// otherwise the whole picture extent, which is then scaled to the target.
fn shown_extent(picture: u32, target: i64) -> usize {
    let picture = i64::from(picture);
    let padded = (target + MACROBLOCK_SIZE - 1) / MACROBLOCK_SIZE * MACROBLOCK_SIZE;
    let shown = if target < picture && picture == padded {
        target
    } else {
        picture
    };
    usize::try_from(shown).unwrap_or(0)
}

/// Fits `frame` to `target` and returns the part that falls inside the image, as RGBA.
///
/// `target` is in the coordinates of the output the server sized, which is stretched over the image.
/// Macroblock padding is cropped first; a picture that still differs from the target size is scaled to it with
/// nearest-neighbour sampling.
fn render(
    target: TargetRect,
    output: Option<Size>,
    frame: &VideoFrame,
    image_width: u16,
    image_height: u16,
) -> Option<(ExclusiveRectangle, Vec<u8>)> {
    let target_width = i64::from(target.right) - i64::from(target.left);
    let target_height = i64::from(target.bottom) - i64::from(target.top);
    if target_width <= 0 || target_height <= 0 {
        return None;
    }
    let picture = Picture::new(
        frame,
        shown_extent(frame.width, target_width),
        shown_extent(frame.height, target_height),
    )?;

    // Output coordinates to image coordinates, as numerator and denominator per axis.
    let (scale_x, scale_y) = match output {
        Some(Size { cx, cy }) if cx != 0 && cy != 0 => (
            (i64::from(image_width), i64::from(cx)),
            (i64::from(image_height), i64::from(cy)),
        ),
        _ => ((1, 1), (1, 1)),
    };
    let to_image =
        |value: i32, (numerator, denominator): (i64, i64)| (i64::from(value) * numerator).div_euclid(denominator);
    let destination_left = to_image(target.left, scale_x);
    let destination_top = to_image(target.top, scale_y);
    let destination_width = to_image(target.right, scale_x) - destination_left;
    let destination_height = to_image(target.bottom, scale_y) - destination_top;
    if destination_width <= 0 || destination_height <= 0 {
        return None;
    }

    let left = destination_left.max(0);
    let top = destination_top.max(0);
    let right = (destination_left + destination_width).min(i64::from(image_width));
    let bottom = (destination_top + destination_height).min(i64::from(image_height));
    if !(left < right && top < bottom) {
        return None;
    }
    let (Ok(left16), Ok(top16), Ok(right16), Ok(bottom16)) = (
        u16::try_from(left),
        u16::try_from(top),
        u16::try_from(right),
        u16::try_from(bottom),
    ) else {
        return None;
    };

    // Source coordinate of a destination coordinate, sampling the nearest pixel.
    let source = |destination: i64, origin: i64, extent: i64, source_extent: usize| {
        let offset = u64::try_from(destination - origin).ok()?;
        let scaled = u128::from(offset) * u128::try_from(source_extent).ok()? / u128::try_from(extent).ok()?;
        usize::try_from(scaled).ok()
    };
    let width = usize::from(right16 - left16);
    let height = usize::from(bottom16 - top16);
    let unscaled_x = usize::try_from(destination_width).ok() == Some(picture.width);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in top..bottom {
        let source_y = source(y, destination_top, destination_height, picture.height)?;
        let source_left = source(left, destination_left, destination_width, picture.width)?;
        if unscaled_x && picture.copy_row(source_y, source_left, width, &mut rgba) {
            continue;
        }
        for x in left..right {
            let source_x = source(x, destination_left, destination_width, picture.width)?;
            rgba.extend_from_slice(&picture.pixel(source_x, source_y));
        }
    }
    Some((
        ExclusiveRectangle {
            left: left16,
            top: top16,
            right: right16,
            bottom: bottom16,
        },
        rgba,
    ))
}

/// The shown part of a decoded picture whose buffer was checked to hold it.
struct Picture<'a> {
    frame: &'a VideoFrame,
    width: usize,
    height: usize,
    stride: usize,
    /// Size of the luma plane of an NV12 picture.
    luma_size: usize,
}

impl<'a> Picture<'a> {
    fn new(frame: &'a VideoFrame, width: usize, height: usize) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let stride = usize::try_from(frame.stride).ok()?;
        let frame_height = usize::try_from(frame.height).ok()?;
        let (row_size, needed, luma_size) = match frame.format {
            PixelFormat::Rgba32 | PixelFormat::Bgrx32 => {
                let row_size = width.checked_mul(4)?;
                (row_size, (height - 1).checked_mul(stride)?.checked_add(row_size)?, 0)
            }
            PixelFormat::Nv12 => {
                // The chroma plane follows the luma plane of the whole picture and holds U, V pairs.
                let luma_size = stride.checked_mul(frame_height)?;
                let row_size = width.next_multiple_of(2);
                let chroma_end = ((height - 1) / 2).checked_mul(stride)?.checked_add(row_size)?;
                (row_size, luma_size.checked_add(chroma_end)?, luma_size)
            }
        };
        if stride < row_size || frame.data.len() < needed {
            warn!(
                width = frame.width,
                height = frame.height,
                stride,
                format = ?frame.format,
                "Dropping a DirectStream picture shorter than its size"
            );
            return None;
        }
        Some(Self {
            frame,
            width,
            height,
            stride,
            luma_size,
        })
    }

    /// Appends `width` RGBA pixels of row `y` from column `x` when the picture is RGBA already.
    fn copy_row(&self, y: usize, x: usize, width: usize, rgba: &mut Vec<u8>) -> bool {
        if self.frame.format != PixelFormat::Rgba32 {
            return false;
        }
        let start = y * self.stride + x * 4;
        match self.frame.data.get(start..start + width * 4) {
            Some(row) => {
                rgba.extend_from_slice(row);
                true
            }
            None => false,
        }
    }

    fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let data = &self.frame.data;
        match self.frame.format {
            PixelFormat::Rgba32 => {
                let at = y * self.stride + x * 4;
                [data[at], data[at + 1], data[at + 2], data[at + 3]]
            }
            PixelFormat::Bgrx32 => {
                let at = y * self.stride + x * 4;
                [data[at + 2], data[at + 1], data[at], 0xFF]
            }
            PixelFormat::Nv12 => {
                let chroma = self.luma_size + (y / 2) * self.stride + (x / 2) * 2;
                yuv_to_rgba(data[y * self.stride + x], data[chroma], data[chroma + 1])
            }
        }
    }
}

/// Converts one BT.601 limited-range sample, the H.264 default without colour description, to RGBA.
fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    // 16.16 fixed point: 255/219, 1.596, 0.392, 0.813, 2.017.
    let luma = (i32::from(y) - 16) * 76_309 + (1 << 15);
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_channel((luma + 104_597 * v) >> 16),
        clamp_channel((luma - 25_675 * u - 53_279 * v) >> 16),
        clamp_channel((luma + 132_201 * u) >> 16),
        0xFF,
    ]
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

/// Completes when a DirectStream stream decoded a picture or a stream timeout is due, or never when the DsGfx channel
/// is not open.
///
/// The future is boxed so that its notification and timer do not grow the session loop's future.
pub(crate) fn frame_ready(active_stage: &ActiveStage) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    let Some(channel) = active_stage.get_dvc::<DirectStreamGraphicsChannel>() else {
        return Box::pin(core::future::pending());
    };
    let channel = channel.processor();
    let notify = channel.frame_ready();
    match channel.next_deadline() {
        Some(deadline) => Box::pin(async move {
            tokio::select! {
                () = notify.notified() => {}
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
            }
        }),
        None => Box::pin(async move { notify.notified().await }),
    }
}

/// Ends the session when a stream timed out, and paints the latest decoded picture of each running stream into
/// `image`.
pub(crate) fn present(
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    outputs: &mut Vec<ActiveStageOutput>,
) -> SessionResult<()> {
    let Some(channel) = active_stage.get_dvc::<DirectStreamGraphicsChannel>() else {
        return Ok(());
    };
    let channel = channel.processor();
    channel
        .check_timeouts(Instant::now())
        .map_err(|error| ironrdp_session::custom_err!("DirectStream graphics", error))?;
    let updates = channel.take_updates(image.width(), image.height());
    if updates.is_empty() {
        return Ok(());
    }
    if let Some(region) = active_stage.composite_rgba32(image, updates)? {
        outputs.push(ActiveStageOutput::GraphicsUpdate(region));
    }
    Ok(())
}

/// Number of 100-nanosecond media clock units in one tick of the 90 kHz RTP video clock, as a fraction.
const MEDIA_CLOCK_UNITS_PER_RTP_TICK: (u64, u64) = (1_000, 9);

/// Most RTP sources of a media channel that get a decoder.
const MAX_SOURCE_DECODERS: usize = 4;

/// Most access units kept for a source while its decoder starts; more drop them all until the next keyframe.
const MAX_PENDING_UNITS: usize = 120;

/// Most bytes of access units kept for a source while its decoder starts, room for four of the largest; more drop them
/// all until the next keyframe.
const MAX_PENDING_BYTES: usize = 4 * MAX_ACCESS_UNIT;

/// Decodes the access units of each RTP source of a media channel with a decoder of its own.
///
/// The first source uses the decoder passed in; each further source starts one from the factory on another thread,
/// and its access units since the last keyframe wait until that decoder is ready.
pub struct SourceDecoders {
    factory: H264DecoderFactory,
    first: Option<Box<dyn H264Decoder>>,
    sources: HashMap<u32, SourceDecoder>,
}

impl fmt::Debug for SourceDecoders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceDecoders")
            .field("sources", &self.sources.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

enum SourceDecoder {
    Starting {
        decoder: mpsc::Receiver<Option<Box<dyn H264Decoder>>>,
        pending: Vec<AccessUnit>,
    },
    Ready(Box<dyn H264Decoder>),
    Unavailable,
}

impl SourceDecoders {
    /// Decodes with `first`, a ready decoder, for the first source, and with decoders from `factory` for the others.
    pub fn new(factory: H264DecoderFactory, first: Box<dyn H264Decoder>) -> Self {
        Self {
            factory,
            first: Some(first),
            sources: HashMap::new(),
        }
    }

    /// Decodes an access unit with its source's decoder; returns the latest picture it produced, if any.
    pub fn decode(&mut self, unit: &AccessUnit) -> Option<VideoFrame> {
        let known_sources = self.sources.len();
        let source = match self.sources.entry(unit.ssrc) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                if MAX_SOURCE_DECODERS <= known_sources {
                    trace!(ssrc = unit.ssrc, "Not decoding one DirectStream RTP source too many");
                    return None;
                }
                let decoder = match self.first.take() {
                    Some(decoder) => SourceDecoder::Ready(decoder),
                    None => start_decoder(&self.factory),
                };
                entry.insert(decoder)
            }
        };
        let mut backlog = Vec::new();
        if let SourceDecoder::Starting { decoder, pending } = source {
            match decoder.try_recv() {
                Ok(Some(ready)) => {
                    backlog = core::mem::take(pending);
                    *source = SourceDecoder::Ready(ready);
                }
                Err(TryRecvError::Empty) => {
                    let pending_bytes: usize = pending.iter().map(|pending| pending.data.len()).sum();
                    if unit.is_keyframe
                        || MAX_PENDING_UNITS <= pending.len()
                        || MAX_PENDING_BYTES < pending_bytes + unit.data.len()
                    {
                        pending.clear();
                    }
                    pending.push(unit.clone());
                    return None;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    warn!(ssrc = unit.ssrc, "No H.264 decoder for a DirectStream RTP source");
                    *source = SourceDecoder::Unavailable;
                }
            }
        }
        let SourceDecoder::Ready(decoder) = source else {
            return None;
        };
        backlog
            .iter()
            .chain(core::iter::once(unit))
            .filter_map(|unit| decode_unit(decoder.as_mut(), unit))
            .last()
    }
}

/// Starts creating a decoder on another thread, so the video receiver does not wait for it.
fn start_decoder(factory: &H264DecoderFactory) -> SourceDecoder {
    let (sender, receiver) = mpsc::sync_channel(1);
    let factory = factory.clone();
    let started = std::thread::Builder::new()
        .name("directstream-h264".to_owned())
        .spawn(move || {
            let decoder = factory
                .create()
                .and_then(|mut decoder| decoder.wait_until_ready().then_some(decoder));
            // The receiver is gone when the session ended meanwhile.
            let _ = sender.send(decoder);
        });
    match started {
        Ok(_) => SourceDecoder::Starting {
            decoder: receiver,
            pending: Vec::new(),
        },
        Err(error) => {
            warn!(%error, "Unable to start an H.264 decoder for a DirectStream RTP source");
            SourceDecoder::Unavailable
        }
    }
}

fn decode_unit(decoder: &mut dyn H264Decoder, unit: &AccessUnit) -> Option<VideoFrame> {
    match decoder.decode(&unit.data) {
        Ok(picture) => {
            let (width, height) = (picture.width(), picture.height());
            let (numerator, denominator) = MEDIA_CLOCK_UNITS_PER_RTP_TICK;
            Some(VideoFrame {
                width,
                height,
                stride: width.saturating_mul(4),
                format: PixelFormat::Rgba32,
                timestamp: u64::from(unit.timestamp) * numerator / denominator,
                data: picture.into_data(),
            })
        }
        Err(error) => {
            trace!(%error, keyframe = unit.is_keyframe, "Dropping an undecodable DirectStream access unit");
            None
        }
    }
}

/// Starts receiving the video of a DirectStream connection and registers the DsGfx channel for `config`'s connection,
/// when DirectStream graphics are enabled.
///
/// Nothing is registered when the answer offers no video or no H.264 decoder starts, so the server keeps sending its
/// graphics over the RDP connection.
// UNTESTED: against a session host; the loopback tests drive the channel and the media channels without a DirectStream
// connection.
pub(crate) async fn attach(config: &mut Config, connection: &DirectStreamConnection) {
    let enabled = config
        .properties
        .get::<bool>(PROPERTY)
        .unwrap_or(config.channels.direct_stream_graphics);
    if !enabled {
        debug!("DirectStream graphics are disabled");
        return;
    }
    let Some(video) = connection.video.clone() else {
        debug!("DirectStream answer offers no video media channel");
        return;
    };
    let Some(factory) = config.channels.h264_decoder.clone() else {
        warn!("No H.264 decoder; DirectStream graphics are disabled");
        return;
    };
    let first = {
        let factory = factory.clone();
        tokio::task::spawn_blocking(move || {
            let mut decoder = factory.create()?;
            decoder.wait_until_ready().then_some(decoder)
        })
        .await
        .ok()
        .flatten()
    };
    let Some(first) = first else {
        warn!("The H.264 decoder is unavailable; DirectStream graphics are disabled");
        return;
    };
    let mut decoders = SourceDecoders::new(factory, first);
    let decode: VideoDecoder = Box::new(move |unit: &AccessUnit| decoders.decode(unit));

    let media = Arc::new(Mutex::new(MediaChannels::new()));
    // The receiver stops when the DTLS association under the data channel closes with the session.
    if let Err(error) = spawn_video_receiver(connection.channel.dtls(), video.clone(), Arc::clone(&media), decode) {
        warn!(%error, "Unable to receive the DirectStream video; DirectStream graphics are disabled");
        return;
    }
    info!(media_channel = %video.channel, "Receiving DirectStream video");
    config
        .extensions
        .dvc_channels
        .push(Arc::new(move |drdynvc: &mut DrdynvcClient, _: &PropertySet| {
            drdynvc.attach_dynamic_channel(DirectStreamGraphicsChannel::new(
                Arc::clone(&media),
                vec![video.channel.clone()],
            ));
        }));
    // UNTESTED: the graphics pipeline advertises the DirectStream encoder context only once the DsGfx channel is
    // registered, as Windows App sets it only after logging in to DirectStream.
    // Advertising it on other connections could let a server pick an encoder whose video has no media channel to
    // arrive on, so keep this after every early return above.
    config.extensions.egfx_extended_capabilities = encoder_context_capabilities();
}

/// The graphics pipeline capability sets Windows App advertises after its counted ones once DirectStream media is on.
///
/// Versions 12.1 and 12.2 both carry the client's default encoder global context and the DirectStream encoder local
/// context; see "Extended capability sets" in `crates/ironrdp-egfx/PROTOCOL.md`.
fn encoder_context_capabilities() -> Vec<CapabilitySet> {
    /// Default of `EncoderGlobalContext` (`TS_PROP_CORE_ENCODER_GLOBAL_CONTEXT_GUID`) in Windows App's core properties.
    const GLOBAL_CONTEXT: Guid = Guid::from_fields(
        0x6975_4bc2,
        0x6052,
        0x4a43,
        [0x92, 0x61, 0xbc, 0x80, 0x31, 0x0f, 0xa8, 0x29],
    );
    /// `EncoderLocalContext` Windows App sets after logging in to DirectStream, which turns DirectStream media on.
    const LOCAL_CONTEXT: Guid = Guid::from_fields(
        0x1b2a_c62b,
        0x8902,
        0x4341,
        [0x9f, 0x34, 0xc7, 0x2c, 0x0a, 0xb8, 0x99, 0x3e],
    );

    vec![
        CapabilitySet::V12_1 {
            global_context: GLOBAL_CONTEXT,
            local_context: LOCAL_CONTEXT,
        },
        CapabilitySet::V12_2 {
            global_context: GLOBAL_CONTEXT,
            local_context: LOCAL_CONTEXT,
        },
    ]
}
