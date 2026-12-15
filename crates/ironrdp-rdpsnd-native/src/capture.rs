use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle, Thread};

use cpal::traits::{DeviceTrait as _, StreamTrait as _};
use cpal::{Stream, StreamConfig};
use ironrdp_rdpeai::client::{AudioPacketSink, PduResult, RdpeaiCaptureHandler};
use ironrdp_rdpeai::pdu::{MAX_DATA_PACKET_SIZE, OpenReplyPdu, pcm_format};
use ironrdp_rdpsnd::codec::AudioEncoder;
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use tracing::{debug, error, info, warn};

use crate::device::{self, DeviceSelector, Direction};

/// Highest default sample rate offered by the native capture backend, in samples per second.
const MAX_CAPTURE_SAMPLE_RATE: u32 = 48_000;

/// Allow cold CoreAudio startup to exceed 250 ms without reporting a spurious Open failure.
/// Cleanup still joins the worker, so a blocked driver can exceed this deadline.
#[cfg(not(target_os = "linux"))]
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(2);

/// Preserve the existing startup deadline for ALSA capture.
#[cfg(target_os = "linux")]
const STREAM_START_TIMEOUT: Duration = Duration::from_millis(250);

/// `KSDATAFORMAT_SUBTYPE_PCM` (`{00000001-0000-0010-8000-00aa00389b71}`).
///
/// Layout is the on-wire GUID bytes used in `WAVEFORMATEXTENSIBLE.SubFormat`.
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, // Data1
    0x00, 0x00, // Data2
    0x10, 0x00, // Data3
    0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71, // Data4
];

/// Capture settings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CaptureConfig {
    /// Input device.
    pub device: DeviceSelector,
}

/// CPAL-backed MS-RDPEAI capture handler.
///
/// The device records 16-bit PCM in the format the server's Open PDU requests. Each capture packet
/// of `FramesPerPacket` frames is then encoded to the negotiated format (PCM, G.711 or ADPCM)
/// before it is sent. A format change that keeps the sample rate and channel count switches the
/// encoder in place; one that does not restarts capture at the new parameters.
pub struct RdpeaiCaptureBackend {
    config: CaptureConfig,
    formats: Vec<AudioFormat>,
    stream_handle: Option<JoinHandle<()>>,
    stream_ended: Arc<AtomicBool>,
    stop_requested: CaptureStopSignal,
    /// Capture WAVEFORMATEX established by a successful Open (or last restart).
    open_capture_format: Option<AudioFormat>,
    /// Shared sink + packet size for the capture callback thread.
    sink_state: Arc<Mutex<Option<SinkState>>>,
}

struct SinkState {
    sink: AudioPacketSink,
    packet_size: usize,
    buffer: Vec<u8>,
    /// Encoder for the negotiated format; `None` sends the captured PCM as is.
    encoder: Option<AudioEncoder>,
    /// Samples of the packet being encoded, reused across packets.
    pcm: Vec<i16>,
}

impl Default for RdpeaiCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl RdpeaiCaptureBackend {
    pub fn new() -> Self {
        Self::with_config(CaptureConfig::default())
    }

