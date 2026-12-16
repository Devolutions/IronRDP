//! Decoders backed by the Media Foundation decoder transforms installed on Windows.

use core::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::thread;

use ironrdp_rdpev::pdu::{Guid, TsAmMediaType};
use tracing::{debug, trace, warn};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, FORMAT_MFVideoFormat, IMFActivate, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_ALAC, MFAudioFormat_Dolby_AC3, MFAudioFormat_Dolby_DDPlus, MFAudioFormat_FLAC,
    MFAudioFormat_Float, MFAudioFormat_MP3, MFAudioFormat_Opus, MFAudioFormat_PCM, MFAudioFormat_Vorbis,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFInitMediaTypeFromAMMediaType,
    MFInitMediaTypeFromMFVideoFormat, MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFT_CATEGORY_AUDIO_DECODER, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVIDEOFORMAT, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_I420, MFVideoFormat_IYUV, MFVideoFormat_MP4V, MFVideoFormat_MPEG2, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MFVideoFormat_VP80, MFVideoFormat_VP90, MFVideoFormat_WVC1, MFVideoFormat_YUY2,
    MFVideoFormat_YV12,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::core::GUID;

use crate::engine::{
    AudioCodec, AudioFormat, Decoded, Decoder, DecoderBackend, Packet, PcmBlock, TrackFormat, TrackKind, VideoCodec,
    VideoFormat,
};
use crate::picture::{Picture, PixelLayout, RawPicture};
use ironrdp_rdpev::h264::{AvcConfig, parse_avcc, parse_hvcc, parse_mpeg2_video_info, to_annex_b};

/// `FORMAT_MPEG2Video`, the DirectShow format block of `avc1` streams.
const FORMAT_MPEG2_VIDEO: GUID = GUID::from_u128(0xe06d80e3_db46_11cf_b4d1_00805f6cbbea);
/// `MEDIASUBTYPE_AVC1`: H.264 with length-prefixed NAL units.
const SUBTYPE_AVC1: GUID = GUID::from_u128(0x31435641_0000_0010_8000_00aa00389b71);
/// `MEDIASUBTYPE_avc1`, the lowercase variant some sources use.
const SUBTYPE_AVC1_LOWER: GUID = GUID::from_u128(0x31637661_0000_0010_8000_00aa00389b71);
/// Size of `MFVIDEOFORMAT`, with the padding its 8-byte members need.
const MFVIDEOFORMAT_SIZE: usize = 4 /* dwSize */
    + 4 /* padding */
    + MFVIDEOINFO_SIZE /* videoInfo */
    + 16 /* guidFormat */
    + 8 /* compressedInfo.AvgBitrate */
    + 8 /* compressedInfo.AvgBitErrorRate */
    + 4 /* compressedInfo.MaxKeyFrameSpacing */
    + 4 /* padding */
    + 4 /* surfaceInfo.Format */
    + 4 /* surfaceInfo.PaletteEntries */
    + 4 /* surfaceInfo.Palette[1] */
    + 4 /* padding */;
/// Size of `MFVideoInfo`.
const MFVIDEOINFO_SIZE: usize = 4 /* dwWidth */
    + 4 /* dwHeight */
    + 8 /* PixelAspectRatio */
    + 4 /* SourceChromaSubsampling */
    + 4 /* InterlaceMode */
    + 4 /* TransferFunction */
    + 4 /* ColorPrimaries */
    + 4 /* TransferMatrix */
    + 4 /* SourceLighting */
    + 8 /* FramesPerSecond */
    + 4 /* NominalRange */
    + 16 /* GeometricAperture */
    + 16 /* MinimumDisplayAperture */
    + 16 /* PanScanAperture */
    + 4 /* padding */
    + 8 /* VideoFlags */;
// The format block is read in place as the structure, so the layout above must be the one the bindings use.
const _: () = assert!(MFVIDEOFORMAT_SIZE == size_of::<MFVIDEOFORMAT>());
/// Offset of `bmiHeader` in `VIDEOINFOHEADER2`.
const VIDEOINFOHEADER2_BMI_OFFSET: usize = 16 /* rcSource */
    + 16 /* rcTarget */
    + 4 /* dwBitRate */
    + 4 /* dwBitErrorRate */
    + 8 /* AvgTimePerFrame */
    + 4 /* dwInterlaceFlags */
    + 4 /* dwCopyProtectFlags */
    + 4 /* dwPictAspectRatioX */
    + 4 /* dwPictAspectRatioY */
    + 4 /* dwControlFlags */
    + 4 /* dwReserved2 */;
