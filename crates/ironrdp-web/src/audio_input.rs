//! Microphone redirection ([MS-RDPEAI] over the `AUDIO_INPUT` dynamic channel).
//!
//! Servers open the channel when a remote application starts recording and close it when it stops (Windows
//! does, and so does GNOME Remote Desktop once something records from its PipeWire source), so a listener hands
//! out a fresh [`RdpeaiClient`] for every opening. The capture backend lives inside that DVC processor, which
//! must be `Send`: it only tells the session loop which format the server wants, and the loop hands that to the
//! JS callback registered with the `audio_input` extension. JS captures the microphone itself and pushes 16-bit
//! PCM back with the `audio_input_data` extension; [`AudioInputSink::push`] cuts it into Data PDUs for the open
//! channel.
//!
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/

use std::sync::{Arc, Mutex};

use futures_channel::mpsc;
use ironrdp::connector;
use ironrdp::dvc::{DvcChannelListener, DvcClientProcessor};
use ironrdp::rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpeai::client::{AudioPacketSink, PduResult, RdpeaiCaptureHandler, RdpeaiClient};
use ironrdp_rdpeai::pdu::{OpenReplyPdu, pcm_format};
use ironrdp_svc::SvcMessage;
use tracing::{debug, warn};
use wasm_bindgen::JsValue;

use crate::session::RdpInputEvent;

/// What the capture backend tells the session loop (and so the JS callback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioInputMessage {
    /// Start capturing (or switch to this format): interleaved 16-bit PCM at this rate and channel count.
    Open { sample_rate: u32, channels: u16 },
    /// Stop capturing: the server closed the device.
    Close,
}

/// DRDYNVC Data PDUs for the open `AUDIO_INPUT` channel, encoded, on their way to the session loop.
///
/// Encoded because session events must be `Sync` and [`SvcMessage`] is not; the loop wraps them again (they
/// carry no extra channel flags).
#[derive(Debug)]
pub(crate) struct AudioInputUplink(Vec<Vec<u8>>);

impl AudioInputUplink {
    pub(crate) fn into_messages(self) -> Vec<SvcMessage> {
        self.0.into_iter().map(SvcMessage::from).collect()
    }
}

struct OpenCapture {
    sink: AudioPacketSink,
    packet_size: usize,
    buffer: Vec<u8>,
}

#[derive(Default)]
struct CaptureState {
    open: Option<OpenCapture>,
    /// [`AudioInputMessage::Open`]s on their way to JS. Until JS has them all, what it pushes is in an older format.
    untold_opens: usize,
    /// Whether the callback took the last of them, rather than throwing.
    js_has_format: bool,
}

/// Where PCM from JS goes: the open channel's packet sink, if the server has the device open.
///
/// Shared by the session (which receives the PCM) and the capture backends the listener creates.
#[derive(Clone, Default)]
pub(crate) struct AudioInputSink(Arc<Mutex<CaptureState>>);

impl AudioInputSink {
    /// Queues interleaved 16-bit little-endian PCM in the negotiated format, and sends every full packet.
    ///
    /// Returns false (and drops the data) while the server has no capture open, which is normal right after it
    /// closed the device, and while JS has yet to hear of the current format.
    pub(crate) fn push(&self, data: &[u8]) -> bool {
        let Ok(mut guard) = self.0.lock() else {
            return false;
        };
        if 0 < guard.untold_opens || !guard.js_has_format {
            return false;
        }
        let Some(open) = guard.open.as_mut() else {
            return false;
        };
        let mut data = data;
        while !data.is_empty() {
            let (head, rest) = data.split_at(data.len().min(open.packet_size - open.buffer.len()));
            open.buffer.extend_from_slice(head);
            data = rest;
            if open.buffer.len() == open.packet_size {
                let next = Vec::with_capacity(open.packet_size);
                (open.sink)(core::mem::replace(&mut open.buffer, next));
            }
        }
        true
    }

    /// Notes that the callback was called with `message`, and whether it `took` it rather than throwing.
    pub(crate) fn told_js(&self, message: AudioInputMessage, took: bool) {
        if matches!(message, AudioInputMessage::Open { .. }) {
            if let Ok(mut guard) = self.0.lock() {
                guard.untold_opens = guard.untold_opens.saturating_sub(1);
                guard.js_has_format = took;
            }
        }
    }