    pub fn with_config(config: CaptureConfig) -> Self {
        Self {
            config,
            formats: default_capture_formats(),
            stream_handle: None,
            stream_ended: Arc::new(AtomicBool::new(false)),
            stop_requested: CaptureStopSignal::new(),
            open_capture_format: None,
            sink_state: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns a nonblocking signal that stops capture without joining the worker.
    ///
    /// Once requested, this backend will not start capture again.
    pub fn stop_signal(&self) -> CaptureStopSignal {
        self.stop_requested.clone()
    }

    /// Captures from `device` from now on.
    ///
    /// Running capture restarts on the new device with the same format and keeps sending to the same sink.
    /// When the new device cannot start, for instance because it cannot capture that format, capture goes back to
    /// the previous device, and selecting the new device again retries it.
    ///
    /// Capture that is open but not running, because an earlier restart failed, starts on the new device.
    // UNTESTED: the restart and the fallback; they need a capture device that starts and one that fails to.
    pub fn select_device(&mut self, device: DeviceSelector) {
        let running = self.stream_handle.is_some();
        if self.config.device == device && running {
            return;
        }
        debug!(%device, running, "Switching the audio input device");
        let previous = core::mem::replace(&mut self.config.device, device);
        // An open capture keeps its format until Close, whether or not its stream is running.
        let Some(format) = self.open_capture_format.clone() else {
            return;
        };
        let Err(error) = self.start_stream(&format) else {
            return;
        };
        if !running {
            warn!(%error, "Failed to start capture on the selected device");
            return;
        }
        warn!(%error, device = %previous, "Failed to start capture on the selected device; going back to the previous one");
        self.config.device = previous;
        if let Err(error) = self.start_stream(&format) {
            warn!(%error, "Failed to restart capture on the previous device");
        }
    }

    /// Stop the worker thread without clearing an already-installed sink.
    fn stop_worker(&mut self) {
        if let Some(handle) = self.stream_handle.take() {
            self.stream_ended.store(true, Ordering::Relaxed);
            handle.thread().unpark();
            if let Err(err) = handle.join() {
                error!(?err, "Failed to join capture stream thread");
            }
        }
    }

    fn clear_sink(&mut self) {
        if let Ok(mut guard) = self.sink_state.lock() {
            *guard = None;
        }
    }

    fn start_stream(&mut self, format: &AudioFormat) -> Result<(), String> {
        self.stop_worker();

        if self.stop_requested.is_requested() {
            return Err("capture stop was requested".to_owned());
        }

        if !is_pcm_capture_format(format) {
            return Err(format!("unsupported capture wave format: {:?}", format.format));
        }
        // MS-RDPEAI Data PDU size is fixed at 16-bit samples (nChannels * 2 * FramesPerPacket).
        if format.bits_per_sample != 16 {
            return Err(format!(
                "unsupported capture bits_per_sample: {} (PCM capture requires 16-bit)",
                format.bits_per_sample
            ));
        }

        let selector = self.config.device.clone();
        let config = StreamConfig {
            channels: format.n_channels,
            sample_rate: format.n_samples_per_sec,
            buffer_size: cpal::BufferSize::Default,
        };

        let stream_ended = Arc::new(AtomicBool::new(false));
        self.stream_ended = Arc::clone(&stream_ended);
        let sink_state = Arc::clone(&self.sink_state);
        let stop_requested = self.stop_requested.clone();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::spawn(move || {
            run_capture(
                &selector,
                &config,
                &sink_state,
                &stream_ended,
                &stop_requested,
                ready_tx,
            );
        });
        if let Ok(mut worker_thread) = self.stop_requested.worker_thread.lock() {
            *worker_thread = Some(handle.thread().clone());
        }
        self.stream_handle = Some(handle);

        self.wait_for_stream_start(ready_rx)
    }

    fn wait_for_stream_start(&mut self, ready_rx: mpsc::Receiver<Result<(), String>>) -> Result<(), String> {
        match ready_rx.recv_timeout(STREAM_START_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.stop_worker();
                Err(error)
            }
            Err(error) => {
                self.stop_worker();
                Err(format!("capture stream startup did not complete: {error}"))
            }
        }
    }

    fn change_format(
        &mut self,
        encode_format: &AudioFormat,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        let Some(capture_format) = self.open_capture_format.clone() else {
            return Ok(false);
        };
        let restart = !same_rate_and_channels(&capture_format, encode_format);
        let capture_format = if restart {
            pcm_format(encode_format.n_channels, encode_format.n_samples_per_sec, 16)
        } else {
            capture_format
        };
        let encoder = match encoder_for(&capture_format, encode_format) {
            Ok(encoder) => encoder,
            Err(error) => {
                warn!(?encode_format, error, "Rejecting FormatChange");
                return Ok(false);
            }
        };

        if restart {
            self.stop_worker();
        }
        {
            let Ok(mut guard) = self.sink_state.lock() else {
                warn!("Capture format change failed: capture state is poisoned");
                return Ok(false);
            };
            let Some(state) = guard.as_mut() else {
                return Ok(false);
            };
            state.buffer.clear();
            state.encoder = encoder;
            // INVARIANT: No new-format packet is enqueued before confirmation completes.
            confirm()?;
        }
        if restart {
            if let Err(error) = self.start_stream(&capture_format) {
                warn!(%error, "AUDIO_INPUT capture restart for FormatChange failed");
                return Ok(false);
            }
            self.open_capture_format = Some(capture_format);
        }
        debug!(?encode_format, "AUDIO_INPUT capture encoding changed");
        Ok(true)
    }
}

impl Drop for RdpeaiCaptureBackend {
    fn drop(&mut self) {
        self.close();
    }
}

/// A nonblocking request to stop an [`RdpeaiCaptureBackend`] stream.
#[derive(Clone)]
pub struct CaptureStopSignal {
    requested: Arc<AtomicBool>,
    worker_thread: Arc<Mutex<Option<Thread>>>,
}

impl CaptureStopSignal {
    fn new() -> Self {
        Self {
            requested: Arc::new(AtomicBool::new(false)),
            worker_thread: Arc::new(Mutex::new(None)),
        }
    }