/// Most calls in a row for output that bring none, after which the decoder is asked again with the next sample.
///
/// A transform that keeps answering without output, or keeps changing its output format, would otherwise hold its
/// worker thread in a busy loop.
const MAX_CALLS_WITHOUT_OUTPUT: u32 = 16;

/// Output buffer size used when a decoder does not state one.
const DEFAULT_OUTPUT_SIZE: u32 = 1 << 20;

/// The most format checks remembered; the oldest is forgotten first.
const MAX_CHECKED_FORMATS: usize = 16;

/// The largest format block or codec configuration remembered, in bytes; a format with a larger one is checked again
/// each time.
const MAX_CHECKED_FORMAT_SIZE: usize = 4096;

/// Decodes with the Media Foundation decoder transforms.
#[derive(Debug, Default)]
pub struct MediaFoundationBackend {
    /// Results of earlier format checks, oldest first.
    ///
    /// The server picks the formats, so the cache is bounded both in entries and in the size of each.
    checked: Mutex<VecDeque<(TrackFormat, bool)>>,
}

impl MediaFoundationBackend {
    /// Returns a backend when Media Foundation starts on this computer.
    pub fn new() -> Option<Self> {
        on_media_foundation_thread(|| true)
            .filter(|started| *started)
            .map(|_| Self::default())
    }
}

impl DecoderBackend for MediaFoundationBackend {
    fn supports(&self, format: &TrackFormat) -> bool {
        self.supports_all(core::slice::from_ref(format))
            .first()
            .copied()
            .unwrap_or(false)
    }

    /// Checks the formats not checked before on one thread, which starts Media Foundation once for all of them.
    fn supports_all(&self, formats: &[TrackFormat]) -> Vec<bool> {
        let mut checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        let known = formats
            .iter()
            .map(|format| {
                checked
                    .iter()
                    .find(|(known, _)| known == format)
                    .map(|(_, supported)| *supported)
            })
            .collect::<Vec<_>>();
        let probes = formats
            .iter()
            .zip(&known)
            .filter(|(_, known)| known.is_none())
            .map(|(format, _)| format.clone())
            .collect::<Vec<_>>();
        if probes.is_empty() {
            return known.into_iter().map(|known| known.unwrap_or(false)).collect();
        }
        let results = on_media_foundation_thread(move || {
            probes
                .into_iter()
                .map(|probe| {
                    let supported = MfDecoder::open(&probe).is_some();
                    (probe, supported)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        let mut results = results.into_iter();
        known
            .into_iter()
            .map(|known| {
                if let Some(supported) = known {
                    return supported;
                }
                let Some((format, supported)) = results.next() else {
                    return false;
                };
                debug!(?format, supported, "Checked a Media Foundation decoder");
                // UNTESTED: the cache bounds; no test observes how often a format is checked.
                let config_len = match &format {
                    TrackFormat::DirectShow(media_type) => media_type.format.len(),
                    TrackFormat::Video(VideoFormat { extra_data, .. })
                    | TrackFormat::Audio(AudioFormat { extra_data, .. }) => extra_data.len(),
                };
                if config_len <= MAX_CHECKED_FORMAT_SIZE {
                    if checked.len() == MAX_CHECKED_FORMATS {
                        checked.pop_front();
                    }
                    checked.push_back((format, supported));
                }
                supported
            })
            .collect()
    }

    fn create(&self, format: &TrackFormat) -> Option<Box<dyn Decoder>> {
        if !MediaFoundationThread::ensure() {
            return None;
        }
        MfDecoder::open(format).map(|decoder| -> Box<dyn Decoder> { Box::new(decoder) })
    }
}

/// Runs `f` on a new thread with Media Foundation started, or returns `None` when it cannot start.
fn on_media_foundation_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    thread::Builder::new()
        .name("media-probe".to_owned())
        .spawn(move || MediaFoundationThread::ensure().then(f))
        .ok()?
        .join()
        .ok()
        .flatten()
}

thread_local! {
    static MEDIA_FOUNDATION: RefCell<Option<MediaFoundationThread>> = const { RefCell::new(None) };
}

/// COM in the multithreaded apartment and Media Foundation, started for the life of the thread.
struct MediaFoundationThread;

impl MediaFoundationThread {
    /// Starts Media Foundation on this thread unless it already runs, and returns whether it runs.
    fn ensure() -> bool {
        MEDIA_FOUNDATION.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                match Self::start() {
                    Ok(started) => *slot = Some(started),
                    Err(error) => {
                        warn!(%error, "Failed to start Media Foundation");
                        return false;
                    }
                }
            }
            true
        })
    }