    fn open(&self, sink: AudioPacketSink, packet_size: usize) {
        if let Ok(mut guard) = self.0.lock() {
            guard.untold_opens += 1;
            guard.open = Some(OpenCapture {
                sink,
                packet_size,
                buffer: Vec::with_capacity(packet_size),
            });
        }
    }

    /// Drops the rest of the old format and calls `confirm` before any packet of the new one can be sent.
    fn change_format(&self, confirm: &mut dyn FnMut() -> PduResult<()>) -> PduResult<bool> {
        let Ok(mut guard) = self.0.lock() else {
            return Ok(false);
        };
        let Some(open) = guard.open.as_mut() else {
            return Ok(false);
        };
        open.buffer.clear();
        confirm()?;
        guard.untold_opens += 1;
        Ok(true)
    }

    fn close(&self) {
        if let Ok(mut guard) = self.0.lock() {
            guard.open = None;
        }
    }
}

/// Redirects the microphone when `callback` captures for it.
///
/// Servers only open the channel for clients that set INFO_AUDIOCAPTURE, which this asks for in `config`.
pub(crate) fn redirect_microphone(
    config: &mut connector::Config,
    callback: Option<&js_sys::Function>,
) -> Option<AudioInputSink> {
    config.enable_audio_capture = callback.is_some();
    callback.map(|_| AudioInputSink::default())
}

/// The capture backend of one `AUDIO_INPUT` channel opening.
pub(crate) struct WasmCaptureBackend {
    tx: mpsc::UnboundedSender<RdpInputEvent>,
    sink: AudioInputSink,
    formats: Vec<AudioFormat>,
    opened: bool,
}

impl WasmCaptureBackend {
    pub(crate) fn new(tx: mpsc::UnboundedSender<RdpInputEvent>, sink: AudioInputSink) -> Self {
        Self {
            tx,
            sink,
            // Uncompressed 16-bit PCM only: it's what the browser produces (after resampling).
            //
            // GNOME Remote Desktop only takes 44.1 kHz stereo (or A-law), and a Windows 11 host has offered 30
            // formats of which that was the only one in this list.
            // Mono first where the server also has it: it halves the upload, and a microphone is mono anyway.
            formats: vec![
                pcm_format(1, 48_000, 16),
                pcm_format(1, 44_100, 16),
                pcm_format(2, 48_000, 16),
                pcm_format(2, 44_100, 16),
                pcm_format(1, 22_050, 16),
                pcm_format(2, 22_050, 16),
                pcm_format(1, 16_000, 16),
            ],
            opened: false,
        }
    }

    fn send(&self, message: AudioInputMessage) {
        if self.tx.unbounded_send(RdpInputEvent::AudioInput(message)).is_err() {
            debug!("Audio input message dropped: the session loop is gone");
        }
    }

    fn send_open(&self, format: &AudioFormat) {
        self.send(AudioInputMessage::Open {
            sample_rate: format.n_samples_per_sec,
            channels: format.n_channels,
        });
    }

    /// Whether JS can capture in `format`, and packets of `packet_size` hold whole frames of it.
    fn can_capture(format: &AudioFormat, packet_size: usize) -> bool {
        format.format == WaveFormat::PCM
            && format.bits_per_sample == 16
            && format.n_channels != 0
            && packet_size.is_multiple_of(usize::from(format.n_channels) * 2 /* bytes per 16-bit sample */)
    }
}

impl RdpeaiCaptureHandler for WasmCaptureBackend {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn open(
        &mut self,
        _capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        // The data is in the encoding format (`initialFormat`, one of ours). The capture format of the
        // Open PDU only sets the packet size, and needn't match: GNOME Remote Desktop describes 44.1 kHz
        // stereo as WAVE_FORMAT_EXTENSIBLE.
        if !Self::can_capture(encode_format, packet_size) {
            warn!(
                ?encode_format,
                packet_size, "Refusing audio capture open: unsupported format"
            );
            return OpenReplyPdu::E_FAIL;
        }
        self.opened = true;
        self.sink.open(sink, packet_size);
        debug!(
            sample_rate = encode_format.n_samples_per_sec,
            channels = encode_format.n_channels,
            packet_size,
            "Audio capture opened"
        );
        self.send_open(encode_format);
        OpenReplyPdu::S_OK
    }

    fn set_format(&mut self, encode_format: &AudioFormat, packet_size: usize) -> bool {
        self.set_format_ordered(encode_format, packet_size, &mut || Ok(()))
            .unwrap_or(false)
    }

