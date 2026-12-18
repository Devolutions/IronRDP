//! Hardware-accelerated H.264 Annex B encoder backed by Apple VideoToolbox.
//!
//! Produces single-frame ITU-T H.264 Annex B bitstreams with in-band SPS/PPS on IDR frames
//! for [MS-RDPEGFX] 2.2.4.4 (`RFX_AVC420_BITMAP_STREAM`), accepting GPU-backed `CVPixelBuffer`s
//! directly without CPU pixel copies.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use core::ffi::{c_int, c_void};
use core::ptr::NonNull;
use std::sync::Mutex;

use anyhow::{Context as _, bail, ensure};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFTypeDictionaryKeyCallBacks,
    kCFTypeDictionaryValueCallBacks,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid,
};
use objc2_core_video::{
    CVPixelBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use tracing::debug;

const CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
const ANNEX_B_START_CODE: [u8; 4] = [0, 0, 0, 1];
const MAX_KEYFRAME_INTERVAL: i32 = 300;
const MIN_BITRATE_BPS: i32 = 2_000_000;
const MAX_BITRATE_BPS: i32 = 25_000_000;
/// Quantization parameter reported in `RDPGFX_AVC420_QUANT_QUALITY` metadata (MS-RDPEGFX 2.2.4.4.2).
pub(crate) const AVC420_QP: u8 = 22;

/// Minimum 16-pixel aligned dimensions Apple Silicon VideoToolbox encodes without padding the SPS.
///
/// Below 192x96, hardware VideoToolbox pads the coded H.264 macroblock grid up to 192x96 and emits
/// SPS cropping, which exceeds the EGFX surface size and causes `mstsc.exe` to reject the PDU with
/// `GfxEventDecodingW2S1PduFailed`.
pub(crate) const MIN_ENCODED_WIDTH: u32 = 192;
pub(crate) const MIN_ENCODED_HEIGHT: u32 = 96;

type OsStatus = i32;
type VtCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: *const CMSampleBuffer,
);

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: &'static CFString;
    static kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder: &'static CFString;
    static kVTCompressionPropertyKey_RealTime: &'static CFString;
    static kVTCompressionPropertyKey_ProfileLevel: &'static CFString;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: &'static CFString;
    static kVTCompressionPropertyKey_AllowFrameReordering: &'static CFString;
    static kVTCompressionPropertyKey_AverageBitRate: &'static CFString;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: &'static CFString;
    static kVTCompressionPropertyKey_ColorPrimaries: &'static CFString;
    static kVTCompressionPropertyKey_TransferFunction: &'static CFString;
    static kVTCompressionPropertyKey_YCbCrMatrix: &'static CFString;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: &'static CFString;

    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: *const CFDictionary,
        source_image_buffer_attributes: *const CFDictionary,
        compressed_data_allocator: *const c_void,
        output_callback: Option<VtCompressionOutputCallback>,
        output_callback_refcon: *mut c_void,
        compression_session_out: *mut *mut c_void,
    ) -> OsStatus;

    fn VTSessionSetProperty(session: *mut c_void, property_key: &CFString, property_value: &CFType) -> OsStatus;

    fn VTSessionCopyProperty(
        session: *mut c_void,
        property_key: &CFString,
        allocator: *const c_void,
        property_value_out: *mut *const CFType,
    ) -> OsStatus;

    fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> OsStatus;

    fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image_buffer: &CVPixelBuffer,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: *const CFDictionary,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OsStatus;

    fn VTCompressionSessionCompleteFrames(session: *mut c_void, complete_until_pts: CMTime) -> OsStatus;

    fn VTCompressionSessionInvalidate(session: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

type OutputSlot = Mutex<Option<anyhow::Result<EncodedFrame>>>;

/// A single H.264 access unit formatted as an Annex B byte stream.
pub(crate) struct EncodedFrame {
    pub(crate) annex_b: Vec<u8>,
    pub(crate) is_key_frame: bool,
}

/// Stateful per-surface H.264 encoder backed by `VTCompressionSession`.
///
/// INVARIANT: `width` and `height` are positive multiples of 16, matching MS-RDPEGFX 2.2.4.4.
pub(crate) struct VideoEncoder {
    session: NonNull<c_void>,
    width: u32,
    height: u32,
    frame_index: i64,
    need_key_frame: bool,
    /// Stable heap allocation whose address is passed to VideoToolbox as `outputCallbackRefCon`.
    /// INVARIANT: `Drop` invalidates `session` before `output` is dropped, so the callback never
    /// dereferences freed memory.
    output: Box<OutputSlot>,
}

// SAFETY: `VTCompressionSession` is thread-safe per Apple VideoToolbox documentation, `encode`
// requires `&mut self`, and `output` is guarded by a `Mutex`.
unsafe impl Send for VideoEncoder {}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // SAFETY: `kCMTimeInvalid` is an immutable CoreMedia constant; completing frames flushes any
        // pending work before invalidation.
        let invalid = unsafe { kCMTimeInvalid };
        // SAFETY: `self.session` is a live `VTCompressionSessionRef` owned by `self`.
        unsafe { VTCompressionSessionCompleteFrames(self.session.as_ptr(), invalid) };
        // SAFETY: Invalidating stops all callbacks before `self.output` is dropped.
        unsafe { VTCompressionSessionInvalidate(self.session.as_ptr()) };
        // SAFETY: `VTCompressionSessionCreate` follows the Core Foundation create rule.
        unsafe { CFRelease(self.session.as_ptr().cast()) };
    }
}