    /// Requests that the capture worker stop at its next callback or wake-up.
    pub fn request_stop(&self) {
        self.requested.store(true, Ordering::Release);
        if let Ok(worker_thread) = self.worker_thread.try_lock()
            && let Some(worker_thread) = worker_thread.as_ref()
        {
            worker_thread.unpark();
        }
    }

    /// Returns whether capture has been asked to stop.
    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
}

impl RdpeaiCaptureHandler for RdpeaiCaptureBackend {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        // Every server format the encoder handles is acceptable; the server picks among them.
        let mut chosen: Vec<AudioFormat> = server_formats
            .iter()
            .filter(|format| {
                (is_pcm_capture_format(format) && format.bits_per_sample == 16) || AudioEncoder::supports(format)
            })
            .cloned()
            .collect();
        // Offer compressed formats first so that a server choosing the first usable format saves
        // uplink bandwidth; PCM stays available as the fallback every server supports.
        chosen.sort_by_key(is_pcm_capture_format);
        chosen
    }

    fn open(
        &mut self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        if packet_size == 0 || packet_size > MAX_DATA_PACKET_SIZE {
            warn!(packet_size, "Refusing capture open with invalid packet size");
            return OpenReplyPdu::E_FAIL;
        }

        let encoder = match encoder_for(capture_format, encode_format) {
            Ok(encoder) => encoder,
            Err(reason) => {
                warn!(?capture_format, ?encode_format, reason, "Refusing capture open");
                return OpenReplyPdu::E_FAIL;
            }
        };

        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(packet_size.saturating_mul(2)).is_err() {
            warn!(packet_size, "Refusing capture open: packet buffer allocation failed");
            return OpenReplyPdu::E_FAIL;
        }

        {
            let Ok(mut guard) = self.sink_state.lock() else {
                warn!("Capture open failed: capture state is poisoned");
                return OpenReplyPdu::E_FAIL;
            };
            *guard = Some(SinkState {
                sink,
                packet_size,
                buffer,
                encoder,
                pcm: Vec::new(),
            });
        }

        match self.start_stream(capture_format) {
            Ok(()) => {
                debug!(?encode_format, "AUDIO_INPUT capture encoding");
                self.open_capture_format = Some(capture_format.clone());
                OpenReplyPdu::S_OK
            }
            Err(error) => {
                warn!(%error, "AUDIO_INPUT capture open failed");
                self.clear_sink();
                self.open_capture_format = None;
                OpenReplyPdu::E_FAIL
            }
        }
    }