    fn start() -> windows::core::Result<Self> {
        // SAFETY: balanced by `CoUninitialize` in `Drop` or below.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        // SAFETY: COM is initialized on this thread.
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            // SAFETY: balances the successful `CoInitializeEx` above.
            unsafe { CoUninitialize() };
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundationThread {
    fn drop(&mut self) {
        // SAFETY: balances the successful `MFStartup` in `start`.
        let _ = unsafe { MFShutdown() };
        // SAFETY: balances the successful `CoInitializeEx` in `start`.
        unsafe { CoUninitialize() };
    }
}

/// Layout of the decoder's output.
#[derive(Debug, Clone, Copy)]
enum Output {
    Video {
        layout: PixelLayout,
        width: u32,
        height: u32,
        stride: usize,
        bottom_up: bool,
        /// Displayed size, when the decoder pads the picture.
        display: Option<(u32, u32)>,
    },
    Audio {
        sample_rate: u32,
        channels: u16,
        float: bool,
    },
}

/// A Media Foundation decoder transform for one track.
///
/// Lives on its worker thread only.
struct MfDecoder {
    transform: IMFTransform,
    kind: TrackKind,
    output: Output,
    /// Length-prefixed H.264: the configuration to convert samples to Annex B.
    avc: Option<AvcConfig>,
    /// Whether the parameter sets still have to be sent before the next key frame.
    send_parameter_sets: bool,
    scratch: Vec<u8>,
}

/// An input media type, with the configuration for length-prefixed H.264.
struct InputType {
    media_type: IMFMediaType,
    kind: TrackKind,
    major: GUID,
    subtype: GUID,
    avc: Option<AvcConfig>,
}

// SAFETY: the transform is created in the multithreaded apartment, whose objects any thread of the apartment may
// call; the engine never uses a decoder from two threads at once.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    fn open(format: &TrackFormat) -> Option<Self> {
        let input = match input_type(format) {
            Ok(Some(input)) => input,
            Ok(None) => return None,
            Err(error) => {
                debug!(%error, "Failed to describe a track to Media Foundation");
                return None;
            }
        };
        let category = match input.kind {
            TrackKind::Audio => MFT_CATEGORY_AUDIO_DECODER,
            TrackKind::Video => MFT_CATEGORY_VIDEO_DECODER,
        };
        for activate in enumerate_decoders(category, input.major, input.subtype) {
            // SAFETY: valid activation object.
            let Ok(transform) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else {
                continue;
            };
            // SAFETY: valid transform and media type.
            if unsafe { transform.SetInputType(0, &input.media_type, 0) }.is_err() {
                continue;
            }
            let Ok(output) = select_output(&transform, input.kind) else {
                continue;
            };
            // SAFETY: valid, configured transform.
            if unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }.is_err() {
                continue;
            }
            // SAFETY: as above.
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) };
            debug!(?output, "Opened a Media Foundation decoder");
            return Some(Self {
                transform,
                kind: input.kind,
                output,
                send_parameter_sets: input.avc.is_some(),
                avc: input.avc,
                scratch: Vec::new(),
            });
        }
        None
    }

    fn input_sample(&mut self, packet: &Packet) -> windows::core::Result<Option<IMFSample>> {
        let data: &[u8] = match &self.avc {
            Some(avc) => {
                self.scratch.clear();
                if self.send_parameter_sets || packet.key_frame {
                    self.scratch.extend_from_slice(&avc.parameter_sets);
                    self.send_parameter_sets = false;
                }
                if !to_annex_b(&packet.data, avc.nal_length_size, &mut self.scratch) {
                    warn!("Dropping a malformed length-prefixed H.264 sample");
                    return Ok(None);
                }
                &self.scratch
            }
            None => &packet.data,
        };
        let length = u32::try_from(data.len()).map_err(|_| windows::core::Error::empty())?;
        // SAFETY: creates a buffer of the sample's size.
        let buffer = unsafe { MFCreateMemoryBuffer(length.max(1)) }?;
        let mut pointer = core::ptr::null_mut();
        // SAFETY: valid buffer; the out pointer is a valid local.
        unsafe { buffer.Lock(&mut pointer, None, None) }?;
        if !pointer.is_null() {
            // SAFETY: the locked buffer holds at least `length` writable bytes until `Unlock`.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len()) };
        }
        // SAFETY: balances the successful `Lock`.
        unsafe { buffer.Unlock() }?;
        // SAFETY: the buffer now holds `length` bytes.
        unsafe { buffer.SetCurrentLength(length) }?;
        // SAFETY: creates an empty sample.
        let sample = unsafe { MFCreateSample() }?;
        // SAFETY: valid sample and buffer.
        unsafe { sample.AddBuffer(&buffer) }?;
        if let Some(time) = packet.time {
            // SAFETY: valid sample.
            unsafe { sample.SetSampleTime(time) }?;
        }
        if let Some(duration) = packet.duration {
            // SAFETY: valid sample.
            unsafe { sample.SetSampleDuration(duration) }?;
        }
        Ok(Some(sample))
    }

    /// Collects the output the transform has ready.
    ///
    /// UNTESTED: the bound on calls without output; the decoders a test can reach always answer with output or with
    /// `MF_E_TRANSFORM_NEED_MORE_INPUT`.
    fn drain_output(&mut self, out: &mut Vec<Decoded>) {
        let mut calls_without_output = 0;
        loop {
            if calls_without_output == MAX_CALLS_WITHOUT_OUTPUT {
                warn!("The decoder keeps answering without output");
                return;
            }
            // SAFETY: valid transform.
            let Ok(info) = (unsafe { self.transform.GetOutputStreamInfo(0) }) else {
                return;
            };
            let provides_samples =
                info.dwFlags & u32::from_ne_bytes(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0.to_ne_bytes()) != 0;
            let output_sample = if provides_samples {
                None
            } else {
                let size = if info.cbSize == 0 {
                    DEFAULT_OUTPUT_SIZE
                } else {
                    info.cbSize
                };
                match output_sample(size) {
                    Ok(sample) => Some(sample),
                    Err(error) => {
                        warn!(%error, "Failed to allocate a decoder output buffer");
                        return;
                    }
                }
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: core::mem::ManuallyDrop::new(output_sample),
                dwStatus: 0,
                pEvents: core::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: valid transform; the array holds one initialized buffer description.
            let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let [buffer] = buffers;
            let sample = core::mem::ManuallyDrop::into_inner(buffer.pSample);
            drop(core::mem::ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return,
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    match select_output(&self.transform, self.kind) {
                        Ok(output) => {
                            debug!(?output, "Decoder output format changed");
                            self.output = output;
                            calls_without_output += 1;
                            continue;
                        }
                        Err(error) => {
                            warn!(%error, "Failed to follow a decoder output format change");
                            return;
                        }
                    }
                }
                Err(error) => {
                    warn!(%error, "The decoder failed");
                    return;
                }
            }
            let Some(sample) = sample else {
                calls_without_output += 1;
                continue;
            };
            calls_without_output = 0;
            if let Some(decoded) = self.convert(&sample) {
                out.push(decoded);
            }
        }
    }

    fn convert(&self, sample: &IMFSample) -> Option<Decoded> {
        // SAFETY: valid sample.
        let time = unsafe { sample.GetSampleTime() }.ok();
        let bytes = match sample_bytes(sample) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(%error, "Failed to read a decoded sample");
                return None;
            }
        };
        match self.output {
            Output::Video {
                layout,
                width,
                height,
                stride,
                bottom_up,
                display,
            } => {
                let (Ok(columns), Ok(rows)) = (usize::try_from(width), usize::try_from(height)) else {
                    return None;
                };
                let mut rgba = RawPicture {
                    layout,
                    width: columns,
                    height: rows,
                    stride,
                    data: &bytes,
                }
                .to_rgba()?;
                if bottom_up {
                    let row_size = columns * 4;
                    rgba = rgba.chunks_exact(row_size).rev().flatten().copied().collect();
                }
                let (shown_width, shown_height) = display.unwrap_or((width, height));
                if (shown_width, shown_height) != (width, height) {
                    let shown_columns = usize::try_from(shown_width).ok()?;
                    let shown_rows = usize::try_from(shown_height).ok()?;
                    rgba = rgba
                        .chunks_exact(columns * 4)
                        .take(shown_rows)
                        .flat_map(|row| &row[..shown_columns * 4])
                        .copied()
                        .collect();
                }
                Some(Decoded::Picture(Picture {
                    time: time.unwrap_or(0),
                    width: shown_width,
                    height: shown_height,
                    rgba,
                }))
            }
            Output::Audio {
                sample_rate,
                channels,
                float,
            } => {
                let samples = if float {
                    bytes
                        .chunks_exact(4)
                        .map(|chunk| {
                            let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            #[expect(clippy::as_conversions, reason = "the value is clamped, and float casts saturate")]
                            #[expect(clippy::cast_possible_truncation, reason = "the scaled value fits an i16")]
                            let sample = (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                            sample
                        })
                        .collect()
                } else {
                    bytes
                        .chunks_exact(2)
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                        .collect()
                };
                Some(Decoded::Audio(PcmBlock {
                    time,
                    sample_rate,
                    channels,
                    samples,
                }))
            }
        }
    }
}

