mod convert;

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle, Thread};
use std::time::Instant;

use cpal::traits::{DeviceTrait as _, StreamTrait};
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
/// The device records in the requested format when possible.
/// A fixed-rate multichannel microphone can also feed the negotiated stream by conversion.
/// The capture packet size stays fixed at the value established by Open.
/// Format changes replace the converter and encoder in place, even when the rate or channel count changes.
/// The Open packet must hold a whole number of 16-bit frames in the new layout.
/// Otherwise the backend rejects the change and the channel stops capture.
pub struct RdpeaiCaptureBackend {
    config: CaptureConfig,
    formats: Vec<AudioFormat>,
    stream_handle: Option<JoinHandle<()>>,
    stream_ended: Arc<AtomicBool>,
    stop_requested: CaptureStopSignal,
    /// The device layout suggested by Open, independent of the current wire format.
    open_capture_format: Option<AudioFormat>,
    /// Shared packet buffer and conversion state for the capture callback thread.
    sink_state: Arc<Mutex<Option<SinkState>>>,
}

struct SinkState {
    sink: AudioPacketSink,
    packet_size: usize,
    /// Encoder for the negotiated format.
    /// `None` sends 16-bit PCM.
    encoder: Option<AudioEncoder>,
    pcm: Vec<i16>,
    source: StreamConfig,
    target: StreamConfig,
    converter: Option<convert::Converter>,
}

fn stream_config(format: &AudioFormat) -> StreamConfig {
    StreamConfig {
        channels: format.n_channels,
        sample_rate: format.n_samples_per_sec,
        buffer_size: cpal::BufferSize::Default,
    }
}

impl SinkState {
    // MS-RDPEAI §2.2.2.3. The suggested capture layout, the actual device
    // layout and the required wire layout can all differ. Convert from
    // the device to the encoder in one step. A format change never needs
    // to close a working microphone.
    fn set_layout(&mut self, source: StreamConfig, target: StreamConfig) -> CaptureResult<()> {
        let converter = convert::Converter::new(&source, &target).ok_or("unsupported capture or encode layout")?;
        if !self.packet_size.is_multiple_of(usize::from(target.channels) * 2) {
            return Err("packet does not contain whole interleaved frames");
        }
        self.pcm.clear();
        self.converter =
            (source.sample_rate != target.sample_rate || source.channels != target.channels).then_some(converter);
        self.source = source;
        self.target = target;
        Ok(())
    }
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
        let config = stream_config(format);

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
        let encoder = match encoder_for(encode_format) {
            Ok(encoder) => encoder,
            Err(error) => {
                warn!(?encode_format, error, "Rejecting FormatChange");
                return Ok(false);
            }
        };