impl VideoEncoder {
    /// Reports whether a window of `width` by `height` pixels can use AVC420 without SPS padding.
    pub(crate) fn supports_window(width: u32, height: u32) -> bool {
        MIN_ENCODED_WIDTH <= width.next_multiple_of(16) && MIN_ENCODED_HEIGHT <= height.next_multiple_of(16)
    }

    pub(crate) fn new(width: u32, height: u32) -> anyhow::Result<Self> {
        ensure!(
            MIN_ENCODED_WIDTH <= width
                && MIN_ENCODED_HEIGHT <= height
                && width.is_multiple_of(16)
                && height.is_multiple_of(16),
            "H.264 encoder dimensions must be multiples of 16 at least {MIN_ENCODED_WIDTH}x{MIN_ENCODED_HEIGHT}, got {width}x{height}"
        );
        let width_i32 = i32::try_from(width).context("encoder width exceeds i32")?;
        let height_i32 = i32::try_from(height).context("encoder height exceeds i32")?;

        let output = Box::new(Mutex::new(None));
        let refcon = core::ptr::from_ref::<OutputSlot>(&*output).cast_mut().cast::<c_void>();

        // SAFETY: Immutable VideoToolbox constant key.
        let hw_key = unsafe { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder };
        let spec = cf_dict_one(hw_key, CFBoolean::new(true));

        let mut raw_session: *mut c_void = core::ptr::null_mut();
        // SAFETY: `spec` is a valid CFDictionary, `output_callback` matches `VTCompressionOutputCallback`,
        // `refcon` points to the heap-allocated `output` that outlives the session, and `raw_session`
        // receives a retained `VTCompressionSessionRef` on success.
        let status = unsafe {
            VTCompressionSessionCreate(
                core::ptr::null(),
                width_i32,
                height_i32,
                CODEC_TYPE_H264,
                core::ptr::from_ref(&*spec),
                core::ptr::null(),
                core::ptr::null(),
                Some(output_callback),
                refcon,
                &raw mut raw_session,
            )
        };
        ensure!(status == 0, "VTCompressionSessionCreate failed with status {status}");
        let session = NonNull::new(raw_session).context("VideoToolbox returned a null session")?;

        let encoder = Self {
            session,
            width,
            height,
            frame_index: 0,
            need_key_frame: true,
            output,
        };
        encoder.configure()?;
        Ok(encoder)
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[cfg(test)]
    pub(crate) fn request_key_frame(&mut self) {
        self.need_key_frame = true;
    }

    fn configure(&self) -> anyhow::Result<()> {
        let pixels = u64::from(self.width).saturating_mul(u64::from(self.height));
        let bitrate = i32::try_from(pixels.saturating_mul(8))
            .unwrap_or(MAX_BITRATE_BPS)
            .clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS);

        // SAFETY: Each key/value is a valid immutable VideoToolbox or CoreVideo CFString constant.
        let key_real_time = unsafe { kVTCompressionPropertyKey_RealTime };
        // SAFETY: As above.
        let key_profile = unsafe { kVTCompressionPropertyKey_ProfileLevel };
        // SAFETY: As above.
        let val_profile = unsafe { kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel };
        // SAFETY: As above.
        let key_reorder = unsafe { kVTCompressionPropertyKey_AllowFrameReordering };
        // SAFETY: As above.
        let key_bitrate = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        // SAFETY: As above.
        let key_keyframe = unsafe { kVTCompressionPropertyKey_MaxKeyFrameInterval };
        // SAFETY: As above.
        let key_primaries = unsafe { kVTCompressionPropertyKey_ColorPrimaries };
        // SAFETY: As above.
        let val_primaries = unsafe { kCVImageBufferColorPrimaries_ITU_R_709_2 };
        // SAFETY: As above.
        let key_transfer = unsafe { kVTCompressionPropertyKey_TransferFunction };
        // SAFETY: As above.
        let val_transfer = unsafe { kCVImageBufferTransferFunction_ITU_R_709_2 };
        // SAFETY: As above.
        let key_matrix = unsafe { kVTCompressionPropertyKey_YCbCrMatrix };
        // SAFETY: As above.
        let val_matrix = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_709_2 };