impl Decoder for MfDecoder {
    fn decode(&mut self, packet: &Packet, out: &mut Vec<Decoded>) {
        let sample = match self.input_sample(packet) {
            Ok(Some(sample)) => sample,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "Failed to prepare a sample for the decoder");
                return;
            }
        };
        // SAFETY: valid transform and sample.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                self.drain_output(out);
                // SAFETY: as above.
                if let Err(error) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                    warn!(%error, "The decoder rejected a sample");
                }
            }
            Err(error) => {
                trace!(%error, "The decoder rejected a sample");
                return;
            }
        }
        self.drain_output(out);
    }

    fn flush(&mut self) {
        // SAFETY: valid transform.
        if let Err(error) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) } {
            warn!(%error, "Failed to flush the decoder");
        }
        self.send_parameter_sets = self.avc.is_some();
    }

    fn drain(&mut self, out: &mut Vec<Decoded>) {
        // SAFETY: valid transform.
        if unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.is_ok() {
            self.drain_output(out);
        }
    }
}

/// Describes a track to Media Foundation, or returns `None` for a format it has no subtype for.
fn input_type(format: &TrackFormat) -> windows::core::Result<Option<InputType>> {
    let Some(kind) = format.kind() else {
        return Ok(None);
    };
    // SAFETY: creates an empty media type.
    let media_type = unsafe { MFCreateMediaType() }?;
    let mut avc = None;
    match format {
        TrackFormat::DirectShow(am) => {
            let subtype = guid(am.sub_type);
            let format_type = guid(am.format_type);
            if (subtype == SUBTYPE_AVC1 || subtype == SUBTYPE_AVC1_LOWER) && format_type == FORMAT_MPEG2_VIDEO {
                // The H.264 decoder takes Annex B only.
                let Some(config) = parse_mpeg2_video_info(&am.format) else {
                    return Ok(None);
                };
                set_video(&media_type, MFVideoFormat_H264, bitmap_size(&am.format))?;
                avc = Some(config);
            } else if format_type == FORMAT_MFVideoFormat {
                if am.format.len() < MFVIDEOFORMAT_SIZE {
                    return Ok(None);
                }
                let mut aligned = aligned_copy(&am.format);
                let size = u32::try_from(am.format.len()).map_err(|_| windows::core::Error::empty())?;
                // SAFETY: `aligned` holds `size` bytes of an MFVIDEOFORMAT, at least the structure's size, aligned
                // for it.
                unsafe {
                    MFInitMediaTypeFromMFVideoFormat(&media_type, aligned.as_mut_ptr().cast::<MFVIDEOFORMAT>(), size)
                }?;
            } else {
                init_from_am_media_type(&media_type, am)?;
            }
        }
        // UNTESTED: the media types built from browser formats; no test runs Media Foundation, so check them against
        // the decoder transforms' documented input types when changing them.
        TrackFormat::Video(video) => {
            let subtype = match video.codec {
                VideoCodec::H264 => MFVideoFormat_H264,
                VideoCodec::Hevc => MFVideoFormat_HEVC,
                VideoCodec::Vp8 => MFVideoFormat_VP80,
                VideoCodec::Vp9 => MFVideoFormat_VP90,
                VideoCodec::Av1 => MFVideoFormat_AV1,
                VideoCodec::Mpeg2 => MFVideoFormat_MPEG2,
                VideoCodec::Mpeg4 => MFVideoFormat_MP4V,
                VideoCodec::Vc1 => MFVideoFormat_WVC1,
            };
            set_video(&media_type, subtype, Some((video.width, video.height)))?;
            // The H.264 and H.265 decoders take Annex B only, with the parameter sets in band.
            let length_prefixed = match video.codec {
                _ if video.extra_data.is_empty() => None,
                VideoCodec::H264 => Some(parse_avcc(&video.extra_data)),
                VideoCodec::Hevc => Some(parse_hvcc(&video.extra_data)),
                _ => None,
            };
            if let Some(config) = length_prefixed {
                let Some(config) = config else {
                    return Ok(None);
                };
                avc = Some(config);
            } else if !video.extra_data.is_empty() {
                // SAFETY: valid media type and static key.
                unsafe { media_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &video.extra_data) }?;
            }
        }
        TrackFormat::Audio(audio) => {
            let subtype = match audio.codec {
                AudioCodec::Aac => MFAudioFormat_AAC,
                AudioCodec::Mp3 => MFAudioFormat_MP3,
                AudioCodec::Opus => MFAudioFormat_Opus,
                AudioCodec::Flac => MFAudioFormat_FLAC,
                AudioCodec::Vorbis => MFAudioFormat_Vorbis,
                AudioCodec::Ac3 => MFAudioFormat_Dolby_AC3,
                AudioCodec::Eac3 => MFAudioFormat_Dolby_DDPlus,
                AudioCodec::Alac => MFAudioFormat_ALAC,
                // The engine plays PCM itself.
                AudioCodec::PcmS16 => return Ok(None),
            };
            set_guid(&media_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            set_guid(&media_type, &MF_MT_SUBTYPE, &subtype)?;
            set_u32(&media_type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, audio.sample_rate)?;
            set_u32(&media_type, &MF_MT_AUDIO_NUM_CHANNELS, u32::from(audio.channels))?;
            if audio.codec == AudioCodec::Aac {
                // The AAC decoder takes the `HEAACWAVEINFO` fields that follow `WAVEFORMATEX`, then the
                // `AudioSpecificConfig`.
                let mut user_data = Vec::with_capacity(12 + audio.extra_data.len());
                user_data.extend_from_slice(&0u16.to_le_bytes()); // wPayloadType: raw AAC
                user_data.extend_from_slice(&0xFEu16.to_le_bytes()); // wAudioProfileLevelIndication: unknown
                user_data.extend_from_slice(&0u16.to_le_bytes()); // wStructType
                user_data.extend_from_slice(&0u16.to_le_bytes()); // wReserved1
                user_data.extend_from_slice(&0u32.to_le_bytes()); // dwReserved2
                user_data.extend_from_slice(&audio.extra_data);
                set_u32(&media_type, &MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                // SAFETY: valid media type and static key.
                unsafe { media_type.SetBlob(&MF_MT_USER_DATA, &user_data) }?;
            } else if !audio.extra_data.is_empty() {
                // SAFETY: valid media type and static key.
                unsafe { media_type.SetBlob(&MF_MT_USER_DATA, &audio.extra_data) }?;
            }
        }
    }
    // SAFETY: valid media type and static keys.
    let major = unsafe { media_type.GetGUID(&MF_MT_MAJOR_TYPE) }?;
    // SAFETY: as above.
    let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }?;
    Ok(Some(InputType {
        media_type,
        kind,
        major,
        subtype,
        avc,
    }))
}