    fn set_format(&mut self, encode_format: &AudioFormat, packet_size: usize) -> bool {
        let _ = packet_size;
        self.change_format(encode_format, &mut || Ok(())).unwrap_or(false)
    }

    fn set_format_ordered(
        &mut self,
        encode_format: &AudioFormat,
        packet_size: usize,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        let _ = packet_size;
        self.change_format(encode_format, confirm)
    }

    fn close(&mut self) {
        self.stop_worker();
        self.clear_sink();
        self.open_capture_format = None;
    }
}

/// Result of a capture setup check, with the reason for a refusal.
type CaptureResult<T> = Result<T, &'static str>;

/// Builds the encoder from captured 16-bit PCM to `encode_format`, or `None` when the capture
/// format can be sent unchanged.
fn encoder_for(capture_format: &AudioFormat, encode_format: &AudioFormat) -> CaptureResult<Option<AudioEncoder>> {
    if !(is_pcm_capture_format(capture_format) && capture_format.bits_per_sample == 16) {
        return Err("capture format is not 16-bit PCM");
    }
    if !same_rate_and_channels(capture_format, encode_format) {
        return Err("encode format has a different sample rate or channel count than the capture format");
    }
    if is_pcm_capture_format(encode_format) && encode_format.bits_per_sample == 16 {
        return Ok(None);
    }
    AudioEncoder::new(encode_format)
        .map(Some)
        .map_err(|_| "no encoder for the encode format")
}

fn default_capture_formats() -> Vec<AudioFormat> {
    // Prefer common VoIP / Windows mic rates, mono first.
    vec![
        pcm_format(1, MAX_CAPTURE_SAMPLE_RATE, 16),
        pcm_format(1, 44100, 16),
        pcm_format(1, 22050, 16),
        pcm_format(1, 16000, 16),
        pcm_format(1, 8000, 16),
        pcm_format(2, MAX_CAPTURE_SAMPLE_RATE, 16),
        pcm_format(2, 44100, 16),
        pcm_format(2, 16000, 16),
    ]
}

/// True when `format` is ordinary 16-bit PCM or `WAVE_FORMAT_EXTENSIBLE` PCM subtype.
#[doc(hidden)]
pub fn is_pcm_capture_format(format: &AudioFormat) -> bool {
    match format.format {
        WaveFormat::PCM => true,
        WaveFormat::EXTENSIBLE => is_extensible_pcm_subtype(format),
        _ => false,
    }
}

fn is_extensible_pcm_subtype(format: &AudioFormat) -> bool {
    // WAVEFORMATEXTENSIBLE extras: wValidBitsPerSample (2) + dwChannelMask (4) + SubFormat (16).
    const SUBTYPE_OFFSET: usize = 2 /* valid bits */ + 4 /* channel mask */;
    const EXTENSIBLE_EXTRA: usize = SUBTYPE_OFFSET + 16;
    let Some(data) = format.data.as_deref() else {
        return false;
    };
    if data.len() < EXTENSIBLE_EXTRA {
        return false;
    }
    data[SUBTYPE_OFFSET..SUBTYPE_OFFSET + 16] == KSDATAFORMAT_SUBTYPE_PCM
}

fn same_rate_and_channels(a: &AudioFormat, b: &AudioFormat) -> bool {
    a.n_channels == b.n_channels && a.n_samples_per_sec == b.n_samples_per_sec
}

/// Split complete fixed-size capture packets out of `buffer`.
///
/// Used by the CPAL callback path and exposed for unit tests (`test = false` on this crate).
#[doc(hidden)]
pub fn take_capture_packets(buffer: &mut Vec<u8>, packet_size: usize) -> Vec<Vec<u8>> {
    if packet_size == 0 {
        return Vec::new();
    }
    let packets: Vec<_> = buffer.chunks_exact(packet_size).map(<[u8]>::to_vec).collect();
    buffer.drain(..packets.len() * packet_size);
    packets
}