        self.set_property(key_real_time, CFBoolean::new(true))?;
        self.set_property(key_profile, val_profile)?;
        self.set_property(key_reorder, CFBoolean::new(false))?;
        self.set_property(key_bitrate, &CFNumber::new_i32(bitrate))?;
        self.set_property(key_keyframe, &CFNumber::new_i32(MAX_KEYFRAME_INTERVAL))?;
        // MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 color space; best-effort for SW fallback.
        let _ = self.set_property(key_primaries, val_primaries);
        let _ = self.set_property(key_transfer, val_transfer);
        let _ = self.set_property(key_matrix, val_matrix);

        // SAFETY: `self.session` is a live session configured above.
        let status = unsafe { VTCompressionSessionPrepareToEncodeFrames(self.session.as_ptr()) };
        ensure!(
            status == 0,
            "VTCompressionSessionPrepareToEncodeFrames failed with status {status}"
        );

        let hardware = self.is_hardware_accelerated();
        debug!(
            width = self.width,
            height = self.height,
            bitrate,
            hardware,
            "Initialized VideoToolbox H.264 encoder"
        );
        Ok(())
    }

    fn set_property(&self, key: &CFString, value: &CFType) -> anyhow::Result<()> {
        // SAFETY: `self.session` is valid and `key`/`value` are retained Core Foundation objects.
        let status = unsafe { VTSessionSetProperty(self.session.as_ptr(), key, value) };
        ensure!(status == 0, "VTSessionSetProperty failed with status {status}");
        Ok(())
    }

    fn is_hardware_accelerated(&self) -> bool {
        // SAFETY: Immutable VideoToolbox property key constant.
        let key = unsafe { kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder };
        let mut value: *const CFType = core::ptr::null();
        // SAFETY: `value` is a valid out pointer that receives a retained CFType on success.
        let status = unsafe { VTSessionCopyProperty(self.session.as_ptr(), key, core::ptr::null(), &raw mut value) };
        if status != 0 {
            return false;
        }
        let Some(ptr) = NonNull::new(value.cast_mut()) else {
            return false;
        };
        // SAFETY: `VTSessionCopyProperty` follows the Core Foundation copy rule.
        let retained = unsafe { CFRetained::from_raw(ptr) };
        retained.downcast_ref::<CFBoolean>().is_some_and(CFBoolean::as_bool)
    }

    /// Encodes `pixel_buffer` synchronously into a single H.264 Annex B access unit.
    pub(crate) fn encode(&mut self, pixel_buffer: &CVPixelBuffer) -> anyhow::Result<EncodedFrame> {
        let force_key = self.need_key_frame;
        let frame_props = force_key.then(|| {
            // SAFETY: Immutable VideoToolbox option key constant.
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            cf_dict_one(key, CFBoolean::new(true))
        });
        let props_ptr = frame_props
            .as_deref()
            .map_or(core::ptr::null(), core::ptr::from_ref::<CFDictionary>);

        {
            let mut slot = self
                .output
                .lock()
                .map_err(|_| anyhow::anyhow!("VideoToolbox output lock poisoned"))?;
            *slot = None;
        }

        // SAFETY: Timescale 60 is positive.
        let pts = unsafe { CMTime::new(self.frame_index, 60) };
        // SAFETY: `kCMTimeInvalid` is an immutable CoreMedia constant.
        let invalid = unsafe { kCMTimeInvalid };
        self.frame_index = self.frame_index.wrapping_add(1);

        let mut info_flags: u32 = 0;
        // SAFETY: `self.session` is valid, `pixel_buffer` is retained for the duration of the call,
        // and `props_ptr` is null or points to a live CFDictionary.
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session.as_ptr(),
                pixel_buffer,
                pts,
                invalid,
                props_ptr,
                core::ptr::null_mut(),
                &raw mut info_flags,
            )
        };
        ensure!(
            status == 0,
            "VTCompressionSessionEncodeFrame failed with status {status}"
        );

        // SAFETY: Completing up to `pts` guarantees `output_callback` has executed before we read `self.output`.
        let status = unsafe { VTCompressionSessionCompleteFrames(self.session.as_ptr(), pts) };
        ensure!(
            status == 0,
            "VTCompressionSessionCompleteFrames failed with status {status}"
        );

        let encoded = self
            .output
            .lock()
            .map_err(|_| anyhow::anyhow!("VideoToolbox output lock poisoned"))?
            .take()
            .context("VideoToolbox produced no output sample")??;
        if encoded.is_key_frame {
            self.need_key_frame = false;
        }
        Ok(encoded)
    }
}