    fn set_format_ordered(
        &mut self,
        encode_format: &AudioFormat,
        packet_size: usize,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        if Self::can_capture(encode_format, packet_size) && self.sink.change_format(confirm)? {
            self.send_open(encode_format);
        } else {
            // Rejecting the change would end the whole session, so only the capture stops.
            warn!(
                ?encode_format,
                packet_size, "Stopping audio capture: unsupported format"
            );
            confirm()?;
            self.close();
        }
        Ok(true)
    }

    fn close(&mut self) {
        // The client also closes a backend that never opened (channel closed during negotiation).
        if core::mem::take(&mut self.opened) {
            self.sink.close();
            self.send(AudioInputMessage::Close);
        }
    }
}

/// Hands out a fresh `AUDIO_INPUT` client for every channel the server opens (see the module docs).
pub(crate) struct AudioInputListener {
    pub(crate) tx: mpsc::UnboundedSender<RdpInputEvent>,
    pub(crate) sink: AudioInputSink,
}

impl DvcChannelListener for AudioInputListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpeai::CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: u32) -> Option<Box<dyn DvcClientProcessor>> {
        let uplink_tx = self.tx.clone();
        let client = RdpeaiClient::new(
            Box::new(WasmCaptureBackend::new(self.tx.clone(), self.sink.clone())),
            Box::new(move |_channel_id, messages| {
                let encoded = messages
                    .iter()
                    .map(SvcMessage::encode_unframed_pdu)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| ironrdp_pdu::encode_err!(error))?;
                if uplink_tx
                    .unbounded_send(RdpInputEvent::AudioInputUplink(AudioInputUplink(encoded)))
                    .is_err()
                {
                    debug!("Audio input data dropped: the session loop is gone");
                }
                Ok(())
            }),
        );
        // The data goes through the session loop's queue; so must the replies, or they would overtake it.
        Some(Box::new(client.with_ordered_replies()))
    }
}

/// The message as the object the JS callback receives: `{ type: 'open', sampleRate, channels }` or
/// `{ type: 'close' }`.
pub(crate) fn to_js(message: AudioInputMessage) -> JsValue {
    let object = js_sys::Object::new();
    let set = |key: &str, value: JsValue| {
        let _ = js_sys::Reflect::set(&object, &JsValue::from_str(key), &value);
    };
    match message {
        AudioInputMessage::Open { sample_rate, channels } => {
            set("type", JsValue::from_str("open"));
            set("sampleRate", JsValue::from(sample_rate));
            set("channels", JsValue::from(channels));
        }
        AudioInputMessage::Close => set("type", JsValue::from_str("close")),
    }
    object.into()
}

#[cfg(test)]
mod tests {
    use ironrdp_core::encode_vec;
    use ironrdp_rdpeai::pdu::{FormatsPdu, OpenPdu, RdpeaiPdu, Version, VersionPdu};

    use super::*;

    fn backend() -> (
        WasmCaptureBackend,
        mpsc::UnboundedReceiver<RdpInputEvent>,
        AudioInputSink,
    ) {
        let (tx, rx) = mpsc::unbounded();
        let sink = AudioInputSink::default();
        (WasmCaptureBackend::new(tx, sink.clone()), rx, sink)
    }