/// Body of the capture thread: keeps an input stream open on the selected device until `ended`.
///
/// The first open reports its outcome through `ready`; later reopen failures are logged.
fn run_capture(
    selector: &DeviceSelector,
    config: &StreamConfig,
    sink_state: &Arc<Mutex<Option<SinkState>>>,
    ended: &Arc<AtomicBool>,
    stop_requested: &CaptureStopSignal,
    ready: mpsc::SyncSender<Result<(), String>>,
) {
    let mut ready = Some(ready);
    let device_lost = Arc::new(AtomicBool::new(false));

    while !ended.load(Ordering::Relaxed) && !stop_requested.is_requested() {
        // UNTESTED: the flag is cleared only while no stream exists.
        // A failed stream reports errors until it is dropped, and each sets the flag again, which would reopen the next
        // stream at once.
        device_lost.store(false, Ordering::Relaxed);
        let opened = device::open_device(selector, Direction::Input)
            .ok_or_else(|| format!("audio input device {selector} not found"))
            .and_then(|device| {
                let stream = build_input_stream(&device, config, sink_state, &device_lost, stop_requested)?;
                stream
                    .play()
                    .map_err(|error| format!("could not start the audio input stream: {error}"))?;
                Ok((device::device_id(&device), stream))
            });
        let (device_id, stream) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(error));
                    return;
                }
                warn!(%error, "Failed to reopen the audio input device; retrying");
                thread::park_timeout(device::DEVICE_RETRY_INTERVAL);
                continue;
            }
        };
        if let Some(ready) = ready.take() {
            let _ = ready.send(Ok(()));
        }
        info!(device = ?device_id, "AUDIO_INPUT capture stream running");

        device::watch_device(
            selector,
            Direction::Input,
            device_id.as_deref(),
            ended,
            &device_lost,
            || {
                if stop_requested.is_requested() {
                    ended.store(true, Ordering::Release);
                }
            },
        );
        drop(stream);
    }
    debug!("AUDIO_INPUT capture stream stopped");
}

fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "f32 sample scaled into i16 PCM range after clamp"
    )]
    {
        (clamped * 32767.0) as i16
    }
}

fn build_input_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sink_state: &Arc<Mutex<Option<SinkState>>>,
    device_lost: &Arc<AtomicBool>,
    stop_requested: &CaptureStopSignal,
) -> Result<Stream, String> {
    let capture_thread = thread::current();
    let err_fn = {
        let device_lost = Arc::clone(device_lost);
        move |error| device::stream_error(Direction::Input, error, &device_lost, &capture_thread)
    };

    // Prefer native i16; fall back to f32→i16 so CoreAudio / float WASAPI hosts still work.
    let i16_result = device.build_input_stream(
        config,
        {
            let sink_state = Arc::clone(sink_state);
            let stop_requested = stop_requested.clone();
            move |data: &[i16], _| push_samples(&sink_state, data.iter().copied(), &stop_requested)
        },
        err_fn.clone(),
        None,
    );

    match i16_result {
        Ok(stream) => Ok(stream),
        Err(i16_error) => {
            debug!(%i16_error, "I16 input stream unsupported; trying F32");
            let sink_state = Arc::clone(sink_state);
            let stop_requested = stop_requested.clone();
            device
                .build_input_stream(
                    config,
                    move |data: &[f32], _| {
                        push_samples(&sink_state, data.iter().copied().map(f32_to_i16), &stop_requested)
                    },
                    err_fn,
                    None,
                )
                .map_err(|f32_error| {
                    format!("could not build the audio input stream (i16: {i16_error}; f32: {f32_error})")
                })
        }
    }
}