fn cf_dict_one(key: &CFString, value: &CFType) -> CFRetained<CFDictionary> {
    let mut keys = [core::ptr::from_ref::<CFString>(key).cast::<c_void>()];
    let mut values = [core::ptr::from_ref::<CFType>(value).cast::<c_void>()];
    // SAFETY: `kCFTypeDictionaryKeyCallBacks` and `kCFTypeDictionaryValueCallBacks` are immutable CoreFoundation statics.
    let key_cb = unsafe { &kCFTypeDictionaryKeyCallBacks };
    // SAFETY: As above.
    let val_cb = unsafe { &kCFTypeDictionaryValueCallBacks };
    // SAFETY: `keys` and `values` each hold one valid Core Foundation pointer matching the type callbacks.
    unsafe { CFDictionary::new(None, keys.as_mut_ptr(), values.as_mut_ptr(), 1, key_cb, val_cb) }
        .expect("CFDictionary allocation failed")
}

unsafe extern "C" fn output_callback(
    output_callback_refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: OsStatus,
    _info_flags: u32,
    sample_buffer: *const CMSampleBuffer,
) {
    if output_callback_refcon.is_null() {
        return;
    }
    // SAFETY: `output_callback_refcon` is the live `Box<OutputSlot>` owned by `VideoEncoder`,
    // which invalidates the session in `Drop` before freeing `output`.
    let slot = unsafe { &*output_callback_refcon.cast::<OutputSlot>() };
    let result = if status != 0 {
        Err(anyhow::anyhow!(
            "VideoToolbox output callback failed with status {status}"
        ))
    } else {
        // SAFETY: VideoToolbox lends `sample_buffer` for the duration of this callback.
        match unsafe { sample_buffer.as_ref() } {
            Some(sb) => extract_annex_b(sb),
            None => Err(anyhow::anyhow!("VideoToolbox returned a null sample buffer")),
        }
    };
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(result);
    }
}

fn extract_annex_b(sample: &CMSampleBuffer) -> anyhow::Result<EncodedFrame> {
    let is_key_frame = sample_is_key_frame(sample);
    // SAFETY: `sample` is a valid encoded CMSampleBuffer from VideoToolbox.
    let format = unsafe { sample.format_description() }.context("missing H.264 format description")?;
    let (param_sets, nal_header_len) = h264_parameter_sets(&format)?;

    // SAFETY: `sample` is a valid encoded CMSampleBuffer from VideoToolbox.
    let block = unsafe { sample.data_buffer() }.context("missing H.264 data buffer")?;
    let avcc = copy_block_bytes(&block)?;

    let mut annex_b = Vec::with_capacity(avcc.len() + 64);
    if is_key_frame {
        for pset in param_sets {
            annex_b.extend_from_slice(&ANNEX_B_START_CODE);
            if pset.first().is_some_and(|&h| h & 0x1F == 7) {
                let patched = patch_sps_low_latency(pset);
                annex_b.extend_from_slice(&patched);
            } else {
                annex_b.extend_from_slice(pset);
            }
        }
    }
    avcc_to_annex_b(&avcc, nal_header_len, &mut annex_b)?;
    ensure!(!annex_b.is_empty(), "VideoToolbox emitted an empty H.264 access unit");

    Ok(EncodedFrame { annex_b, is_key_frame })
}

fn sample_is_key_frame(sample: &CMSampleBuffer) -> bool {
    // SAFETY: `sample` is a valid CMSampleBuffer.
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    // SAFETY: Sample attachments arrays contain CFDictionary elements.
    let attachments = unsafe { CFRetained::cast_unchecked::<CFArray<CFDictionary>>(attachments) };
    let Some(first) = attachments.get(0) else {
        return true;
    };
    // SAFETY: `kCMSampleAttachmentKey_NotSync` is an immutable CoreMedia constant.
    let key = unsafe { kCMSampleAttachmentKey_NotSync };
    // SAFETY: `first` is a valid CFDictionary containing CoreFoundation values.
    let value = unsafe { first.value(core::ptr::from_ref::<CFString>(key).cast()) };
    let Some(ptr) = NonNull::new(value.cast_mut().cast::<CFType>()) else {
        return true;
    };
    // SAFETY: Borrowed from `first`, which stays alive for this scope.
    let value = unsafe { ptr.as_ref() };
    !value.downcast_ref::<CFBoolean>().is_some_and(CFBoolean::as_bool)
}

