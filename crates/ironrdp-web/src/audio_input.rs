//! Microphone redirection ([MS-RDPEAI] over the `AUDIO_INPUT` dynamic channel).
//!
//! Windows opens the channel when a remote application starts recording and closes it when it stops, and so does
//! GNOME Remote Desktop once something records from its PipeWire source.
//! A listener therefore hands out a fresh [`RdpeaiClient`] for every opening.
//! The capture backend lives inside that DVC processor, which must be `Send`: it only tells the session loop which
//! format the server wants, and the loop hands that to the JS callback registered with the `audio_input` extension.
//! JS captures the microphone itself and pushes 16-bit PCM back with the `audio_input_data` extension;
//! [`AudioInputSink::push`] cuts it into Data PDUs for the open channel.
//!
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/

use std::sync::{Arc, Mutex, Weak};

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
    /// Stop capturing: the server closed the device, or asked for a format that does not fit its packets.
    Close,
}

/// DRDYNVC Data PDUs for the open `AUDIO_INPUT` channel, encoded, on their way to the session loop.
///
/// Encoded because session events must be `Sync` and [`SvcMessage`] is not; the loop wraps them again (they
/// carry no extra channel flags).
#[derive(Debug)]
pub(crate) struct AudioInputUplink {
    pdus: Vec<Vec<u8>>,
    /// Dangles once the channel has closed: only its processor and capture, which go with it, keep this alive.
    channel: Weak<()>,
}

impl AudioInputUplink {
    /// Returns `None` once the channel has closed.
    /// Its ID is no longer valid then, and the server may have given it to another channel.
    pub(crate) fn into_messages(self) -> Option<Vec<SvcMessage>> {
        self.channel.upgrade()?;
        Some(self.pdus.into_iter().map(SvcMessage::from).collect())
    }
}

struct OpenCapture {
    sink: AudioPacketSink,
    packet_size: usize,
    /// INVARIANT: `buffer.len() < packet_size` whenever the lock is free
    buffer: Vec<u8>,
    /// The server switched to a format that does not fit the packets, and may switch back to one that does.
    paused: bool,
}

#[derive(Default)]
struct CaptureState {
    open: Option<OpenCapture>,
    /// [`AudioInputMessage::Open`]s on their way to JS.
    /// Until JS has them all, what it pushes is in an older format.
    untold_opens: usize,
    /// Whether the callback took the last of them, rather than throwing.
    js_has_format: bool,
    /// Counts openings, so that a backend only touches the capture it opened.
    /// The latest one gets the audio: a channel opened before it stays silent, even once the later one closes.
    opening: usize,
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
    /// closed the device, while the format does not fit its packets, and while JS has not taken the current format.
    pub(crate) fn push(&self, data: &[u8]) -> bool {
        let Ok(mut guard) = self.0.lock() else {
            return false;
        };
        if 0 < guard.untold_opens || !guard.js_has_format {
            return false;
        }
        let Some(open) = guard.open.as_mut().filter(|open| !open.paused) else {
            return false;
        };
        let mut data = data;
        while !data.is_empty() {
            // INVARIANT: open.buffer.len() < open.packet_size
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

    /// Calls the callback with `message`.
    /// What it pushes meanwhile is still in the older format.
    pub(crate) fn tell_js(&self, callback: &js_sys::Function, message: AudioInputMessage) {
        let result = callback.call1(&JsValue::NULL, &to_js(message));
        self.told_js(message, result.is_ok());
        if let Err(error) = result {
            warn!(?error, "Audio input callback failed");
        }
    }

    /// Notes that the callback was called with `message`, and whether it `took` it rather than throwing.
    fn told_js(&self, message: AudioInputMessage, took: bool) {
        if matches!(message, AudioInputMessage::Open { .. }) {
            if let Ok(mut guard) = self.0.lock() {
                guard.untold_opens = guard.untold_opens.saturating_sub(1);
                guard.js_has_format = took;
            }
        }
    }

    /// Returns the opening, which [`change_format`](Self::change_format) and [`close`](Self::close) take.
    fn open(&self, sink: AudioPacketSink, packet_size: usize) -> Option<usize> {
        let mut guard = self.0.lock().ok()?;
        guard.untold_opens += 1;
        guard.opening += 1;
        guard.open = Some(OpenCapture {
            sink,
            packet_size,
            buffer: Vec::with_capacity(packet_size),
            paused: false,
        });
        Some(guard.opening)
    }

    /// Drops the rest of the old format and calls `confirm` before any packet of the new one can be sent.
    ///
    /// Returns false, without calling `confirm`, if the capture is no longer the one `opening` started.
    fn change_format(&self, opening: usize, confirm: &mut dyn FnMut() -> PduResult<()>) -> PduResult<bool> {
        let Ok(mut guard) = self.0.lock() else {
            return Ok(false);
        };
        if guard.opening != opening {
            return Ok(false);
        }
        let Some(open) = guard.open.as_mut() else {
            return Ok(false);
        };
        open.buffer.clear();
        confirm()?;
        open.paused = false;
        guard.untold_opens += 1;
        Ok(true)
    }

    /// Stops the capture until the next [`change_format`](Self::change_format) if it is still the one `opening`
    /// started, and returns whether it was running.
    fn pause(&self, opening: usize) -> bool {
        self.0.lock().is_ok_and(|mut guard| {
            guard.opening == opening
                && guard
                    .open
                    .as_mut()
                    .is_some_and(|open| !core::mem::replace(&mut open.paused, true))
        })
    }

    /// Ends the capture if it is still the one `opening` started, and returns whether it was running.
    fn close(&self, opening: usize) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut guard| guard.opening == opening && guard.open.take().is_some_and(|open| !open.paused))
    }
}

