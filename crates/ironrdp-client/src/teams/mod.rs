//! Microsoft Teams media optimization channels.
//!
//! - `com.microsoft.rdc.dvc.webrtc.1` (feature `teams-webrtc`): the Teams client in the session runs its calls on a
//!   WebRTC stack on this endpoint. Media and ICE traffic leave the endpoint directly; remote video reaches the front
//!   end as [`RdpOutputEvent::TeamsVideo`] events, each element placed where the session lays it out, which the
//!   geometry tracking channel ([MS-RDPEGT]) reports; `overlay::TeamsVideoOverlay` draws them over the session image.
//! - `com.microsoft.rdc.dvc.wvr.1` (feature `teams-webview`, Windows only): the calling page the session names runs in a
//!   hidden WebView2.
//! - `com.microsoft.rdc.dvc.cpc.1` (feature `teams-slimcore`): the endpoint answers the SlimCore handshake and
//!   declines to load SlimCore, Microsoft's proprietary media engine, which is never downloaded or run.
//!
//! Windows App has no `.rdp` property for these channels; each is enabled through [`TeamsConfig`].
//!
//! [MS-RDPEGT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegt/

use std::sync::Arc;

use ironrdp_dvc::DrdynvcClient;
use tracing::debug;

#[cfg(feature = "teams-webrtc")]
pub use ironrdp_teamsredir_native::webrtc::{
    ElementGeometry, ElementState, ObjectFit, SessionRect, VideoFrame, VideoGeometry, VideoRenderer,
};

use crate::rdp::RdpInputSender;

#[cfg(feature = "teams-webrtc")]
pub mod overlay;

/// Which Teams media optimization channels the client offers. All are off by default.
#[derive(Debug, Clone, Default)]
pub struct TeamsConfig {
    /// Offer WebRTC redirection (`com.microsoft.rdc.dvc.webrtc.1`).
    #[cfg(feature = "teams-webrtc")]
    pub webrtc: bool,
    /// Host the call remoting page in WebView2 (`com.microsoft.rdc.dvc.wvr.1`); Windows only.
    #[cfg(feature = "teams-webview")]
    pub webview: bool,
    /// Answer the SlimCore handshake, declining to load SlimCore (`com.microsoft.rdc.dvc.cpc.1`).
    #[cfg(feature = "teams-slimcore")]
    pub slimcore: bool,
}

/// What the front end shows of one video element of a Teams call.
///
/// Every element is announced by a [`TeamsVideoEvent::ElementChanged`] before its first picture, and element changes
/// and removals arrive in order and are never dropped. While the front end is behind, it gets only the latest picture
/// of each element, after the changes queued with it; no picture of an element follows its removal, or a change to
/// the stream it shows.
#[cfg(feature = "teams-webrtc")]
#[derive(Debug)]
pub enum TeamsVideoEvent {
    /// A decoded picture for the element.
    Frame { element_id: u64, frame: VideoFrame },
    /// The session changed the element's playback, visibility, fit, or placement.
    ElementChanged { element_id: u64, state: ElementState },
    /// The element is gone.
    ElementRemoved { element_id: u64 },
}

/// Registers the enabled SlimCore and WebView channels; [`attach_webrtc`] registers WebRTC redirection.
#[cfg(any(feature = "teams-webview", feature = "teams-slimcore"))]
pub(crate) fn attach(
    input_sender: &RdpInputSender,
    drdynvc: DrdynvcClient,
    config: &crate::config::Config,
) -> DrdynvcClient {
    let teams = &config.channels.teams;

    #[cfg(feature = "teams-slimcore")]
    let drdynvc = if teams.slimcore {
        tracing::info!("Offering the Teams SlimCore channel, which declines to load SlimCore");
        drdynvc.with_listener(ironrdp_teamsredir_native::slimcore::DecliningSlimCoreListener::new(
            channel_sender(input_sender),
            ironrdp_teamsredir_native::ClientIdentity::default(),
        ))
    } else {
        drdynvc
    };

    #[cfg(all(windows, feature = "teams-webview"))]
    let drdynvc = if teams.webview {
        use ironrdp_teamsredir_native::webview::{WebViewListener, WebViewOptions};

        tracing::info!("Offering Teams call remoting in WebView2");
        drdynvc.with_listener(WebViewListener::new(
            channel_sender(input_sender),
            WebViewOptions::default(),
        ))
    } else {
        drdynvc
    };
    #[cfg(all(not(windows), feature = "teams-webview"))]
    if teams.webview {
        tracing::warn!("Teams call remoting needs WebView2, which is only available on Windows");
    }
    #[cfg(all(not(windows), not(feature = "teams-slimcore")))]
    let _ = input_sender;

    drdynvc
}