fn h264_parameter_sets(format: &CMFormatDescription) -> anyhow::Result<(Vec<&[u8]>, usize)> {
    let mut count: usize = 0;
    let mut header_len: c_int = 0;
    // SAFETY: `count` and `header_len` are valid out pointers; pointer/size out params are null.
    let status = unsafe {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            0,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            &raw mut count,
            &raw mut header_len,
        )
    };
    ensure!(
        status == 0,
        "CMVideoFormatDescriptionGetH264ParameterSetAtIndex failed with status {status}"
    );
    let nal_header_len = usize::try_from(header_len).context("negative NAL unit header length")?;
    ensure!(
        matches!(nal_header_len, 1 | 2 | 4),
        "unsupported AVCC NAL unit header length {nal_header_len}"
    );
    let mut sets = Vec::with_capacity(count);
    for index in 0..count {
        let mut ptr: *const u8 = core::ptr::null();
        let mut size: usize = 0;
        // SAFETY: `ptr` points into `format`'s internal storage, which lives as long as `format`.
        let status = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format,
                index,
                &raw mut ptr,
                &raw mut size,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        ensure!(
            status == 0 && !ptr.is_null() && size != 0,
            "missing H.264 parameter set at index {index}"
        );
        // SAFETY: `ptr` and `size` were validated non-null/non-zero and are borrowed from `format`.
        sets.push(unsafe { core::slice::from_raw_parts(ptr, size) });
    }
    Ok((sets, nal_header_len))
}

fn copy_block_bytes(block: &CMBlockBuffer) -> anyhow::Result<Vec<u8>> {
    // SAFETY: `block` is a valid CMBlockBuffer from the encoded sample.
    let len = unsafe { block.data_length() };
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; len];
    let dst = NonNull::new(buf.as_mut_ptr().cast::<c_void>()).context("empty allocation")?;
    // SAFETY: `dst` points to `len` writable bytes in `buf`.
    let status = unsafe { block.copy_data_bytes(0, len, dst) };
    ensure!(status == 0, "CMBlockBufferCopyDataBytes failed with status {status}");
    Ok(buf)
}

/// Converts length-prefixed AVCC NAL units into an ITU-T H.264 Annex B byte stream.
fn avcc_to_annex_b(avcc: &[u8], nal_header_len: usize, out: &mut Vec<u8>) -> anyhow::Result<()> {
    ensure!(
        matches!(nal_header_len, 1 | 2 | 4),
        "unsupported AVCC NAL header length {nal_header_len}"
    );
    let mut offset = 0;
    while offset < avcc.len() {
        let len_end = offset
            .checked_add(nal_header_len)
            .filter(|&end| end <= avcc.len())
            .context("truncated AVCC NAL unit length header")?;
        let nalu_len = match nal_header_len {
            1 => usize::from(avcc[offset]),
            2 => usize::from(u16::from_be_bytes([avcc[offset], avcc[offset + 1]])),
            4 => usize::try_from(u32::from_be_bytes([
                avcc[offset],
                avcc[offset + 1],
                avcc[offset + 2],
                avcc[offset + 3],
            ]))
            .context("AVCC NAL unit length overflow")?,
            _ => bail!("unsupported AVCC NAL header length {nal_header_len}"),
        };
        let body_end = len_end
            .checked_add(nalu_len)
            .filter(|&end| end <= avcc.len())
            .context("truncated AVCC NAL unit body")?;
        if nalu_len != 0 {
            let nalu_type = avcc[len_end] & 0x1F;
            // Skip supplemental enhancement information (SEI) NAL units that some decoders reject.
            if nalu_type != 6 {
                out.extend_from_slice(&ANNEX_B_START_CODE);
                out.extend_from_slice(&avcc[len_end..body_end]);
            }
        }
        offset = body_end;
    }
    Ok(())
}

/// Sets `vui.bitstream_restriction_flag = 1` with `max_num_reorder_frames = 0` on an H.264 SPS NALU
/// when VideoToolbox omits bitstream restrictions (ITU-T H.264 §7.3.2.1.1 and §E.1.1).
///
/// Without `max_num_reorder_frames = 0`, Windows Media Foundation's H.264 decoder (`msmpeg2vdec.dll`)
/// buffers frames up to the level's DPB limit before outputting frame 0, stalling `FrameAcknowledge`.
fn patch_sps_low_latency(sps: &[u8]) -> Vec<u8> {
    try_patch_sps_low_latency(sps).unwrap_or_else(|| sps.to_vec())
}

