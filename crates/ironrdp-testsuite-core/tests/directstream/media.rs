use std::sync::{Arc, Mutex};

use ironrdp_directstream::media::{
    DEFAULT_GFX_MEDIA_CHANNEL, MediaChannels, MediaError, MediaFrameSink, PixelFormat, VideoFrame,
};

#[derive(Clone, Default)]
struct RecordingSink(Arc<Mutex<Vec<(String, u64)>>>);

impl MediaFrameSink for RecordingSink {
    fn frame_received(&mut self, channel: &str, frame: VideoFrame) {
        self.0.lock().expect("lock").push((channel.to_owned(), frame.timestamp));
    }
}

fn frame(timestamp: u64) -> VideoFrame {
    VideoFrame {
        width: 2,
        height: 2,
        stride: 8,
        format: PixelFormat::Bgrx32,
        timestamp,
        data: vec![0; 16],
    }
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Media channels
fn default_channel_name() {
    assert_eq!(DEFAULT_GFX_MEDIA_CHANNEL, "applicationsharing-video");
}

#[test]
// oracle: reference Windows App 2.0.1747.0 as recorded in crates/ironrdp-directstream/PROTOCOL.md §Media channels
fn frames_reach_the_sink_of_their_open_channel() {
    let mut channels = MediaChannels::new();
    assert!(channels.channel_available(DEFAULT_GFX_MEDIA_CHANNEL));
    assert!(!channels.channel_available(DEFAULT_GFX_MEDIA_CHANNEL));
    assert!(channels.channel_available("other"));

    let sink = RecordingSink::default();
    channels
        .open(DEFAULT_GFX_MEDIA_CHANNEL, Box::new(sink.clone()))
        .expect("open");
    assert!(channels.is_open(DEFAULT_GFX_MEDIA_CHANNEL));
    assert!(channels.deliver(DEFAULT_GFX_MEDIA_CHANNEL, frame(1)));
    assert!(!channels.deliver("other", frame(2)));
    assert_eq!(
        *sink.0.lock().expect("lock"),
        [(DEFAULT_GFX_MEDIA_CHANNEL.to_owned(), 1)]
    );

    channels.close(DEFAULT_GFX_MEDIA_CHANNEL).expect("close");
    assert!(!channels.deliver(DEFAULT_GFX_MEDIA_CHANNEL, frame(3)));
    assert!(channels.is_available(DEFAULT_GFX_MEDIA_CHANNEL));
}

#[test]
// oracle: mutant opening a channel that is already open
fn open_and_close_errors() {
    let mut channels = MediaChannels::new();
    assert_eq!(
        channels.open("missing", Box::new(RecordingSink::default())),
        Err(MediaError::NotAvailable("missing".to_owned()))
    );
    channels.channel_available("video");
    channels
        .open("video", Box::new(RecordingSink::default()))
        .expect("open");
    assert_eq!(
        channels.open("video", Box::new(RecordingSink::default())),
        Err(MediaError::AlreadyOpen("video".to_owned()))
    );
    channels.channel_removed("video");
    assert!(!channels.is_open("video"));
    assert!(!channels.is_available("video"));
    assert_eq!(channels.close("video"), Err(MediaError::NotOpen("video".to_owned())));
}