/// Registers WebRTC redirection when enabled, and subscribes it to geometry tracking, which places the session's video
/// elements.
#[cfg(feature = "teams-webrtc")]
pub(crate) fn attach_webrtc(
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    geometry: &crate::geometry::GeometryHub,
    drdynvc: DrdynvcClient,
    config: &crate::config::Config,
) -> DrdynvcClient {
    use ironrdp_teamsredir_native::webrtc::{NativeMedia, WebRtcListener, WebRtcOptions};

    if !config.channels.teams.webrtc {
        return drdynvc;
    }
    tracing::info!("Offering Teams WebRTC redirection");
    let mut media = NativeMedia::new();
    if let Some(factory) = config.channels.h264_decoder.clone() {
        media = media.with_video_decoder(Arc::new(move || {
            let decoder: Box<dyn ironrdp_teamsredir_native::webrtc::VideoDecoder> =
                Box::new(H264VideoDecoder(factory.create()?));
            Some(decoder)
        }));
    }
    let video_geometry = VideoGeometry::new();
    geometry.subscribe(geometry_subscriber(video_geometry.clone()));
    let options = WebRtcOptions {
        identity: ironrdp_teamsredir_native::ClientIdentity::default(),
        display_width: u32::from(config.connector.desktop_size.width),
        display_height: u32::from(config.connector.desktop_size.height),
        media: Arc::new(media),
        renderer: Some(video_renderer(output_event_sender)),
        geometry: Some(video_geometry),
        ..WebRtcOptions::default()
    };
    drdynvc.with_listener(WebRtcListener::new(channel_sender(input_sender), options))
}

/// Records each mapping change of the geometry tracking channel in `tracked`, which places the video elements bound
/// to the mapping.
#[cfg(feature = "teams-webrtc")]
pub(crate) fn geometry_subscriber(tracked: VideoGeometry) -> crate::geometry::Subscriber {
    Box::new(move |event| match event {
        ironrdp_rdpegt::GeometryEvent::Updated { mapping_id, geometry } => {
            tracked.update(mapping_id, Some(element_geometry(geometry)));
        }
        ironrdp_rdpegt::GeometryEvent::Cleared { mapping_id } => tracked.update(mapping_id, None),
    })
}

/// Where a mapping places a video element: its tracked rectangle and visible region, in virtual desktop coordinates.
///
/// The element takes the mapping's desktop rectangle and visible rectangles unchanged, and the front end maps them onto
/// the session image; offsetting them here as well would misplace every element.
#[cfg(feature = "teams-webrtc")]
fn element_geometry(geometry: &ironrdp_rdpegt::MappedGeometry) -> ElementGeometry {
    let session_rect =
        |rect: ironrdp_rdpegt::GeometryRect| SessionRect::new(rect.left, rect.top, rect.right, rect.bottom);
    ElementGeometry {
        rect: session_rect(geometry.desktop_rect()),
        visible: geometry.visible_rects().into_iter().map(session_rect).collect(),
    }
}