fn set_video(media_type: &IMFMediaType, subtype: GUID, size: Option<(u32, u32)>) -> windows::core::Result<()> {
    set_guid(media_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    set_guid(media_type, &MF_MT_SUBTYPE, &subtype)?;
    if let Some((width, height)) = size.filter(|(width, height)| *width != 0 && *height != 0) {
        // SAFETY: valid media type and static key.
        unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(width) << 32) | u64::from(height)) }?;
    }
    Ok(())
}

fn set_guid(media_type: &IMFMediaType, key: &GUID, value: &GUID) -> windows::core::Result<()> {
    // SAFETY: valid media type, key and value.
    unsafe { media_type.SetGUID(key, value) }
}

fn set_u32(media_type: &IMFMediaType, key: &GUID, value: u32) -> windows::core::Result<()> {
    // SAFETY: valid media type and key.
    unsafe { media_type.SetUINT32(key, value) }
}

/// Reads the picture size from the `BITMAPINFOHEADER` of a `VIDEOINFOHEADER2` format block.
fn bitmap_size(format: &[u8]) -> Option<(u32, u32)> {
    let read =
        |offset: usize| -> Option<i32> { Some(i32::from_le_bytes(format.get(offset..offset + 4)?.try_into().ok()?)) };
    let width = read(VIDEOINFOHEADER2_BMI_OFFSET + 4 /* biSize */)?;
    let height = read(VIDEOINFOHEADER2_BMI_OFFSET + 4 /* biSize */ + 4 /* biWidth */)?;
    Some((width.unsigned_abs(), height.unsigned_abs()))
}

