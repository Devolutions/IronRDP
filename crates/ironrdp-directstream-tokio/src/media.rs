use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use ironrdp_directstream::media::{MediaChannels, VideoFrame};
use ironrdp_directstream::rtp::{AccessUnit, H264Depacketizer, RtpPacket};
use ironrdp_directstream::srtp::{DtlsSide, SrtpProfile, SrtpReceiver};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, trace};

use crate::dtls::{DtlsAssociation, Role};

/// Most RTP synchronization sources one receiver reassembles; packets of further sources are dropped.
const MAX_SOURCES: usize = 16;

/// Turns an H.264 access unit into a decoded frame; returns `None` while the decoder has no picture to show.
///
/// The access units of every RTP synchronization source of the media channel reach the same decoder, each with its
/// [`AccessUnit::ssrc`], so a decoder serving a channel with several sources keeps one decoding state per source.
pub type VideoDecoder = Box<dyn FnMut(&AccessUnit) -> Option<VideoFrame> + Send>;

/// One media channel the answer offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoStream {
    /// Media channel name, the answer's `label`, for example `applicationsharing-video`.
    pub channel: String,
    /// RTP payload types carrying H.264 (`H264/90000` or `X-H264UC/90000`).
    pub payload_types: Vec<u8>,
}

impl VideoStream {
    /// Picks the H.264 payload types of a video section.
    pub fn from_section(section: &ironrdp_directstream::sdp::VideoSection) -> Option<Self> {
        let payload_types: Vec<u8> = section
            .formats
            .iter()
            .filter(|(_, encoding)| {
                let name = encoding.split('/').next().unwrap_or_default();
                name.eq_ignore_ascii_case("H264") || name.eq_ignore_ascii_case("X-H264UC")
            })
            .map(|(payload_type, _)| *payload_type)
            .collect();
        (!payload_types.is_empty()).then(|| Self {
            channel: section
                .label
                .clone()
                .unwrap_or_else(|| ironrdp_directstream::media::DEFAULT_GFX_MEDIA_CHANNEL.to_owned()),
            payload_types,
        })
    }
}

/// Receives the SRTP video of a DTLS association, decodes it and delivers frames through [`MediaChannels`].
///
/// The channel is reported available as soon as the receiver starts; frames reach a sink once the DsGfx side opened
/// the channel, through [`MediaChannels::deliver_from`] with the RTP synchronization source they came from.
/// Each source is reassembled on its own, so several sources can share the channel.
// UNTESTED: interoperability with a session host's media stream; the MS-H264PF extensions of `X-H264UC` beyond the
// AVC base layer are dropped.
pub fn spawn_video_receiver(
    association: &DtlsAssociation,
    stream: VideoStream,
    channels: Arc<Mutex<MediaChannels>>,
    mut decoder: VideoDecoder,
) -> io::Result<JoinHandle<()>> {
    let keys = association
        .srtp_keys()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "DTLS handshake negotiated no SRTP profile"))?;
    let profile = SrtpProfile::from_id(keys.profile).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("SRTP profile {:#06x} is not supported", keys.profile),
        )
    })?;
    let side = match association.role() {
        Role::Active => DtlsSide::Client,
        Role::Passive => DtlsSide::Server,
    };
    let mut srtp = SrtpReceiver::with_profile(profile, &keys.material, side).map_err(io::Error::other)?;
    let mut datagrams: mpsc::Receiver<Vec<u8>> = association
        .take_media()
        .ok_or_else(|| io::Error::other("media datagrams already taken"))?;

    if let Ok(mut channels) = channels.lock() {
        channels.channel_available(&stream.channel);
    }

    Ok(tokio::spawn(async move {
        let mut depacketizers: HashMap<u32, H264Depacketizer> = HashMap::new();
        while let Some(datagram) = datagrams.recv().await {
            // RTCP packet types 192 to 223 share the first byte range with RTP; SRTCP is not processed.
            if datagram.get(1).is_some_and(|byte| (192..=223).contains(byte)) {
                continue;
            }
            let packet = match srtp.unprotect(&datagram) {
                Ok(packet) => packet,
                Err(error) => {
                    trace!(%error, "Dropping an SRTP packet");
                    continue;
                }
            };
            let Some(rtp) = RtpPacket::parse(&packet) else {
                continue;
            };
            if !stream.payload_types.contains(&rtp.header.payload_type) {
                continue;
            }
            let ssrc = rtp.header.ssrc;
            if !depacketizers.contains_key(&ssrc) && depacketizers.len() >= MAX_SOURCES {
                trace!(ssrc, "Dropping a packet of one RTP source too many");
                continue;
            }
            for unit in depacketizers.entry(ssrc).or_default().push(&rtp) {
                if let Some(frame) = decoder(&unit) {
                    let Ok(mut channels) = channels.lock() else {
                        return;
                    };
                    channels.deliver_from(&stream.channel, ssrc, frame);
                }
            }
        }
        debug!(channel = %stream.channel, "DirectStream video receiver stopped");
    }))
}