fn try_patch_sps_low_latency(sps: &[u8]) -> Option<Vec<u8>> {
    let &header = sps.first()?;
    if header & 0x1F != 7 || sps.len() < 5 {
        return None;
    }
    let rbsp = unescape_rbsp(&sps[1..]);
    let mut reader = BitReader::new(&rbsp);
    let profile_idc = reader.read_bits(8)?;
    let _constraint_flags = reader.read_bits(8)?;
    let _level_idc = reader.read_bits(8)?;
    let _sps_id = reader.read_ue()?;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = reader.read_ue()?;
        if chroma_format_idc == 3 {
            reader.read_bits(1)?;
        }
        let _bit_depth_luma = reader.read_ue()?;
        let _bit_depth_chroma = reader.read_ue()?;
        let _qpprime = reader.read_bits(1)?;
        if reader.read_bits(1)? != 0 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if reader.read_bits(1)? != 0 {
                    skip_scaling_list(&mut reader, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let _log2_max_frame_num = reader.read_ue()?;
    let poc_type = reader.read_ue()?;
    if poc_type == 0 {
        let _log2_max_poc = reader.read_ue()?;
    } else if poc_type == 1 {
        reader.read_bits(1)?;
        let _offset_non_ref = reader.read_ue()?;
        let _offset_top_bottom = reader.read_ue()?;
        let num_ref_in_cycle = reader.read_ue()?;
        for _ in 0..num_ref_in_cycle {
            reader.read_ue()?;
        }
    }
    let max_num_ref_frames = reader.read_ue()?;
    let _gaps = reader.read_bits(1)?;
    let _pic_width_mbs = reader.read_ue()?;
    let _pic_height_map = reader.read_ue()?;
    let frame_mbs_only = reader.read_bits(1)?;
    if frame_mbs_only == 0 {
        reader.read_bits(1)?;
    }
    let _direct_8x8 = reader.read_bits(1)?;
    if reader.read_bits(1)? != 0 {
        for _ in 0..4 {
            reader.read_ue()?;
        }
    }

    let vui_flag_pos = reader.pos;
    let vui_present = reader.read_bits(1)?;
    let (splice_bit_pos, write_minimal_vui) = if vui_present == 0 {
        (vui_flag_pos, true)
    } else {
        if reader.read_bits(1)? != 0 {
            let aspect_ratio_idc = reader.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                reader.read_bits(32)?;
            }
        }
        if reader.read_bits(1)? != 0 {
            reader.read_bits(1)?;
        }
        if reader.read_bits(1)? != 0 {
            reader.read_bits(4)?;
            if reader.read_bits(1)? != 0 {
                reader.read_bits(24)?;
            }
        }
        if reader.read_bits(1)? != 0 {
            reader.read_ue()?;
            reader.read_ue()?;
        }
        if reader.read_bits(1)? != 0 {
            reader.read_bits(32)?;
            reader.read_bits(32)?;
            reader.read_bits(1)?;
        }
        let nal_hrd = reader.read_bits(1)?;
        if nal_hrd != 0 {
            skip_hrd(&mut reader)?;
        }
        let vcl_hrd = reader.read_bits(1)?;
        if vcl_hrd != 0 {
            skip_hrd(&mut reader)?;
        }
        if nal_hrd != 0 || vcl_hrd != 0 {
            reader.read_bits(1)?;
        }
        let _pic_struct = reader.read_bits(1)?;
        let bs_flag_pos = reader.pos;
        if reader.read_bits(1)? != 0 {
            // Bitstream restriction parameters are already present; keep original SPS intact.
            return None;
        }
        (bs_flag_pos, false)
    };

    let mut out = BitWriter::new();
    for bit_idx in 0..splice_bit_pos {
        let byte = rbsp[bit_idx / 8];
        let bit = (byte >> (7 - (bit_idx % 8))) & 1;
        out.write_bit(bit);
    }
    if write_minimal_vui {
        out.write_bit(1); // vui_parameters_present_flag = 1
        out.write_bit(0); // aspect_ratio_info_present_flag = 0
        out.write_bit(0); // overscan_info_present_flag = 0
        out.write_bit(0); // video_signal_type_present_flag = 0
        out.write_bit(0); // chroma_loc_info_present_flag = 0
        out.write_bit(0); // timing_info_present_flag = 0
        out.write_bit(0); // nal_hrd_parameters_present_flag = 0
        out.write_bit(0); // vcl_hrd_parameters_present_flag = 0
        out.write_bit(0); // pic_struct_present_flag = 0
    }
    out.write_bit(1); // bitstream_restriction_flag = 1
    out.write_bit(1); // motion_vectors_over_pic_boundaries_flag = 1
    out.write_ue(0); // max_bytes_per_pic_denom
    out.write_ue(0); // max_bits_per_mb_denom
    out.write_ue(15); // log2_max_mv_length_horizontal
    out.write_ue(15); // log2_max_mv_length_vertical
    out.write_ue(0); // max_num_reorder_frames = 0 (zero reorder delay)
    out.write_ue(max_num_ref_frames.max(1)); // max_dec_frame_buffering
    out.write_bit(1); // rbsp_stop_one_bit
    let patched_rbsp = out.finish();

    let mut escaped = Vec::with_capacity(patched_rbsp.len() + 4);
    escaped.push(header);
    escape_rbsp(&patched_rbsp, &mut escaped);
    Some(escaped)
}

fn unescape_rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0u8;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

fn escape_rbsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0u8;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros.saturating_add(1) } else { 0 };
    }
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = reader.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Some(())
}