fn init_from_am_media_type(media_type: &IMFMediaType, am: &TsAmMediaType) -> windows::core::Result<()> {
    let mut format = aligned_copy(&am.format);
    let am_type = AM_MEDIA_TYPE {
        majortype: guid(am.major_type),
        subtype: guid(am.sub_type),
        bFixedSizeSamples: (am.fixed_size_samples != 0).into(),
        bTemporalCompression: (am.temporal_compression != 0).into(),
        lSampleSize: am.sample_size,
        formattype: guid(am.format_type),
        pUnk: core::mem::ManuallyDrop::new(None),
        cbFormat: u32::try_from(am.format.len()).map_err(|_| windows::core::Error::empty())?,
        pbFormat: format.as_mut_ptr().cast::<u8>(),
    };
    // SAFETY: `am_type` points to `cbFormat` bytes of format block, aligned for the structures it may hold, that
    // outlive the call.
    unsafe { MFInitMediaTypeFromAMMediaType(media_type, &am_type) }
}

/// Copies `bytes` into 8-byte aligned storage, for format blocks read as structures.
fn aligned_copy(bytes: &[u8]) -> Vec<u64> {
    let mut words = vec![0u64; bytes.len().div_ceil(8).max(1)];
    for (word, chunk) in words.iter_mut().zip(bytes.chunks(8)) {
        let mut padded = [0u8; 8];
        padded[..chunk.len()].copy_from_slice(chunk);
        *word = u64::from_ne_bytes(padded);
    }
    words
}