    fn collecting_sink() -> (AudioPacketSink, Arc<Mutex<Vec<Vec<u8>>>>) {
        let packets = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&packets);
        (
            Box::new(move |packet| collected.lock().expect("lock").push(packet)),
            packets,
        )
    }

    fn next_message(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>) -> Option<AudioInputMessage> {
        match rx.try_recv() {
            Ok(RdpInputEvent::AudioInput(message)) => Some(message),
            _ => None,
        }
    }

    /// Hands the next message to JS, as the session loop does.
    fn tell_js(rx: &mut mpsc::UnboundedReceiver<RdpInputEvent>, sink: &AudioInputSink) -> Option<AudioInputMessage> {
        let message = next_message(rx)?;
        sink.told_js(message, true);
        Some(message)
    }

    /// GNOME Remote Desktop's Open: 441 frames of 44.1 kHz stereo, described as WAVE_FORMAT_EXTENSIBLE.
    fn extensible_capture_format() -> AudioFormat {
        AudioFormat {
            format: WaveFormat::EXTENSIBLE,
            data: Some(vec![0; 22]),
            ..pcm_format(2, 44_100, 16)
        }
    }

    // oracle: spec MS-RDPEAI §2.2.2.3 (FramesPerPacket)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn open_reports_the_encoding_format_and_packetizes_pushed_pcm() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, packets) = collecting_sink();
        let result = backend.open(
            &extensible_capture_format(),
            &pcm_format(2, 44_100, 16),
            441 * 4,
            packet_sink,
        );
        assert_eq!(result, OpenReplyPdu::S_OK);
        assert_eq!(
            tell_js(&mut rx, &sink),
            Some(AudioInputMessage::Open {
                sample_rate: 44_100,
                channels: 2
            })
        );

        assert!(sink.push(&[1; 1000]));
        assert!(packets.lock().expect("lock").is_empty());
        assert!(sink.push(&[2; 3000]));
        let sent = packets.lock().expect("lock").clone();
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|packet| packet.len() == 1764));
        assert_eq!(&sent[0][..1000], &[1; 1000][..]);
        assert_eq!(sent[0][1000], 2);
    }

    // oracle: spec MS-RDPEAI §2.2.2.3 (a Data PDU holds nChannels * 2 * FramesPerPacket bytes of the capture format)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn packet_length_follows_the_capture_format() {
        // Stereo capture described, mono encoding chosen.
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, packets) = collecting_sink();
        let capture = pcm_format(2, 48_000, 16);
        assert_eq!(
            backend.open(&capture, &pcm_format(1, 48_000, 16), 480 * 4, packet_sink),
            OpenReplyPdu::S_OK
        );
        let _ = tell_js(&mut rx, &sink);
        sink.push(&[0; 1919]);
        assert!(packets.lock().expect("lock").is_empty());
        sink.push(&[0; 1]);
        assert_eq!(packets.lock().expect("lock").len(), 1);
    }

    // oracle: spec MS-RDPEAI §2.2.2.3 (every Data PDU has the size Open set)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn pushed_audio_is_cut_into_whole_packets_in_order() {
        let audio: Vec<u8> = (0..=u8::MAX).cycle().take(1000).collect();
        for piece in 1..=audio.len() {
            let (mut backend, mut rx, sink) = backend();
            let (packet_sink, packets) = collecting_sink();
            let format = pcm_format(1, 48_000, 16);
            backend.open(&format, &format, 64, packet_sink);
            let _ = tell_js(&mut rx, &sink);
            for data in audio.chunks(piece) {
                assert!(sink.push(data));
            }
            let packets = packets.lock().expect("lock");
            assert!(packets.iter().all(|packet| packet.len() == 64), "pieces of {piece}");
            assert_eq!(packets.concat(), audio[..960], "pieces of {piece}");
        }
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn data_is_dropped_while_the_callback_throws() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, _packets) = collecting_sink();
        let format = pcm_format(1, 48_000, 16);
        backend.open(&format, &format, 960, packet_sink);
        sink.told_js(next_message(&mut rx).expect("open"), false);
        assert!(!sink.push(&[0; 960]));

        // A later format that the callback takes is captured again.
        assert!(backend.set_format(&pcm_format(2, 44_100, 16), 960));
        assert!(tell_js(&mut rx, &sink).is_some());
        assert!(sink.push(&[0; 960]));
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.1 (a format change is always confirmed)
    // oracle: mutant the change rejected, which ends the session
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_format_that_does_not_fit_the_packets_stops_only_the_capture() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, _packets) = collecting_sink();
        let mono = pcm_format(1, 44_100, 16);
        backend.open(&mono, &mono, 441 * 2, packet_sink);
        let _ = tell_js(&mut rx, &sink);

        // 882 bytes are not a whole number of stereo frames. The way back then finds the capture closed.
        for format in [pcm_format(2, 44_100, 16), mono] {
            let mut confirmed = 0;
            let changed = backend.set_format_ordered(&format, 441 * 2, &mut || {
                confirmed += 1;
                Ok(())
            });
            assert!(changed.expect("accepted"));
            assert_eq!(confirmed, 1);
            assert!(!sink.push(&[0; 882]));
        }
        assert_eq!(next_message(&mut rx), Some(AudioInputMessage::Close));
        assert_eq!(next_message(&mut rx), None);
    }

    // oracle: spec MS-RDPEAI §3.2.5.1.7 and §3.1.1 (the confirmation precedes the data in the format it confirms)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn replies_to_a_second_open_follow_the_data_already_queued() {
        let (tx, mut rx) = mpsc::unbounded();
        let sink = AudioInputSink::default();
        let mut channel = AudioInputListener { tx, sink: sink.clone() }
            .create(7)
            .expect("accepted");
        channel.start(7).expect("start");
        let format = pcm_format(1, 48_000, 16);
        let open = RdpeaiPdu::Open(OpenPdu {
            frames_per_packet: 10,
            initial_format: 0,
            capture_format: format.clone(),
        });
        for pdu in [
            RdpeaiPdu::Version(VersionPdu::new(Version::V2)),
            RdpeaiPdu::Formats(FormatsPdu::server(vec![format])),
            open.clone(),
        ] {
            let replies = channel.process(7, &encode_vec(&pdu).expect("encode")).expect("process");
            assert!(replies.is_empty(), "replies go through the queue");
        }
        // The message IDs queued for the server, each after a two-byte DVC header.
        let mut queued = |sink: &AudioInputSink| {
            let mut ids = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    RdpInputEvent::AudioInput(message) => sink.told_js(message, true),
                    RdpInputEvent::AudioInputUplink(uplink) => ids.extend(uplink.0.iter().map(|pdu| pdu[2])),
                    _ => panic!("unexpected event"),
                }
            }
            ids
        };
        queued(&sink);
        assert!(sink.push(&[0; 20]));
        let _ = channel
            .process(7, &encode_vec(&open).expect("encode"))
            .expect("process");

        // Incoming Data, Data, then Format Change and Open Reply.
        assert_eq!(queued(&sink), [5, 6, 7, 4]);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn format_change_keeps_the_packet_size_and_tells_js() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, packets) = collecting_sink();
        backend.open(
            &pcm_format(1, 48_000, 16),
            &pcm_format(1, 48_000, 16),
            480 * 2,
            packet_sink,
        );
        let _ = tell_js(&mut rx, &sink);
        assert!(sink.push(&[0; 100]));

        assert!(backend.set_format(&pcm_format(2, 44_100, 16), 480 * 2));
        // JS still captures in the old format.
        assert!(!sink.push(&[1; 960]));
        assert_eq!(
            tell_js(&mut rx, &sink),
            Some(AudioInputMessage::Open {
                sample_rate: 44_100,
                channels: 2
            })
        );
        // What came in the old format was dropped; the packet size stays.
        sink.push(&[0; 960]);
        let sent = packets.lock().expect("lock").clone();
        assert_eq!(sent, [vec![0; 960]]);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn data_waits_until_js_has_the_last_of_several_formats() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, packets) = collecting_sink();
        let first = pcm_format(1, 48_000, 16);
        backend.open(&first, &first, 480 * 2, packet_sink);
        assert!(backend.set_format(&pcm_format(2, 44_100, 16), 480 * 2));

        let _ = tell_js(&mut rx, &sink);
        assert!(!sink.push(&[0; 960]));
        let _ = tell_js(&mut rx, &sink);
        assert!(sink.push(&[0; 960]));
        assert_eq!(packets.lock().expect("lock").len(), 1);
    }

    // oracle: mutant audio forwarded after the server closed the device, or the close reported twice
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn close_stops_forwarding_and_is_reported_once() {
        let (mut backend, mut rx, sink) = backend();
        let (packet_sink, packets) = collecting_sink();
        backend.open(
            &pcm_format(1, 16_000, 16),
            &pcm_format(1, 16_000, 16),
            160 * 2,
            packet_sink,
        );
        let _ = tell_js(&mut rx, &sink);

        backend.close();
        backend.close();
        assert_eq!(next_message(&mut rx), Some(AudioInputMessage::Close));
        assert_eq!(next_message(&mut rx), None);
        assert!(!sink.push(&[0; 640]));
        assert!(packets.lock().expect("lock").is_empty());
    }

    // oracle: mutant a close reported for a device JS was never told to open
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn close_without_open_says_nothing() {
        let (mut backend, mut rx, _sink) = backend();
        backend.close();
        assert_eq!(next_message(&mut rx), None);
    }

    // oracle: mutant success reported for a format JS cannot capture in
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn open_refuses_formats_it_cannot_produce() {
        let (mut backend, mut rx, _sink) = backend();
        let (packet_sink, _) = collecting_sink();
        let alaw = AudioFormat {
            format: WaveFormat::ALAW,
            bits_per_sample: 8,
            ..pcm_format(2, 44_100, 8)
        };
        assert_eq!(
            backend.open(&pcm_format(2, 44_100, 16), &alaw, 441 * 4, packet_sink),
            OpenReplyPdu::E_FAIL
        );
        assert_eq!(next_message(&mut rx), None);
    }
}