fn push_samples(
    sink_state: &Arc<Mutex<Option<SinkState>>>,
    samples: impl ExactSizeIterator<Item = i16>,
    stop_requested: &CaptureStopSignal,
) {
    if stop_requested.is_requested() {
        return;
    }

    // The packets are encoded and handed to the sink under the lock, so a format change, which takes
    // the same lock, separates the packets of the old encoding from those of the new one. The sink
    // only queues the packets for the session loop (a non-blocking `try_send`).
    //
    // Unlike playback, this callback allocates: each packet leaves as an owned buffer for the uplink.
    // A packet is one `FramesPerPacket` chunk (tens of milliseconds) and ADPCM or G.711 encoding of
    // it is a single pass, and an overrun here only drops input samples rather than glitching what
    // the user hears.
    let Ok(mut guard) = sink_state.lock() else {
        return;
    };
    let Some(state) = guard.as_mut() else {
        return;
    };
    state.buffer.reserve(samples.len().saturating_mul(2));
    for sample in samples {
        state.buffer.extend_from_slice(&sample.to_le_bytes());
    }

    for packet in take_capture_packets(&mut state.buffer, state.packet_size) {
        if stop_requested.is_requested() {
            break;
        }

        let packet = match state.encoder.as_mut() {
            None => packet,
            Some(encoder) => {
                state.pcm.clear();
                state.pcm.extend(
                    packet
                        .chunks_exact(2)
                        .map(|sample| i16::from_le_bytes([sample[0], sample[1]])),
                );
                let mut wave_data = Vec::with_capacity(packet.len());
                encoder.encode(&state.pcm, &mut wave_data);
                // A packet shorter than one block leaves nothing to send until the next one.
                if wave_data.is_empty() {
                    continue;
                }
                wave_data
            }
        };
        (state.sink)(packet);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: regression #2469
    // Cold CoreAudio startup reached 348 ms before the stream became ready.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn cold_stream_start_is_not_rejected_after_250_ms() {
        let mut backend = RdpeaiCaptureBackend::new();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        backend.stream_handle = Some(thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            let _ = ready_tx.send(Ok(()));
        }));

        assert!(backend.wait_for_stream_start(ready_rx).is_ok());
    }

    // oracle: regression #2469
    #[test]
    fn stream_start_preserves_device_failure() {
        let mut backend = RdpeaiCaptureBackend::new();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        ready_tx.send(Err("device unavailable".to_owned())).unwrap();

        assert!(backend.wait_for_stream_start(ready_rx).is_err());
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.2
    #[test]
    fn format_confirmation_precedes_concurrent_capture() {
        let format = pcm_format(1, 16000, 16);
        let events = Arc::new(Mutex::new(Vec::new()));
        let packet_events = Arc::clone(&events);
        let mut backend = RdpeaiCaptureBackend::new();
        backend.open_capture_format = Some(format.clone());
        *backend.sink_state.lock().unwrap() = Some(SinkState {
            sink: Box::new(move |_| packet_events.lock().unwrap().push("data")),
            packet_size: 4,
            buffer: Vec::new(),
            encoder: None,
            pcm: Vec::new(),
        });
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let mut worker = None;
        let sink_state = Arc::clone(&backend.sink_state);
        let stop_signal = backend.stop_signal();
        let mut confirm = || {
            // oracle: mutant confirmation runs outside the sink lock
            assert!(matches!(
                sink_state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            let sink_state = Arc::clone(&sink_state);
            let stop_signal = stop_signal.clone();
            let started_tx = started_tx.clone();
            let finished_tx = finished_tx.clone();
            worker = Some(thread::spawn(move || {
                started_tx.send(()).unwrap();
                push_samples(&sink_state, [1i16, 2].into_iter(), &stop_signal);
                finished_tx.send(()).unwrap();
            }));
            started_rx.recv().unwrap();
            events.lock().unwrap().push("confirmation");
            Ok(())
        };

        assert!(backend.set_format_ordered(&format, 4, &mut confirm).unwrap());
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.unwrap().join().unwrap();
        assert_eq!(*events.lock().unwrap(), ["confirmation", "data"]);
    }
}