/// Converts a GUID from its [MS-DTYP] wire layout.
///
/// [MS-DTYP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-dtyp/
fn guid(value: Guid) -> GUID {
    let b = value.0;
    GUID::from_values(
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    )
}

/// Lists the decoder transforms that take `major`/`subtype`, best first.
fn enumerate_decoders(category: GUID, major: GUID, subtype: GUID) -> Vec<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: subtype,
    };
    let mut activates: *mut Option<IMFActivate> = core::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid type information and out pointers.
    let result = unsafe {
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut activates,
            &mut count,
        )
    };
    if result.is_err() || activates.is_null() {
        return Vec::new();
    }
    let count = usize::try_from(count).unwrap_or(0);
    let list = (0..count)
        .filter_map(|index| {
            // SAFETY: `MFTEnumEx` returned an array of `count` activation objects.
            let slot = unsafe { activates.add(index) };
            // SAFETY: `slot` is a valid element of that array; its reference is moved out here.
            unsafe { slot.replace(None) }
        })
        .collect();
    // SAFETY: frees the array `MFTEnumEx` allocated, now emptied.
    unsafe { CoTaskMemFree(Some(activates.cast_const().cast())) };
    list
}

/// Selects the output type the engine converts best, and returns its layout.
fn select_output(transform: &IMFTransform, kind: TrackKind) -> windows::core::Result<Output> {
    let mut best: Option<(usize, IMFMediaType)> = None;
    for index in 0u32.. {
        // SAFETY: valid transform; enumeration ends with an error.
        let Ok(candidate) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
            break;
        };
        // SAFETY: valid media type and static key.
        let Ok(subtype) = (unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }) else {
            continue;
        };
        let rank = match kind {
            TrackKind::Video => [
                MFVideoFormat_NV12,
                MFVideoFormat_YV12,
                MFVideoFormat_I420,
                MFVideoFormat_IYUV,
                MFVideoFormat_YUY2,
                MFVideoFormat_RGB32,
            ]
            .iter()
            .position(|known| *known == subtype),
            TrackKind::Audio => {
                // SAFETY: valid media type and static key.
                let bits = unsafe { candidate.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) }.unwrap_or(0);
                match (subtype, bits) {
                    (pcm, 16) if pcm == MFAudioFormat_PCM => Some(0),
                    (float, 32) if float == MFAudioFormat_Float => Some(1),
                    _ => None,
                }
            }
        };
        if let Some(rank) = rank {
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((rank, candidate));
            }
        }
    }
    let Some((_, chosen)) = best else {
        return Err(windows::core::Error::empty());
    };
    // SAFETY: valid transform and media type.
    unsafe { transform.SetOutputType(0, &chosen, 0) }?;
    describe_output(&chosen, kind)
}