        {
            let Ok(mut guard) = self.sink_state.lock() else {
                warn!("Capture format change failed: capture state is poisoned");
                return Ok(false);
            };
            let Some(state) = guard.as_mut() else {
                return Ok(false);
            };
            if let Err(error) = state.set_layout(state.source.clone(), stream_config(encode_format)) {
                warn!(?encode_format, error, "Rejecting FormatChange");
                return Ok(false);
            }
            state.encoder = encoder;
            // INVARIANT: No new-format packet is enqueued before confirmation completes.
            confirm()?;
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
                convert::supported(format.n_channels, format.n_samples_per_sec)
                    && ((is_pcm_capture_format(format) && format.bits_per_sample == 16)
                        || AudioEncoder::supports(format))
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
        if packet_size == 0 || !packet_size.is_multiple_of(2) || packet_size > MAX_DATA_PACKET_SIZE {
            warn!(packet_size, "Refusing capture open with invalid packet size");
            return OpenReplyPdu::E_FAIL;
        }

        let encoder = match encoder_for(encode_format) {
            Ok(encoder) => encoder,
            Err(reason) => {
                warn!(?capture_format, ?encode_format, reason, "Refusing capture open");
                return OpenReplyPdu::E_FAIL;
            }
        };

        let mut pcm = Vec::new();
        if pcm.try_reserve_exact(packet_size / 2).is_err() {
            warn!(packet_size, "Refusing capture open: packet buffer allocation failed");
            return OpenReplyPdu::E_FAIL;
        }

        {
            let Ok(mut guard) = self.sink_state.lock() else {
                warn!("Capture open failed: capture state is poisoned");
                return OpenReplyPdu::E_FAIL;
            };
            let mut state = SinkState {
                sink,
                packet_size,
                encoder,
                pcm,
                source: stream_config(capture_format),
                target: stream_config(encode_format),
                converter: None,
            };
            if let Err(reason) = state.set_layout(state.source.clone(), state.target.clone()) {
                warn!(?capture_format, ?encode_format, reason, "Refusing capture open");
                return OpenReplyPdu::E_FAIL;
            }
            *guard = Some(state);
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

/// Convert interleaved 16-bit PCM at the wire rate to the selected encoding.
fn encoder_for(encode_format: &AudioFormat) -> CaptureResult<Option<AudioEncoder>> {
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

/// Split complete fixed-size capture packets out of `buffer`.
///
/// Retained for callers that already have a byte buffer.
/// The native callback holds PCM samples.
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
    let mut retry = crate::retry::DeviceRetry::default();
    let device_lost = Arc::new(AtomicBool::new(false));

    while !ended.load(Ordering::Relaxed) && !stop_requested.is_requested() {
        // UNTESTED: the flag is cleared only while no stream exists.
        // A failed stream reports errors until it is dropped, and each sets the flag again, which would reopen the next
        // stream at once.
        device_lost.store(false, Ordering::Relaxed);
        let opened = device::open_device(selector, Direction::Input)
            .ok_or_else(|| format!("audio input device {selector} not found"))
            .and_then(|device| {
                let stream = start_input_stream(ended, stop_requested, || {
                    build_input_stream(&device, config, sink_state, &device_lost, stop_requested)
                })?;
                Ok((device::device_id(&device), stream))
            });
        let (device_id, stream) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(error));
                    return;
                }
                let delay = retry.failed(Instant::now(), || {
                    warn!(%error, "Failed to reopen the audio input device; retrying");
                });
                // UNTESTED: shutdown must interrupt a retry even during a long outage.
                // Close the session with the device still absent and check that the worker exits promptly.
                thread::park_timeout(delay);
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
        retry = crate::retry::DeviceRetry::after_disconnect(Instant::now());
    }
    debug!("AUDIO_INPUT capture stream stopped");
}

fn start_input_stream<S: StreamTrait>(
    ended: &AtomicBool,
    stop_requested: &CaptureStopSignal,
    open: impl FnOnce() -> Result<S, String>,
) -> Result<S, String> {
    let stream = open()?;
    // Opening the device may block past a stop request or the startup deadline.
    if stop_requested.is_requested() || ended.load(Ordering::Acquire) {
        return Err("audio input was closed during startup".to_owned());
    }
    stream
        .play()
        .map_err(|error| format!("could not start the audio input stream: {error}"))?;
    Ok(stream)
}

// Select once at stream creation. The callback reads the native slice in
// place and converts it directly into the negotiated 16-bit capture packet.
type ReadPcm = fn(&cpal::Data, &Mutex<Option<SinkState>>, &CaptureStopSignal);

fn read_pcm<T: cpal::SizedSample>(
    data: &cpal::Data,
    sink_state: &Mutex<Option<SinkState>>,
    stop_requested: &CaptureStopSignal,
) where
    i16: cpal::FromSample<T>,
{
    if let Some(samples) = data.as_slice::<T>() {
        let pcm = samples.iter().copied().map(cpal::Sample::to_sample::<i16>);
        push_samples(sink_state, pcm, stop_requested);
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

    open_input_stream(
        config,
        sink_state,
        || device.default_input_config().ok(),
        |source, format, read| {
            let sink_state = Arc::clone(sink_state);
            let stop_requested = stop_requested.clone();
            device
                .build_input_stream_raw(
                    source,
                    format,
                    move |data, _| read(data, &sink_state, &stop_requested),
                    err_fn.clone(),
                    None,
                )
                .map_err(|error| error.to_string())
        },
    )
}

/// Try the requested recording layout before querying the device default.
/// Every attempt uses the same negotiated output layout and packet size.
fn open_input_stream<T>(
    config: &StreamConfig,
    sink_state: &Mutex<Option<SinkState>>,
    native: impl FnOnce() -> Option<cpal::SupportedStreamConfig>,
    open: impl Fn(&StreamConfig, cpal::SampleFormat, ReadPcm) -> Result<T, String>,
) -> Result<T, String> {
    let build = |source: &StreamConfig, format: cpal::SampleFormat| {
        let read: ReadPcm = match format {
            cpal::SampleFormat::I8 => read_pcm::<i8>,
            cpal::SampleFormat::I16 => read_pcm::<i16>,
            cpal::SampleFormat::I24 => read_pcm::<cpal::I24>,
            cpal::SampleFormat::I32 => read_pcm::<i32>,
            cpal::SampleFormat::I64 => read_pcm::<i64>,
            cpal::SampleFormat::U8 => read_pcm::<u8>,
            cpal::SampleFormat::U16 => read_pcm::<u16>,
            cpal::SampleFormat::U24 => read_pcm::<cpal::U24>,
            cpal::SampleFormat::U32 => read_pcm::<u32>,
            cpal::SampleFormat::U64 => read_pcm::<u64>,
            cpal::SampleFormat::F32 => read_pcm::<f32>,
            cpal::SampleFormat::F64 => read_pcm::<f64>,
            _ => return Err(format!("unsupported microphone sample format: {format}")),
        };
        {
            let mut guard = sink_state.lock().map_err(|_| "capture state is poisoned")?;
            let state = guard.as_mut().ok_or("capture was stopped")?;
            state.set_layout(source.clone(), state.target.clone())?;
        }
        open(source, format, read)
    };

    let requested = build(config, cpal::SampleFormat::I16).or_else(|_| build(config, cpal::SampleFormat::F32));
    requested.or_else(|error| {
        // A USB microphone may be mono-only or have a fixed clock. Convert
        // its native format without changing what was negotiated with Windows.
        let Some(native) = native() else { return Err(error) };
        let format = native.sample_format();
        let source = native.config();
        debug!(?source, ?format, %error, "Trying the microphone's native layout");
        build(&source, format)
    })
}

fn push_samples(
    sink_state: &Mutex<Option<SinkState>>,
    samples: impl Iterator<Item = i16>,
    stop_requested: &CaptureStopSignal,
) {
    if stop_requested.is_requested() {
        return;
    }

    // The format change and its confirmation use the same lock. Keep one
    // partially filled PCM packet between callbacks, with no intermediate
    // byte copies or allocations proportional to the device period.
    let Ok(mut guard) = sink_state.lock() else {
        return;
    };
    let Some(state) = guard.as_mut() else {
        return;
    };
    let submit = |sample| {
        state.pcm.push(sample);
        if state.pcm.len() == state.packet_size / 2 {
            let mut packet = Vec::with_capacity(state.packet_size);
            if let Some(encoder) = state.encoder.as_mut() {
                encoder.encode(&state.pcm, &mut packet);
            } else {
                for sample in &state.pcm {
                    packet.extend_from_slice(&sample.to_le_bytes());
                }
            }
            state.pcm.clear();
            // A compressed block may span more than one capture packet.
            if !packet.is_empty() && !stop_requested.is_requested() {
                (state.sink)(packet);
            }
        }
    };
    if let Some(converter) = state.converter.as_mut() {
        converter.push(samples, submit);
    } else {
        samples.for_each(submit);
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

    fn probe_start(while_opening: impl FnOnce(&AtomicBool, &CaptureStopSignal)) -> (Result<(), String>, usize) {
        use core::cell::Cell;

        struct Probe<'a>(&'a Cell<usize>);

        impl StreamTrait for Probe<'_> {
            fn play(&self) -> Result<(), cpal::PlayStreamError> {
                self.0.set(self.0.get() + 1);
                Ok(())
            }

            fn pause(&self) -> Result<(), cpal::PauseStreamError> {
                unreachable!()
            }
        }

        let ended = AtomicBool::new(false);
        let stop = CaptureStopSignal::new();
        let starts = Cell::new(0);
        let result = start_input_stream(&ended, &stop, || {
            while_opening(&ended, &stop);
            Ok(Probe(&starts))
        });
        (result.map(drop), starts.get())
    }

    // oracle: mutant skipping play() would leave an accepted microphone silent.
    #[test]
    fn a_ready_capture_stream_starts_once() {
        let (result, starts) = probe_start(|_, _| {});
        result.unwrap();
        assert_eq!(starts, 1);
    }

    // oracle: mutant checking the stop signal only before opening the microphone.
    #[test]
    fn a_stop_request_during_open_prevents_capture() {
        let (result, starts) = probe_start(|_, stop| stop.request_stop());
        assert!(result.is_err());
        assert_eq!(starts, 0);
    }

    // oracle: mutant ignoring the ended flag after the caller timed out.
    #[test]
    fn ending_the_worker_during_open_prevents_capture() {
        let (result, starts) = probe_start(|ended, _| ended.store(true, Ordering::Release));
        assert!(result.is_err());
        assert_eq!(starts, 0);
    }

    fn mono_packet_sink() -> (Mutex<Option<SinkState>>, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let state = Mutex::new(Some(SinkState {
            sink: Box::new(move |bytes| tx.send(bytes).unwrap()),
            packet_size: 4,
            encoder: None,
            source: stream_config(&pcm_format(1, 16_000, 16)),
            target: stream_config(&pcm_format(1, 16_000, 16)),
            converter: None,
            pcm: Vec::with_capacity(2),
        }));
        (state, rx)
    }

    // oracle: mutant stopping or replacing the device worker on a change of rate and channels.
    #[test]
    fn format_change_keeps_the_running_capture_worker() {
        let (state, _rx) = mono_packet_sink();
        let mut backend = RdpeaiCaptureBackend::new();
        backend.sink_state = Arc::new(state);
        let ended = Arc::clone(&backend.stream_ended);
        let worker = thread::spawn(move || {
            while !ended.load(Ordering::Acquire) {
                thread::park();
            }
        });
        let id = worker.thread().id();
        backend.stream_handle = Some(worker);

        assert!(
            backend
                .set_format_ordered(&pcm_format(2, 48_000, 16), 4, &mut || Ok(()))
                .unwrap()
        );
        let running = backend.stream_handle.as_ref().unwrap();
        assert_eq!(running.thread().id(), id);
        assert!(!running.is_finished());
        assert!(!backend.stream_ended.load(Ordering::Acquire));
        backend.close();
        assert!(backend.stream_handle.is_none());
    }

    // oracle: mutant collecting the whole callback or retaining its allocation in one packet.
    #[test]
    fn large_device_callback_emits_each_packet_before_reading_the_next() {
        let (state, rx) = mono_packet_sink();
        // Observe each four-byte packet before providing another sample. This also
        // checks the final complete packet before the single trailing sample.
        let samples = (0i16..=16_384).inspect(|&i| {
            if i != 0 && i % 2 == 0 {
                let packet = rx.try_recv().unwrap();
                assert_eq!(packet.len(), 4);
                assert_eq!(packet.capacity(), 4);
            }
        });
        push_samples(&state, samples, &CaptureStopSignal::new());
        let guard = state.lock().unwrap();
        let pending = &guard.as_ref().unwrap().pcm;
        assert_eq!(pending, &[16_384]);
        assert_eq!(pending.capacity(), 2);
    }

    // oracle: mutant selecting the wrong raw reader, treating unsigned silence as zero
    // or failing to scale floating-point samples to the signed 16-bit wire range.
    #[test]
    fn selected_readers_deliver_native_silence_and_extrema_as_little_endian_pcm() {
        macro_rules! check {
            ($ty:ty, $low:expr, $silence:expr, $high:expr, $peak_low_byte:expr) => {{
                let (state, rx) = mono_packet_sink();
                let requested = stream_config(&pcm_format(1, 16_000, 16));
                let format = <$ty as cpal::SizedSample>::FORMAT;
                let read = open_input_stream(
                    &requested,
                    &state,
                    || {
                        Some(cpal::SupportedStreamConfig::new(
                            1,
                            16_000,
                            cpal::SupportedBufferSize::Unknown,
                            format,
                        ))
                    },
                    |_, candidate, reader| {
                        if candidate == format {
                            Ok(reader)
                        } else {
                            Err("unsupported sample type".to_owned())
                        }
                    },
                )
                .unwrap();

                let mut samples: [$ty; 4] = [$low, $silence, $high, $silence];
                // SAFETY: this initialized array has exactly four samples of the
                // selected CPAL type. The synchronous callback only borrows it,
                // and both the data view and the callback end before it is dropped.
                let data = unsafe { cpal::Data::from_parts(samples.as_mut_ptr().cast(), samples.len(), format) };
                read(&data, &state, &CaptureStopSignal::new());
                assert_eq!(rx.try_recv().unwrap(), [0, 128, 0, 0], "{format}");
                assert_eq!(rx.try_recv().unwrap(), [$peak_low_byte, 127, 0, 0], "{format}");
                assert!(rx.try_recv().is_err());
            }};
        }

        // Eight-bit PCM shifts left by eight, so its positive peak is 0x7f00.
        check!(i8, i8::MIN, 0, i8::MAX, 0);
        check!(u8, 0, 128, u8::MAX, 0);
        check!(i16, i16::MIN, 0, i16::MAX, 255);
        check!(u16, 0, 1 << 15, u16::MAX, 255);
        check!(
            cpal::I24,
            cpal::I24::new(-8_388_608).unwrap(),
            cpal::I24::new(0).unwrap(),
            cpal::I24::new(8_388_607).unwrap(),
            255
        );
        check!(
            cpal::U24,
            cpal::U24::new(0).unwrap(),
            cpal::U24::new(8_388_608).unwrap(),
            cpal::U24::new(16_777_215).unwrap(),
            255
        );
        check!(i32, i32::MIN, 0, i32::MAX, 255);
        check!(u32, 0, 1 << 31, u32::MAX, 255);
        check!(i64, i64::MIN, 0, i64::MAX, 255);
        check!(u64, 0, 1 << 63, u64::MAX, 255);
        check!(f32, -1.0, 0.0, 1.0, 255);
        check!(f64, -1.0, 0.0, 1.0, 255);
    }

    // oracle: mutant probing a device default even when the requested layout opens.
    #[test]
    fn successful_capture_does_not_query_the_device_default() {
        let (state, _rx) = mono_packet_sink();
        let requested = stream_config(&pcm_format(1, 16_000, 16));
        let format = open_input_stream(
            &requested,
            &state,
            || panic!("unexpected native device query"),
            |_, format, _| Ok(format),
        )
        .unwrap();
        assert_eq!(format, cpal::SampleFormat::I16);
    }

    // oracle: mutant refusing a mono-only microphone or replacing the negotiated rate with its native clock.
    // The wire packet contains two 16 kHz mono samples, the means of successive pairs at 32 kHz.
    #[test]
    fn native_fallback_preserves_the_wire_format_when_stereo_is_unavailable() {
        let (state, rx) = mono_packet_sink();
        let requested = stream_config(&pcm_format(2, 48_000, 16));
        let native =
            cpal::SupportedStreamConfig::new(1, 32_000, cpal::SupportedBufferSize::Unknown, cpal::SampleFormat::U16);
        let format = open_input_stream(
            &requested,
            &state,
            || Some(native),
            |source, format, _| {
                if (source.channels, source.sample_rate) == (1, 32_000) {
                    Ok(format)
                } else {
                    Err("unsupported recording layout".to_owned())
                }
            },
        )
        .unwrap();
        assert_eq!(format, cpal::SampleFormat::U16);
        push_samples(&state, [0, 2, 10, 14].into_iter(), &CaptureStopSignal::new());
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 12, 0]);
        assert!(rx.try_recv().is_err());
    }

    // oracle: spec MS-RDPEAI §2.2.2.3 (Open) fixes the quantity of PCM data in each packet.
    // A partial packet survives across callbacks and stops being delivered once capture closes.
    #[test]
    fn partial_callbacks_form_whole_packets_without_replaying_after_stop() {
        let (state, rx) = mono_packet_sink();
        let stop = CaptureStopSignal::new();
        push_samples(&state, [0x1234].into_iter(), &stop);
        assert!(rx.try_recv().is_err());
        push_samples(&state, [-2, i16::MIN, i16::MAX, 3].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [0x34, 0x12, 0xfe, 0xff]);
        assert_eq!(rx.try_recv().unwrap(), [0, 0x80, 0xff, 0x7f]);
        stop.request_stop();
        push_samples(&state, [4].into_iter(), &stop);
        assert!(rx.try_recv().is_err());
    }

    // oracle: spec MS-RDPEAI §2.2.2.3. Open sets the packet size from the
    // recording format. initialFormat sets the encoded channel count and
    // rate. The same device stays active through a later FormatChange.
    #[test]
    fn capture_and_wire_formats_are_independent() {
        let source = stream_config(&pcm_format(2, 48_000, 16));
        let target = stream_config(&pcm_format(1, 16_000, 16));
        let (tx, rx) = mpsc::channel();
        let mut state = SinkState {
            sink: Box::new(move |bytes| tx.send(bytes).unwrap()),
            packet_size: 4,
            encoder: None,
            source: source.clone(),
            target: target.clone(),
            converter: None,
            pcm: Vec::new(),
        };
        state.set_layout(source, target).unwrap();
        let mut backend = RdpeaiCaptureBackend::new();
        *backend.sink_state.lock().unwrap() = Some(state);
        let stop = backend.stop_signal();
        // Every three stereo frames become one mono frame. Only two
        // complete output samples fit in the original four-byte packet.
        push_samples(&backend.sink_state, [100, 300].into_iter().cycle().take(15), &stop);
        assert_eq!(rx.try_recv().unwrap(), [200, 0, 200, 0]);
        assert!(rx.try_recv().is_err());
        assert!(backend.set_format(&pcm_format(2, 48_000, 16), 4));
        push_samples(&backend.sink_state, [1, 2].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 2, 0]);
    }

    // oracle: mutant clearing a partial packet or confirming an unusable
    // stereo layout before checking the fixed Open packet size.
    #[test]
    fn a_rejected_switch_preserves_the_pending_mono_samples() {
        let mut backend = RdpeaiCaptureBackend::new();
        let config = stream_config(&pcm_format(1, 16_000, 16));
        let (tx, rx) = mpsc::channel();
        *backend.sink_state.lock().unwrap() = Some(SinkState {
            sink: Box::new(move |bytes| tx.send(bytes).unwrap()),
            packet_size: 6,
            encoder: None,
            source: config.clone(),
            target: config,
            converter: None,
            pcm: Vec::new(),
        });
        let stop = backend.stop_signal();
        push_samples(&backend.sink_state, [1, 2].into_iter(), &stop);
        // Six bytes cannot hold a whole number of stereo frames.
        let mut confirmed = false;
        let changed = backend
            .set_format_ordered(&pcm_format(2, 48_000, 16), 6, &mut || {
                confirmed = true;
                Ok(())
            })
            .unwrap();
        assert!(!changed);
        assert!(!confirmed);
        push_samples(&backend.sink_state, [3].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 2, 0, 3, 0]);
    }

    // oracle: reference ITU-T G.711 A-law encodes signed PCM zero as 0xD5.
    #[test]
    fn capture_switches_between_six_channel_pcm_stereo_and_mono_alaw() {
        let source = stream_config(&pcm_format(6, 16_000, 16));
        let (tx, rx) = mpsc::channel();
        let mut backend = RdpeaiCaptureBackend::new();
        *backend.sink_state.lock().unwrap() = Some(SinkState {
            sink: Box::new(move |bytes| tx.send(bytes).unwrap()),
            packet_size: 12,
            encoder: None,
            source: source.clone(),
            target: source,
            converter: None,
            pcm: Vec::new(),
        });
        let stop = backend.stop_signal();
        let samples = [1, -1, 2, -2, 3, -3];
        push_samples(&backend.sink_state, samples.into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 255, 255, 2, 0, 254, 255, 3, 0, 253, 255]);
        assert!(backend.set_format(&pcm_format(2, 16_000, 16), 12));
        push_samples(&backend.sink_state, samples.into_iter().cycle().take(18), &stop);
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 255, 255].repeat(3));
        let alaw = ironrdp_rdpsnd::codec::alaw_format(1, 8_000);
        assert!(backend.set_format(&alaw, 12));
        push_samples(&backend.sink_state, samples.into_iter().cycle().take(72), &stop);
        assert_eq!(rx.try_recv().unwrap(), [0xD5; 6]);
        assert!(backend.set_format(&pcm_format(6, 16_000, 16), 12));
        push_samples(&backend.sink_state, [7; 6].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [7, 0].repeat(6));
    }

    // oracle: mutant replacing the Open packet size with the callback argument during a format change.
    #[test]
    fn both_format_change_callbacks_keep_the_open_packet_size() {
        let (state, rx) = mono_packet_sink();
        let mut backend = RdpeaiCaptureBackend::new();
        backend.sink_state = Arc::new(state);
        let stop = backend.stop_signal();

        // Open established four bytes per packet.
        // Pass contradictory sizes directly to the backend to expose which value controls packetization.
        assert!(backend.set_format(&pcm_format(2, 16_000, 16), 8));
        push_samples(&backend.sink_state, [1].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [1, 0, 1, 0]);

        let mut confirmations = 0;
        let changed = backend
            .set_format_ordered(&pcm_format(1, 16_000, 16), 2, &mut || {
                confirmations += 1;
                Ok(())
            })
            .unwrap();
        assert!(changed);
        assert_eq!(confirmations, 1);
        push_samples(&backend.sink_state, [2, 3].into_iter(), &stop);
        assert_eq!(rx.try_recv().unwrap(), [2, 0, 3, 0]);
        assert!(rx.try_recv().is_err());
    }

    // oracle: spec MS-RDPEAI §3.2.5.3.2 and §3.3.5.3.1.
    // The server decodes in the old format until the client confirms the change.
    // The first stereo packet must follow confirmation even if the mono input callback is already running.
    #[test]
    fn format_confirmation_precedes_concurrent_capture() {
        let format = pcm_format(2, 16_000, 16);
        let events = Arc::new(Mutex::new(Vec::new()));
        let packet_events = Arc::clone(&events);
        let mut backend = RdpeaiCaptureBackend::new();
        *backend.sink_state.lock().unwrap() = Some(SinkState {
            sink: Box::new(move |packet| {
                assert_eq!(packet, [0x34, 0x12, 0x34, 0x12]);
                packet_events.lock().unwrap().push("data");
            }),
            packet_size: 4,
            encoder: None,
            source: stream_config(&pcm_format(1, 16_000, 16)),
            target: stream_config(&pcm_format(1, 16_000, 16)),
            converter: None,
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
                push_samples(&sink_state, [0x1234].into_iter(), &stop_signal);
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