/// Redirects the microphone when `callback` captures for it.
///
/// Sets INFO_AUDIOCAPTURE in `config` to match, which tells the server that the client can redirect one.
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
    /// The opening of the shared sink that is this backend's.
    opened: Option<usize>,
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
            opened: None,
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
            && packet_size != 0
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
        self.opened = self.sink.open(sink, packet_size);
        if self.opened.is_none() {
            warn!("Refusing audio capture open: the capture state is lost");
            return OpenReplyPdu::E_FAIL;
        }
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
        if let Some(opening) = self.opened
            && Self::can_capture(encode_format, packet_size)
            && self.sink.change_format(opening, confirm)?
        {
            self.send_open(encode_format);
        } else {
            // Rejecting the change would end the whole session, so it is confirmed all the same.
            // A format that does not fit pauses the capture until one does; a newer channel's capture goes on.
            warn!(
                ?encode_format,
                packet_size, "Not capturing audio after the format change"
            );
            confirm()?;
            if self.opened.is_some_and(|opening| self.sink.pause(opening)) {
                self.send(AudioInputMessage::Close);
            }
        }
        Ok(true)
    }

    fn close(&mut self) {
        // The client also closes a backend that never opened (channel closed during negotiation).
        if self.opened.take().is_some_and(|opening| self.sink.close(opening)) {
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
        let channel = Arc::new(());
        let client = RdpeaiClient::new(
            Box::new(WasmCaptureBackend::new(self.tx.clone(), self.sink.clone())),
            Box::new(move |_channel_id, messages| {
                let encoded = messages
                    .iter()
                    .map(SvcMessage::encode_unframed_pdu)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| ironrdp_pdu::encode_err!(error))?;
                if uplink_tx
                    .unbounded_send(RdpInputEvent::AudioInputUplink(AudioInputUplink {
                        pdus: encoded,
                        channel: Arc::downgrade(&channel),
                    }))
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
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_rdpeai::pdu::{DataPdu, FormatChangePdu, FormatsPdu, OpenPdu, RdpeaiPdu, Version, VersionPdu};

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

    /// A channel the server opened, with everything the session loop would take from its queue.
    struct ServerChannel {
        processor: Box<dyn DvcClientProcessor>,
        rx: mpsc::UnboundedReceiver<RdpInputEvent>,
        sink: AudioInputSink,
    }

    impl ServerChannel {
        /// Opens the channel and exchanges versions and formats.
        fn new(server_formats: Vec<AudioFormat>) -> Self {
            let (tx, rx) = mpsc::unbounded();
            let sink = AudioInputSink::default();
            let mut processor = AudioInputListener { tx, sink: sink.clone() }
                .create(7)
                .expect("accepted");
            processor.start(7).expect("start");
            let mut channel = Self { processor, rx, sink };
            channel.receive(&RdpeaiPdu::Version(VersionPdu::new(Version::V2)));
            channel.receive(&RdpeaiPdu::Formats(FormatsPdu::server(server_formats)));
            channel
        }

        fn receive(&mut self, pdu: &RdpeaiPdu) {
            let replies = self
                .processor
                .process(7, &encode_vec(pdu).expect("encode"))
                .expect("process");
            assert!(replies.is_empty(), "replies go through the queue");
        }

        fn receive_open(&mut self, initial_format: u32, frames_per_packet: u32, capture_format: AudioFormat) {
            self.receive(&RdpeaiPdu::Open(OpenPdu {
                frames_per_packet,
                initial_format,
                capture_format,
            }));
        }

        /// Empties the queue: what the server gets, and what the callback is told and takes.
        fn run_queue(&mut self) -> (Vec<RdpeaiPdu>, Vec<AudioInputMessage>) {
            let (mut sent, mut told) = (Vec::new(), Vec::new());
            while let Ok(event) = self.rx.try_recv() {
                match event {
                    RdpInputEvent::AudioInput(message) => {
                        self.sink.told_js(message, true);
                        told.push(message);
                    }
                    // Each PDU follows a two-byte DVC header.
                    RdpInputEvent::AudioInputUplink(uplink) => {
                        sent.extend(
                            uplink
                                .pdus
                                .iter()
                                .map(|pdu| decode::<RdpeaiPdu>(&pdu[2..]).expect("decode")),
                        );
                    }
                    _ => panic!("unexpected event"),
                }
            }
            (sent, told)
        }
    }

    /// The capture format of GNOME Remote Desktop's Open: 44.1 kHz stereo, described as WAVE_FORMAT_EXTENSIBLE.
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
        // The data is in the encoding format (initialFormat), so that is what JS captures.
        assert_eq!(
            tell_js(&mut rx, &sink),
            Some(AudioInputMessage::Open {
                sample_rate: 48_000,
                channels: 1
            })
        );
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

        // Having taken one format does not make up for throwing on the next.
        assert!(backend.set_format(&format, 960));
        sink.told_js(next_message(&mut rx).expect("open"), false);
        assert!(!sink.push(&[0; 960]));
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_close_the_callback_takes_is_not_the_next_format() {
        let (mut backend, mut rx, sink) = backend();
        let format = pcm_format(1, 48_000, 16);
        backend.open(&format, &format, 960, collecting_sink().0);
        let _ = tell_js(&mut rx, &sink);
        backend.close();
        backend.open(&format, &format, 960, collecting_sink().0);

        assert_eq!(tell_js(&mut rx, &sink), Some(AudioInputMessage::Close));
        assert!(!sink.push(&[0; 960]));
        assert!(tell_js(&mut rx, &sink).is_some());
        assert!(sink.push(&[0; 960]));
    }

    /// A channel capturing 44.1 kHz mono in packets of 441 frames, which are not whole frames of its other two formats.
    fn mono_channel() -> ServerChannel {
        let mono = pcm_format(1, 44_100, 16);
        let mut channel = ServerChannel::new(vec![mono.clone(), pcm_format(2, 44_100, 16), pcm_format(2, 22_050, 16)]);
        channel.receive_open(0, 441, mono);
        channel.run_queue();
        channel
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.1 (a format change is always confirmed, and data in the new format follows)
    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_format_that_does_not_fit_the_packets_stops_the_capture_until_one_does() {
        let mut channel = mono_channel();
        assert!(channel.sink.push(&[1; 100]));

        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(1)));
        assert_eq!(
            channel.run_queue(),
            (
                vec![RdpeaiPdu::FormatChange(FormatChangePdu::new(1))],
                vec![AudioInputMessage::Close]
            )
        );
        assert!(!channel.sink.push(&[2; 882]));

        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(0)));
        assert!(!channel.sink.push(&[3; 882]));
        assert_eq!(
            channel.run_queue(),
            (
                vec![RdpeaiPdu::FormatChange(FormatChangePdu::new(0))],
                vec![AudioInputMessage::Open {
                    sample_rate: 44_100,
                    channels: 1
                }]
            )
        );
        assert!(channel.sink.push(&[4; 882]));
        assert_eq!(
            channel.run_queue().0,
            [RdpeaiPdu::DataIncoming, RdpeaiPdu::Data(DataPdu::new(vec![4; 882]))]
        );
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.1 (a format change is always confirmed)
    // oracle: mutant a second close reported for a capture a format change had stopped
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_second_format_that_does_not_fit_is_confirmed_and_not_reported() {
        let mut channel = mono_channel();
        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(1)));
        channel.run_queue();

        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(2)));
        assert_eq!(
            channel.run_queue(),
            (vec![RdpeaiPdu::FormatChange(FormatChangePdu::new(2))], vec![])
        );
        assert!(!channel.sink.push(&[0; 882]));
    }

    // oracle: mutant a second close reported for a capture a format change had stopped, or the capture resumed
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn closing_a_stopped_capture_says_nothing_more() {
        let mut channel = mono_channel();
        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(1)));
        assert_eq!(channel.run_queue().1, [AudioInputMessage::Close]);

        channel.processor.close(7);
        assert_eq!(channel.run_queue(), (vec![], vec![]));
        assert!(!channel.sink.push(&[0; 882]));
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.2 (all data after a Format Change PDU is in the new format) and §3.2.5.1.7 (that
    // PDU precedes the Open Reply)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn replies_to_a_second_open_follow_the_data_already_queued() {
        let mono = pcm_format(1, 48_000, 16);
        let stereo = pcm_format(2, 44_100, 16);
        let mut channel = ServerChannel::new(vec![mono.clone(), stereo.clone()]);
        channel.receive_open(0, 10, mono);
        channel.run_queue();

        assert!(channel.sink.push(&[1; 20]));
        channel.receive_open(1, 10, stereo);

        assert_eq!(
            channel.run_queue().0,
            [
                RdpeaiPdu::DataIncoming,
                RdpeaiPdu::Data(DataPdu::new(vec![1; 20])),
                RdpeaiPdu::FormatChange(FormatChangePdu::new(1)),
                RdpeaiPdu::OpenReply(OpenReplyPdu::ok()),
            ]
        );
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.1 (a format change is confirmed, and data in the new format follows)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_format_change_is_confirmed_before_data_in_the_new_format() {
        let mono = pcm_format(1, 48_000, 16);
        let mut channel = ServerChannel::new(vec![mono.clone(), pcm_format(2, 44_100, 16)]);
        channel.receive_open(0, 10, mono);
        channel.run_queue();

        channel.receive(&RdpeaiPdu::FormatChange(FormatChangePdu::new(1)));
        let (mut sent, told) = channel.run_queue();
        assert_eq!(
            told,
            [AudioInputMessage::Open {
                sample_rate: 44_100,
                channels: 2
            }]
        );
        assert!(channel.sink.push(&[1; 20]));
        sent.extend(channel.run_queue().0);

        assert_eq!(
            sent,
            [
                RdpeaiPdu::FormatChange(FormatChangePdu::new(1)),
                RdpeaiPdu::DataIncoming,
                RdpeaiPdu::Data(DataPdu::new(vec![1; 20])),
            ]
        );
    }

    // oracle: reference GNOME/gnome-remote-desktop@352786374261:src/grd-rdp-dvc-audio-input.c (its formats and Open)
    // oracle: spec MS-RDPEAI §3.2.5.1.5 (the reply has the formats both sides support)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn gnome_remote_desktop_finds_a_format_and_opens() {
        let alaw = AudioFormat {
            format: WaveFormat::ALAW,
            n_avg_bytes_per_sec: 88_200,
            n_block_align: 2,
            ..pcm_format(2, 44_100, 8)
        };
        let pcm = pcm_format(2, 44_100, 16);
        let mut channel = ServerChannel::new(vec![alaw, pcm.clone()]);
        let accepted = channel.run_queue().0.into_iter().find_map(|pdu| match pdu {
            RdpeaiPdu::Formats(formats) => Some(formats.formats),
            _ => None,
        });
        assert_eq!(accepted, Some(vec![pcm]));

        channel.receive_open(0, 441, extensible_capture_format());
        let (sent, told) = channel.run_queue();
        assert!(sent.contains(&RdpeaiPdu::OpenReply(OpenReplyPdu::ok())), "{sent:?}");
        assert_eq!(
            told,
            [AudioInputMessage::Open {
                sample_rate: 44_100,
                channels: 2
            }]
        );
    }

    /// Two channels open at once, and the packets of the newer one.
    struct Overlap {
        older: WasmCaptureBackend,
        newer: WasmCaptureBackend,
        rx: mpsc::UnboundedReceiver<RdpInputEvent>,
        sink: AudioInputSink,
        packets: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Overlap {
        fn new() -> Self {
            let (mut older, mut rx, sink) = backend();
            let mut newer = WasmCaptureBackend::new(older.tx.clone(), sink.clone());
            let (packet_sink, packets) = collecting_sink();
            let format = pcm_format(1, 48_000, 16);
            older.open(&format, &format, 960, collecting_sink().0);
            newer.open(&format, &format, 960, packet_sink);
            let _ = tell_js(&mut rx, &sink);
            let _ = tell_js(&mut rx, &sink);
            Self {
                older,
                newer,
                rx,
                sink,
                packets,
            }
        }
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn closing_an_older_channel_leaves_the_newer_capture() {
        let mut overlap = Overlap::new();

        overlap.older.close();
        assert_eq!(next_message(&mut overlap.rx), None);
        assert!(overlap.sink.push(&[1; 960]));
        assert_eq!(*overlap.packets.lock().expect("lock"), [vec![1; 960]]);

        overlap.newer.close();
        assert_eq!(next_message(&mut overlap.rx), Some(AudioInputMessage::Close));
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn an_older_channel_stays_silent_after_the_newer_one_closes() {
        let mut overlap = Overlap::new();

        overlap.newer.close();
        assert_eq!(tell_js(&mut overlap.rx, &overlap.sink), Some(AudioInputMessage::Close));
        assert!(!overlap.sink.push(&[1; 960]));

        overlap.older.close();
        assert_eq!(next_message(&mut overlap.rx), None);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    // oracle: spec MS-RDPEAI §3.2.5.3.1 (a format change is always confirmed)
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_format_change_on_an_older_channel_leaves_the_newer_capture() {
        let mut overlap = Overlap::new();

        let mut confirmed = 0;
        let changed = overlap
            .older
            .set_format_ordered(&pcm_format(2, 44_100, 16), 960, &mut || {
                confirmed += 1;
                Ok(())
            });
        assert!(changed.expect("accepted"));
        assert_eq!(confirmed, 1);
        assert_eq!(next_message(&mut overlap.rx), None);
        assert!(overlap.sink.push(&[1; 960]));
        assert_eq!(*overlap.packets.lock().expect("lock"), [vec![1; 960]]);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    // oracle: spec MS-RDPEAI §3.2.5.3.2 (all data after a Format Change PDU is in the new format) and §2.2.2.3 (the
    // packet size Open set)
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
        assert!(sink.push(&[1; 100]));

        assert!(backend.set_format(&pcm_format(2, 44_100, 16), 480 * 2));
        // JS still captures in the old format.
        assert!(!sink.push(&[2; 960]));
        assert_eq!(
            tell_js(&mut rx, &sink),
            Some(AudioInputMessage::Open {
                sample_rate: 44_100,
                channels: 2
            })
        );
        // What came in the old format was dropped; the packet size stays.
        sink.push(&[3; 960]);
        let sent = packets.lock().expect("lock").clone();
        assert_eq!(sent, [vec![3; 960]]);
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

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_refused_opening_leaves_the_capture_of_another_channel() {
        let (mut older, mut rx, sink) = backend();
        let mut newer = WasmCaptureBackend::new(older.tx.clone(), sink.clone());
        let (packet_sink, packets) = collecting_sink();
        let mono = pcm_format(1, 44_100, 16);
        older.open(&mono, &mono, 882, packet_sink);
        let _ = tell_js(&mut rx, &sink);

        assert_eq!(
            newer.open(&mono, &pcm_format(2, 44_100, 16), 882, collecting_sink().0),
            OpenReplyPdu::E_FAIL
        );
        assert_eq!(next_message(&mut rx), None);
        assert!(sink.push(&[1; 882]));
        assert_eq!(*packets.lock().expect("lock"), [vec![1; 882]]);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn a_refused_opening_ends_the_capture_of_its_own_channel() {
        let mut channel = mono_channel();
        channel.receive_open(1, 441, pcm_format(1, 44_100, 16));
        assert_eq!(
            channel.run_queue(),
            (
                vec![
                    RdpeaiPdu::FormatChange(FormatChangePdu::new(1)),
                    RdpeaiPdu::OpenReply(OpenReplyPdu::fail()),
                ],
                vec![AudioInputMessage::Close]
            )
        );
        assert!(!channel.sink.push(&[0; 882]));
    }

    // oracle: mutant success reported for a capture that cannot start
    #[cfg(not(target_arch = "wasm32"))] // A panic aborts there, so nothing poisons the lock.
    #[test]
    fn open_fails_once_the_capture_state_is_lost() {
        let (mut backend, mut rx, sink) = backend();
        let poisoner = std::thread::spawn(move || {
            let _guard = sink.0.lock();
            panic!("poison the lock");
        });
        assert!(poisoner.join().is_err());

        let format = pcm_format(1, 48_000, 16);
        assert_eq!(
            backend.open(&format, &format, 960, collecting_sink().0),
            OpenReplyPdu::E_FAIL
        );
        assert_eq!(next_message(&mut rx), None);
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone
    // oracle: mutant success reported for a format JS cannot capture in
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn open_refuses_formats_it_cannot_produce() {
        let (mut backend, mut rx, _sink) = backend();
        let pcm = pcm_format(2, 44_100, 16);
        let alaw = AudioFormat {
            format: WaveFormat::ALAW,
            bits_per_sample: 8,
            ..pcm_format(2, 44_100, 8)
        };
        // A-law, then half a frame a packet, then nothing.
        for (format, packet_size) in [(&alaw, 441 * 4), (&pcm, 2), (&pcm, 0)] {
            assert_eq!(
                backend.open(&pcm, format, packet_size, collecting_sink().0),
                OpenReplyPdu::E_FAIL
            );
        }
        assert_eq!(next_message(&mut rx), None);
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use core::cell::RefCell;
    use std::rc::Rc;

    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    const OPEN: AudioInputMessage = AudioInputMessage::Open {
        sample_rate: 44_100,
        channels: 2,
    };

    fn json(message: AudioInputMessage) -> String {
        String::from(js_sys::JSON::stringify(&to_js(message)).expect("stringify"))
    }

    // oracle: mutant renaming a field or a message type, or adding fields
    #[wasm_bindgen_test]
    fn callback_contract() {
        assert_eq!(json(OPEN), r#"{"type":"open","sampleRate":44100,"channels":2}"#);
        assert_eq!(json(AudioInputMessage::Close), r#"{"type":"close"}"#);
    }

    fn opened_sink() -> AudioInputSink {
        let sink = AudioInputSink::default();
        sink.open(Box::new(|_| ()), 960);
        sink
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[wasm_bindgen_test]
    fn audio_is_taken_once_the_callback_returns() {
        let sink = opened_sink();
        let during = Rc::new(RefCell::new(Vec::new()));
        let callback = Closure::<dyn FnMut(JsValue)>::new({
            let (sink, during) = (sink.clone(), Rc::clone(&during));
            move |_| during.borrow_mut().push(sink.push(&[0; 960]))
        });

        sink.tell_js(callback.as_ref().unchecked_ref(), OPEN);

        assert_eq!(*during.borrow(), [false]);
        assert!(sink.push(&[0; 960]));
    }

    // oracle: intent crates/ironrdp-web/INTENT.md §microphone-format
    #[wasm_bindgen_test]
    fn audio_is_dropped_after_the_callback_throws() {
        let sink = opened_sink();
        sink.tell_js(&js_sys::Function::new_no_args("throw new Error('no microphone')"), OPEN);
        assert!(!sink.push(&[0; 960]));
    }
}