fn describe_output(media_type: &IMFMediaType, kind: TrackKind) -> windows::core::Result<Output> {
    // SAFETY: valid media type and static key.
    let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }?;
    match kind {
        TrackKind::Video => {
            // SAFETY: as above.
            let frame_size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }?;
            let width = u32::try_from(frame_size >> 32).map_err(|_| windows::core::Error::empty())?;
            let height = u32::try_from(frame_size & 0xFFFF_FFFF).map_err(|_| windows::core::Error::empty())?;
            let layout = match subtype {
                nv12 if nv12 == MFVideoFormat_NV12 => PixelLayout::Nv12,
                yv12 if yv12 == MFVideoFormat_YV12 => PixelLayout::Yv12,
                i420 if i420 == MFVideoFormat_I420 || i420 == MFVideoFormat_IYUV => PixelLayout::I420,
                yuy2 if yuy2 == MFVideoFormat_YUY2 => PixelLayout::Yuy2,
                _ => PixelLayout::Bgrx,
            };
            let packed_row = match layout {
                PixelLayout::Yuy2 => width.next_multiple_of(2) * 2,
                PixelLayout::Bgrx => width * 4,
                _ => width,
            };
            // SAFETY: as above. The stride is a signed value stored in the attribute's bits.
            let raw_stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .ok()
                .map(|stride| i32::from_ne_bytes(stride.to_ne_bytes()));
            let (stride, bottom_up) = match raw_stride {
                Some(stride) if stride != 0 => (stride.unsigned_abs(), stride < 0),
                _ => (packed_row, false),
            };
            let display = {
                let mut area = [0u8; 16];
                // SAFETY: as above; the blob is an MFVideoArea of 16 bytes.
                unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) }
                    .ok()
                    .and_then(|()| {
                        let shown_width = u32::from_le_bytes([area[8], area[9], area[10], area[11]]);
                        let shown_height = u32::from_le_bytes([area[12], area[13], area[14], area[15]]);
                        (0 < shown_width && shown_width <= width && 0 < shown_height && shown_height <= height)
                            .then_some((shown_width, shown_height))
                    })
            };
            Ok(Output::Video {
                layout,
                width,
                height,
                stride: usize::try_from(stride).map_err(|_| windows::core::Error::empty())?,
                bottom_up,
                display,
            })
        }
        TrackKind::Audio => {
            // SAFETY: as above.
            let sample_rate = unsafe { media_type.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }?;
            // SAFETY: as above.
            let channels = unsafe { media_type.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }?;
            Ok(Output::Audio {
                sample_rate,
                channels: u16::try_from(channels).map_err(|_| windows::core::Error::empty())?,
                float: subtype == MFAudioFormat_Float,
            })
        }
    }
}

fn output_sample(size: u32) -> windows::core::Result<IMFSample> {
    // SAFETY: creates an empty sample.
    let sample = unsafe { MFCreateSample() }?;
    // SAFETY: creates a buffer of the size the transform asks for.
    let buffer = unsafe { MFCreateMemoryBuffer(size.max(1)) }?;
    // SAFETY: valid sample and buffer.
    unsafe { sample.AddBuffer(&buffer) }?;
    Ok(sample)
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    // SAFETY: valid sample.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
    let mut pointer = core::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: valid buffer; out pointers are valid locals.
    unsafe { buffer.Lock(&mut pointer, None, Some(&mut length)) }?;
    let data = usize::try_from(length)
        .ok()
        .filter(|_| !pointer.is_null())
        .map(|length| {
            // SAFETY: the locked buffer holds `length` readable bytes until `Unlock`.
            unsafe { core::slice::from_raw_parts(pointer, length) }.to_vec()
        });
    // SAFETY: balances the successful `Lock`.
    unsafe { buffer.Unlock() }?;
    data.ok_or_else(windows::core::Error::empty)
}