/// Forwards the messages the backends send outside of a `process` call to the session loop, in order and without
/// dropping any: a lost signaling message would break the call.
///
/// The session loop drops the messages of a channel instance that closed while they waited, even when the server
/// reused its channel ID.
#[cfg(any(
    feature = "teams-webrtc",
    feature = "teams-slimcore",
    all(windows, feature = "teams-webview")
))]
fn channel_sender(input_sender: &RdpInputSender) -> ironrdp_teamsredir_native::ChannelSender {
    use crate::rdp::RdpInputEvent;

    let (queue, mut pending) = tokio::sync::mpsc::unbounded_channel::<RdpInputEvent>();
    let sender = input_sender.clone();
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(async move {
                while let Some(mut event) = pending.recv().await {
                    // The bounded input queue holds ordinary input too; wait for room instead of dropping.
                    loop {
                        match sender.try_send(event) {
                            Ok(()) => break,
                            Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) => {
                                event = returned;
                                tokio::time::sleep(core::time::Duration::from_millis(2)).await;
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                        }
                    }
                }
                debug!("Teams channel forwarding ended");
            });
            Arc::new(move |channel_id, open, messages| {
                queue
                    .send(instance_messages(channel_id, open, messages))
                    .map_err(|_| ironrdp_pdu::pdu_other_err!("send Teams DVC messages to the event loop"))
            })
        }
        Err(_) => {
            // Without a runtime to forward from, messages go straight to the bounded queue.
            let sender = input_sender.clone();
            Arc::new(move |channel_id, open, messages| {
                sender
                    .try_send(instance_messages(channel_id, open, messages))
                    .map_err(|_| ironrdp_pdu::pdu_other_err!("send Teams DVC messages to the event loop"))
            })
        }
    }
}

#[cfg(any(
    feature = "teams-webrtc",
    feature = "teams-slimcore",
    all(windows, feature = "teams-webview")
))]
fn instance_messages(
    channel_id: u32,
    open: &Arc<core::sync::atomic::AtomicBool>,
    messages: Vec<ironrdp_svc::SvcMessage>,
) -> crate::rdp::RdpInputEvent {
    crate::rdp::RdpInputEvent::SendDvcInstanceMessages(crate::rdp::DvcInstanceMessages::new(
        channel_id,
        messages,
        Arc::clone(open),
    ))
}

/// Decodes remote Teams video with one of the client's H.264 decoders.
#[cfg(feature = "teams-webrtc")]
struct H264VideoDecoder(Box<dyn ironrdp_egfx::decode::H264Decoder>);

#[cfg(feature = "teams-webrtc")]
impl ironrdp_teamsredir_native::webrtc::VideoDecoder for H264VideoDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> Option<VideoFrame> {
        match self.0.decode(access_unit) {
            Ok(frame) => Some(VideoFrame {
                width: frame.width(),
                height: frame.height(),
                rgba: frame.into_data(),
            }),
            Err(error) => {
                debug!(%error, "Unable to decode Teams video");
                None
            }
        }
    }
}

/// The renderer handing the video of the session's video elements to the front end through `output_event_sender`.
///
/// It belongs to one connection: creating it drops what an earlier connection's renderer left queued.
#[cfg(feature = "teams-webrtc")]
pub(crate) fn video_renderer(output_event_sender: &crate::output_channel::OutputEventSender) -> Arc<dyn VideoRenderer> {
    Arc::new(VideoEvents(output_event_sender.teams_video_sink()))
}

/// Hands the video of the session's video elements to the front end; see `TeamsVideoQueue` for what is kept.
#[cfg(feature = "teams-webrtc")]
struct VideoEvents(crate::output_channel::TeamsVideoSink);

#[cfg(feature = "teams-webrtc")]
impl VideoRenderer for VideoEvents {
    fn frame(&self, element_id: u64, frame: VideoFrame) {
        self.0.push(TeamsVideoEvent::Frame { element_id, frame });
    }

    fn element_changed(&self, element_id: u64, state: &ElementState) {
        self.0.push(TeamsVideoEvent::ElementChanged {
            element_id,
            state: state.clone(),
        });
    }

    fn element_removed(&self, element_id: u64) {
        self.0.push(TeamsVideoEvent::ElementRemoved { element_id });
    }
}