fn skip_hrd(reader: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt_minus1 = reader.read_ue()?;
    reader.read_bits(8)?;
    for _ in 0..=cpb_cnt_minus1 {
        reader.read_ue()?;
        reader.read_ue()?;
        reader.read_bits(1)?;
    }
    reader.read_bits(20)?;
    Some(())
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 || self.pos.checked_add(count)? > self.data.len() * 8 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            let bit = u32::from((self.data[self.pos / 8] >> (7 - (self.pos % 8))) & 1);
            val = (val << 1) | bit;
            self.pos += 1;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        ((1u32 << zeros) - 1).checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = i32::try_from(code.div_ceil(2)).ok()?;
        Some(if code % 2 == 1 { mag } else { -mag })
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            current: 0,
            bits: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.current = (self.current << 1) | (bit & 1);
        self.bits += 1;
        if self.bits == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bits = 0;
        }
    }

    fn write_ue(&mut self, value: u32) {
        let code = u64::from(value) + 1;
        let bits = 64 - code.leading_zeros();
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        for shift in (0..bits).rev() {
            self.write_bit(u8::try_from((code >> shift) & 1).expect("single bit"));
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits != 0 {
            self.bytes.push(self.current << (8 - self.bits));
        }
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_egfx::annex_b::{NalUnits, SequenceParameterSet, nal_unit_type};
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
    };

    use super::*;

    // oracle: spec ITU-T H.264 Annex B (0x00000001 start codes before every NAL unit)
    #[test]
    fn avcc_to_annex_b_converts_length_prefixed_nalus_and_rejects_truncation() {
        let avcc = [
            0, 0, 0, 3, 0x65, 0x88, 0x84, // 3-byte IDR NALU
            0, 0, 0, 2, 0x06, 0x05, // 2-byte SEI NALU (filtered out)
            0, 0, 0, 2, 0x41, 0x9a, // 2-byte non-IDR slice NALU
        ];
        let mut out = Vec::new();
        avcc_to_annex_b(&avcc, 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x41, 0x9a]);

        let mut two_byte = Vec::new();
        avcc_to_annex_b(&[0, 2, 0x41, 0x9a], 2, &mut two_byte).unwrap();
        assert_eq!(two_byte, [0, 0, 0, 1, 0x41, 0x9a]);

        assert!(avcc_to_annex_b(&[0, 0, 0, 5, 0x65, 0x88], 4, &mut Vec::new()).is_err());
        assert!(avcc_to_annex_b(&[0, 0], 4, &mut Vec::new()).is_err());
    }

    // oracle: spec ITU-T H.264 §E.1.1 (bitstream_restriction_flag with max_num_reorder_frames = 0)
    #[test]
    fn sps_patch_sets_zero_reorder_frames_without_corrupting_dimensions() {
        // Real VideoToolbox Constrained Baseline SPS for 1088x1200 with bitstream_restriction_flag = 0.
        let raw = [
            0x27, 0x42, 0xc0, 0x20, 0xab, 0x40, 0x22, 0x01, 0x2f, 0x4d, 0xc0, 0x80, 0x80, 0x80, 0x80,
        ];
        let patched = patch_sps_low_latency(&raw);
        assert_ne!(patched, raw);
        let parsed = SequenceParameterSet::parse(&patched).expect("patched SPS must remain valid");
        assert_eq!((parsed.width, parsed.height), (1088, 1200));
        // Second call must be a no-op because bitstream_restriction_flag is now 1.
        assert_eq!(patch_sps_low_latency(&patched), patched);
    }

    // oracle: spec MS-RDPEGFX §2.2.4.4 (16-pixel alignment; Annex B bitstream with SPS/PPS on IDR and P-frames after)
    #[test]
    fn videotoolbox_encodes_aligned_nv12_frames_into_valid_annex_b() {
        assert!(VideoEncoder::new(100, 100).is_err());
        let mut encoder = VideoEncoder::new(320, 240).expect("create VideoToolbox H.264 encoder");

        let mut raw: *mut CVPixelBuffer = core::ptr::null_mut();
        // SAFETY: Output pointer is valid; null attributes use default NV12 full-range pixel buffer.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                320,
                240,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        // SAFETY: `CVPixelBufferCreate` returned a retained pixel buffer.
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };

        let fill = |offset: u8| {
            // SAFETY: Matching unlock below keeps references scoped to the lock.
            let locked = unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()) };
            assert_eq!(locked, kCVReturnSuccess);
            let y_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
            for row in 0..240usize {
                // SAFETY: `row < 240`, so `row * y_stride` stays within the locked Y plane.
                let row_ptr = unsafe { y_base.add(row * y_stride) };
                // SAFETY: `320 <= y_stride`, and the Y plane is exclusively locked for writing.
                let line = unsafe { core::slice::from_raw_parts_mut(row_ptr, 320) };
                for (col, px) in line.iter_mut().enumerate() {
                    *px = u8::try_from((row + col + usize::from(offset)) % 256).unwrap();
                }
            }
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1).cast::<u8>();
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
            for row in 0..120usize {
                // SAFETY: `row < 120`, so `row * uv_stride` stays within the locked UV plane.
                let row_ptr = unsafe { uv_base.add(row * uv_stride) };
                // SAFETY: `320 <= uv_stride`, and the UV plane is exclusively locked for writing.
                let line = unsafe { core::slice::from_raw_parts_mut(row_ptr, 320) };
                line.fill(128);
            }
            // SAFETY: Matches the lock acquired above.
            let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()) };
            assert_eq!(unlocked, kCVReturnSuccess);
        };

        fill(0);
        let first = encoder.encode(&buffer).expect("encode IDR frame");
        assert!(first.is_key_frame);
        let first_types: Vec<u8> = NalUnits::new(&first.annex_b).filter_map(nal_unit_type).collect();
        assert!(first_types.contains(&7), "IDR must include SPS: {first_types:?}");
        assert!(first_types.contains(&8), "IDR must include PPS: {first_types:?}");
        assert!(first_types.contains(&5), "IDR must include IDR slice: {first_types:?}");

        fill(8);
        let second = encoder.encode(&buffer).expect("encode P frame");
        assert!(!second.is_key_frame);
        let second_types: Vec<u8> = NalUnits::new(&second.annex_b).filter_map(nal_unit_type).collect();
        assert!(
            second_types.contains(&1),
            "P-frame must include non-IDR slice: {second_types:?}"
        );

        encoder.request_key_frame();
        fill(16);
        let third = encoder.encode(&buffer).expect("encode forced IDR frame");
        assert!(third.is_key_frame);
        let third_types: Vec<u8> = NalUnits::new(&third.annex_b).filter_map(nal_unit_type).collect();
        assert!(third_types.contains(&7) && third_types.contains(&8) && third_types.contains(&5));
    }

    // oracle: spec MS-RDPEGFX §2.2.4.4 (coded bitstream dimensions match the 16-pixel aligned surface)
    #[test]
    fn videotoolbox_rejects_undersized_surfaces_and_encodes_minimum_without_padding() {
        assert!(!VideoEncoder::supports_window(132, 40));
        assert!(!VideoEncoder::supports_window(176, 96));
        assert!(!VideoEncoder::supports_window(192, 80));
        assert!(VideoEncoder::supports_window(177, 81));
        assert!(VideoEncoder::supports_window(MIN_ENCODED_WIDTH, MIN_ENCODED_HEIGHT));

        assert!(VideoEncoder::new(144, 48).is_err());
        assert!(VideoEncoder::new(176, 96).is_err());
        assert!(VideoEncoder::new(192, 80).is_err());

        let mut encoder = VideoEncoder::new(MIN_ENCODED_WIDTH, MIN_ENCODED_HEIGHT)
            .expect("create minimum-size VideoToolbox H.264 encoder");
        let mut raw: *mut CVPixelBuffer = core::ptr::null_mut();
        // SAFETY: Output pointer is valid; null attributes use default NV12 full-range pixel buffer.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                usize::try_from(MIN_ENCODED_WIDTH).unwrap(),
                usize::try_from(MIN_ENCODED_HEIGHT).unwrap(),
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        // SAFETY: `CVPixelBufferCreate` returned a retained pixel buffer.
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };

        let frame = encoder.encode(&buffer).expect("encode minimum-size IDR frame");
        let sps = NalUnits::new(&frame.annex_b)
            .find(|nalu| nal_unit_type(nalu) == Some(7))
            .expect("minimum-size IDR must include SPS");
        let parsed = SequenceParameterSet::parse(sps).expect("parse minimum-size SPS");
        assert_eq!((parsed.width, parsed.height), (MIN_ENCODED_WIDTH, MIN_ENCODED_HEIGHT));
    }
}
