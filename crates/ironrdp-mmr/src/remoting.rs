//! Media remoting RPC messages (`media.remoting.pb`).
//!
//! These are the messages of the Chromium media remoting protocol, as published in the Open Screen
//! `cast/streaming/remoting.proto`, with the procedure numbers Windows App adds.
//! Field names follow that file.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-mmr/PROTOCOL.md#media-remoting

use alloc::vec::Vec;

use ironrdp_core::{
    DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size, invalid_field_err,
};

use crate::pb::{self, Message, WireValue, Writer, impl_message_codec};

/// Remote procedure of an [`RpcMessage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RpcProc(pub i32);

impl RpcProc {
    pub const INTERNAL: Self = Self(0);
    pub const ACQUIRE_RENDERER: Self = Self(1);
    pub const ACQUIRE_RENDERER_DONE: Self = Self(2);
    pub const ACQUIRE_CDM: Self = Self(3);
    pub const ACQUIRE_CDM_DONE: Self = Self(4);
    pub const R_INITIALIZE: Self = Self(1000);
    pub const R_FLUSHUNTIL: Self = Self(1001);
    pub const R_STARTPLAYINGFROM: Self = Self(1002);
    pub const R_SETPLAYBACKRATE: Self = Self(1003);
    pub const R_SETVOLUME: Self = Self(1004);
    pub const R_SETCDM: Self = Self(1005);
    /// Windows App addition: loop playback.
    pub const R_SETLOOP: Self = Self(1006);
    pub const R_INITIALIZE_CALLBACK: Self = Self(1100);
    pub const R_FLUSHUNTIL_CALLBACK: Self = Self(1101);
    pub const R_SETCDM_CALLBACK: Self = Self(1102);
    pub const RC_ONTIMEUPDATE: Self = Self(2000);
    pub const RC_ONBUFFERINGSTATECHANGE: Self = Self(2001);
    pub const RC_ONENDED: Self = Self(2002);
    pub const RC_ONERROR: Self = Self(2003);
    pub const RC_ONVIDEONATURALSIZECHANGE: Self = Self(2004);
    pub const RC_ONVIDEOOPACITYCHANGE: Self = Self(2005);
    pub const RC_ONSTATISTICSUPDATE: Self = Self(2006);
    pub const RC_ONWAITINGFORDECRYPTIONKEY: Self = Self(2007);
    pub const RC_ONDURATIONCHANGE: Self = Self(2008);
    pub const RC_ONAUDIOCONFIGCHANGE: Self = Self(2009);
    pub const RC_ONVIDEOCONFIGCHANGE: Self = Self(2010);
    /// Windows App addition: a seek completed.
    pub const RC_ONSEEKED: Self = Self(2011);
    pub const DS_INITIALIZE: Self = Self(3000);
    pub const DS_READUNTIL: Self = Self(3001);
    pub const DS_ENABLEBITSTREAMCONVERTER: Self = Self(3002);
    pub const DS_INITIALIZE_CALLBACK: Self = Self(3100);
    pub const DS_READUNTIL_CALLBACK: Self = Self(3101);
}

/// Audio codec (`AudioDecoderConfig.Codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioCodec(pub i32);

impl AudioCodec {
    pub const UNKNOWN: Self = Self(0);
    pub const AAC: Self = Self(1);
    pub const MP3: Self = Self(2);
    pub const PCM: Self = Self(3);
    pub const VORBIS: Self = Self(4);
    pub const FLAC: Self = Self(5);
    pub const AMR_NB: Self = Self(6);
    pub const AMR_WB: Self = Self(7);
    pub const PCM_MULAW: Self = Self(8);
    pub const GSM_MS: Self = Self(9);
    pub const PCM_S16BE: Self = Self(10);
    pub const PCM_S24BE: Self = Self(11);
    pub const OPUS: Self = Self(12);
    pub const EAC3: Self = Self(13);
    pub const PCM_ALAW: Self = Self(14);
    pub const ALAC: Self = Self(15);
    pub const AC3: Self = Self(16);
    pub const MPEG_H_AUDIO: Self = Self(17);
}

/// Video codec (`VideoDecoderConfig.Codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoCodec(pub i32);

impl VideoCodec {
    pub const UNKNOWN: Self = Self(0);
    pub const H264: Self = Self(1);
    pub const VC1: Self = Self(2);
    pub const MPEG2: Self = Self(3);
    pub const MPEG4: Self = Self(4);
    pub const THEORA: Self = Self(5);
    pub const VP8: Self = Self(6);
    pub const VP9: Self = Self(7);
    pub const HEVC: Self = Self(8);
    pub const DOLBY_VISION: Self = Self(9);
    pub const AV1: Self = Self(10);
}

/// Buffering state reported by the client's renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferingState(pub i32);

impl BufferingState {
    pub const HAVE_NOTHING: Self = Self(0);
    pub const HAVE_ENOUGH: Self = Self(1);
}

/// Outcome of a demuxer stream read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReadUntilStatus(pub i32);

impl ReadUntilStatus {
    pub const OK: Self = Self(0);
    pub const ABORTED: Self = Self(1);
    pub const CONFIG_CHANGED: Self = Self(2);
    pub const ERROR: Self = Self(3);
}

/// Handle value that stands for "no object" in [`RendererInitialize`].
pub const INVALID_HANDLE: i32 = -1;

/// Width and height in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    pub width: Option<i32>,
    pub height: Option<i32>,
}

impl Message for Size {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.width);
        w.int32(2, self.height);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.width = Some(value.as_i32("width")?),
            2 => self.height = Some(value.as_i32("height")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(Size, "MMR_SIZE");

/// Rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

impl Message for Rect {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.x);
        w.int32(2, self.y);
        w.int32(3, self.width);
        w.int32(4, self.height);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.x = Some(value.as_i32("x")?),
            2 => self.y = Some(value.as_i32("y")?),
            3 => self.width = Some(value.as_i32("width")?),
            4 => self.height = Some(value.as_i32("height")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(Rect, "MMR_RECT");

/// Encryption of a media stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EncryptionScheme {
    /// Cipher mode: 0 unencrypted, 1 AES-CTR, 2 AES-CBC.
    pub mode: Option<i32>,
    pub encrypt_blocks: Option<u32>,
    pub skip_blocks: Option<u32>,
}

impl Message for EncryptionScheme {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.mode);
        w.uint32(2, self.encrypt_blocks);
        w.uint32(3, self.skip_blocks);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.mode = Some(value.as_i32("mode")?),
            2 => self.encrypt_blocks = Some(value.as_u32("encrypt_blocks")?),
            3 => self.skip_blocks = Some(value.as_u32("skip_blocks")?),
            _ => {}
        }
        Ok(())
    }
}

/// Audio stream configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioDecoderConfig {
    pub codec: Option<AudioCodec>,
    pub encryption_scheme: Option<EncryptionScheme>,
    /// `SampleFormat` value; `PROTOCOL.md` lists them.
    pub sample_format: Option<i32>,
    /// `ChannelLayout` value; `PROTOCOL.md` lists them.
    pub channel_layout: Option<i32>,
    pub samples_per_second: Option<i32>,
    pub seek_preroll_usec: Option<i64>,
    pub codec_delay: Option<i32>,
    pub extra_data: Option<Vec<u8>>,
}

impl Message for AudioDecoderConfig {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.codec.map(|v| v.0));
        w.message(2, self.encryption_scheme.as_ref());
        w.int32(3, self.sample_format);
        w.int32(4, self.channel_layout);
        w.int32(5, self.samples_per_second);
        w.int64(6, self.seek_preroll_usec);
        w.int32(7, self.codec_delay);
        w.bytes(8, self.extra_data.as_deref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.codec = Some(AudioCodec(value.as_i32("codec")?)),
            2 => self.encryption_scheme = Some(value.as_message("encryption_scheme")?),
            3 => self.sample_format = Some(value.as_i32("sample_format")?),
            4 => self.channel_layout = Some(value.as_i32("channel_layout")?),
            5 => self.samples_per_second = Some(value.as_i32("samples_per_second")?),
            6 => self.seek_preroll_usec = Some(value.as_i64("seek_preroll_usec")?),
            7 => self.codec_delay = Some(value.as_i32("codec_delay")?),
            8 => self.extra_data = Some(pb::raw_field(value, "extra_data")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(AudioDecoderConfig, "MMR_AUDIO_DECODER_CONFIG");

/// Video stream configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VideoDecoderConfig {
    pub codec: Option<VideoCodec>,
    pub encryption_scheme: Option<EncryptionScheme>,
    /// `VideoCodecProfile` value; `PROTOCOL.md` lists them.
    pub profile: Option<i32>,
    /// `VideoPixelFormat` value; `PROTOCOL.md` lists them.
    pub format: Option<i32>,
    /// `ColorSpace` value; `PROTOCOL.md` lists them.
    pub color_space: Option<i32>,
    pub coded_size: Option<Size>,
    pub visible_rect: Option<Rect>,
    pub natural_size: Option<Size>,
    pub extra_data: Option<Vec<u8>>,
}

impl Message for VideoDecoderConfig {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.codec.map(|v| v.0));
        w.message(2, self.encryption_scheme.as_ref());
        w.int32(3, self.profile);
        w.int32(4, self.format);
        w.int32(5, self.color_space);
        w.message(6, self.coded_size.as_ref());
        w.message(7, self.visible_rect.as_ref());
        w.message(8, self.natural_size.as_ref());
        w.bytes(9, self.extra_data.as_deref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.codec = Some(VideoCodec(value.as_i32("codec")?)),
            2 => self.encryption_scheme = Some(value.as_message("encryption_scheme")?),
            3 => self.profile = Some(value.as_i32("profile")?),
            4 => self.format = Some(value.as_i32("format")?),
            5 => self.color_space = Some(value.as_i32("color_space")?),
            6 => self.coded_size = Some(value.as_message("coded_size")?),
            7 => self.visible_rect = Some(value.as_message("visible_rect")?),
            8 => self.natural_size = Some(value.as_message("natural_size")?),
            9 => self.extra_data = Some(pb::raw_field(value, "extra_data")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(VideoDecoderConfig, "MMR_VIDEO_DECODER_CONFIG");

/// Arguments of `RPC_R_INITIALIZE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RendererInitialize {
    pub client_handle: Option<i32>,
    /// Remote handle of the audio demuxer stream, or [`INVALID_HANDLE`].
    pub audio_demuxer_handle: Option<i32>,
    /// Remote handle of the video demuxer stream, or [`INVALID_HANDLE`].
    pub video_demuxer_handle: Option<i32>,
    pub callback_handle: Option<i32>,
}

impl Message for RendererInitialize {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.client_handle);
        w.int32(2, self.audio_demuxer_handle);
        w.int32(3, self.video_demuxer_handle);
        w.int32(4, self.callback_handle);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.client_handle = Some(value.as_i32("client_handle")?),
            2 => self.audio_demuxer_handle = Some(value.as_i32("audio_demuxer_handle")?),
            3 => self.video_demuxer_handle = Some(value.as_i32("video_demuxer_handle")?),
            4 => self.callback_handle = Some(value.as_i32("callback_handle")?),
            _ => {}
        }
        Ok(())
    }
}

/// Arguments of `RPC_R_FLUSHUNTIL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RendererFlushUntil {
    pub audio_count: Option<u32>,
    pub video_count: Option<u32>,
    pub callback_handle: Option<i32>,
}

impl Message for RendererFlushUntil {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.uint32(1, self.audio_count);
        w.uint32(2, self.video_count);
        w.int32(3, self.callback_handle);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.audio_count = Some(value.as_u32("audio_count")?),
            2 => self.video_count = Some(value.as_u32("video_count")?),
            3 => self.callback_handle = Some(value.as_i32("callback_handle")?),
            _ => {}
        }
        Ok(())
    }
}

/// Arguments of `RPC_RC_ONTIMEUPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimeUpdate {
    pub time_usec: Option<i64>,
    pub max_time_usec: Option<i64>,
}

impl Message for TimeUpdate {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int64(1, self.time_usec);
        w.int64(2, self.max_time_usec);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.time_usec = Some(value.as_i64("time_usec")?),
            2 => self.max_time_usec = Some(value.as_i64("max_time_usec")?),
            _ => {}
        }
        Ok(())
    }
}

/// Arguments of `RPC_DS_READUNTIL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DemuxerStreamReadUntil {
    /// Handle the server answers to: the client's local handle for the stream.
    pub callback_handle: Option<i32>,
    /// Total number of frames requested on this stream so far.
    pub count: Option<u32>,
}

impl Message for DemuxerStreamReadUntil {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.callback_handle);
        w.uint32(2, self.count);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.callback_handle = Some(value.as_i32("callback_handle")?),
            2 => self.count = Some(value.as_u32("count")?),
            _ => {}
        }
        Ok(())
    }
}

/// Arguments of `RPC_DS_INITIALIZE_CALLBACK`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DemuxerStreamInitializeCallback {
    /// Demuxer stream type.
    pub stream_type: Option<i32>,
    pub audio_decoder_config: Option<AudioDecoderConfig>,
    pub video_decoder_config: Option<VideoDecoderConfig>,
}

impl Message for DemuxerStreamInitializeCallback {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.stream_type);
        w.message(2, self.audio_decoder_config.as_ref());
        w.message(3, self.video_decoder_config.as_ref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.stream_type = Some(value.as_i32("type")?),
            2 => self.audio_decoder_config = Some(value.as_message("audio_decoder_config")?),
            3 => self.video_decoder_config = Some(value.as_message("video_decoder_config")?),
            _ => {}
        }
        Ok(())
    }
}

/// Arguments of `RPC_DS_READUNTIL_CALLBACK`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DemuxerStreamReadUntilCallback {
    pub status: Option<ReadUntilStatus>,
    pub count: Option<u32>,
    pub audio_decoder_config: Option<AudioDecoderConfig>,
    pub video_decoder_config: Option<VideoDecoderConfig>,
}

impl Message for DemuxerStreamReadUntilCallback {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.status.map(|v| v.0));
        w.uint32(2, self.count);
        w.message(3, self.audio_decoder_config.as_ref());
        w.message(4, self.video_decoder_config.as_ref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.status = Some(ReadUntilStatus(value.as_i32("status")?)),
            2 => self.count = Some(value.as_u32("count")?),
            3 => self.audio_decoder_config = Some(value.as_message("audio_decoder_config")?),
            4 => self.video_decoder_config = Some(value.as_message("video_decoder_config")?),
            _ => {}
        }
        Ok(())
    }
}

/// Single-field wrapper messages: `RendererClientOnBufferingStateChange`, `RendererClientOnAudioConfigChange` and
/// `RendererClientOnVideoConfigChange` each carry their value as field 1.
struct Wrapped<T>(Option<T>);

impl<T> Default for Wrapped<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl Message for Wrapped<BufferingState> {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.0.map(|v| v.0));
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        if number == 1 {
            self.0 = Some(BufferingState(value.as_i32("state")?));
        }
        Ok(())
    }
}

impl Message for Wrapped<AudioDecoderConfig> {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.message(1, self.0.as_ref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        if number == 1 {
            self.0 = Some(value.as_message("audio_decoder_config")?);
        }
        Ok(())
    }
}

impl Message for Wrapped<VideoDecoderConfig> {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.message(1, self.0.as_ref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        if number == 1 {
            self.0 = Some(value.as_message("video_decoder_config")?);
        }
        Ok(())
    }
}

/// Argument of an [`RpcMessage`]: the members of its `oneof`.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcValue {
    /// `integer_value` (field 3).
    Integer(i32),
    /// `integer64_value` (field 4).
    Integer64(i64),
    /// `double_value` (field 5).
    Double(f64),
    /// `boolean_value` (field 6).
    Boolean(bool),
    /// `string_value` (field 7); Windows App does not check it for UTF-8.
    String(Vec<u8>),
    /// `renderer_initialize_rpc` (field 100).
    RendererInitialize(RendererInitialize),
    /// `renderer_flushuntil_rpc` (field 101).
    RendererFlushUntil(RendererFlushUntil),
    /// `rendererclient_ontimeupdate_rpc` (field 200).
    TimeUpdate(TimeUpdate),
    /// `rendererclient_onvideonatualsizechange_rpc` (field 201).
    NaturalSize(Size),
    /// `rendererclient_onbufferingstatechange_rpc` (field 203).
    BufferingStateChange(Option<BufferingState>),
    /// `rendererclient_onaudioconfigchange_rpc` (field 204).
    AudioConfigChange(Option<AudioDecoderConfig>),
    /// `rendererclient_onvideoconfigchange_rpc` (field 205).
    VideoConfigChange(Option<VideoDecoderConfig>),
    /// `demuxerstream_readuntil_rpc` (field 300).
    DemuxerStreamReadUntil(DemuxerStreamReadUntil),
    /// `demuxerstream_initializecb_rpc` (field 400).
    DemuxerStreamInitializeCallback(DemuxerStreamInitializeCallback),
    /// `demuxerstream_readuntilcb_rpc` (field 401).
    DemuxerStreamReadUntilCallback(DemuxerStreamReadUntilCallback),
    /// A message member this crate leaves undecoded: renderer CDM (102), pipeline statistics (202) and the
    /// CDM messages (500 to 603).
    Other { field: u32, message: Vec<u8> },
}

impl RpcValue {
    fn field(&self) -> u32 {
        match self {
            Self::Integer(_) => 3,
            Self::Integer64(_) => 4,
            Self::Double(_) => 5,
            Self::Boolean(_) => 6,
            Self::String(_) => 7,
            Self::RendererInitialize(_) => 100,
            Self::RendererFlushUntil(_) => 101,
            Self::TimeUpdate(_) => 200,
            Self::NaturalSize(_) => 201,
            Self::BufferingStateChange(_) => 203,
            Self::AudioConfigChange(_) => 204,
            Self::VideoConfigChange(_) => 205,
            Self::DemuxerStreamReadUntil(_) => 300,
            Self::DemuxerStreamInitializeCallback(_) => 400,
            Self::DemuxerStreamReadUntilCallback(_) => 401,
            Self::Other { field, .. } => *field,
        }
    }

    fn write(&self, w: &mut Writer<'_, '_>) {
        let number = self.field();
        match self {
            Self::Integer(v) => w.int32(number, Some(*v)),
            Self::Integer64(v) => w.int64(number, Some(*v)),
            Self::Double(v) => w.double(number, Some(*v)),
            Self::Boolean(v) => w.bool(number, Some(*v)),
            Self::String(v) => w.bytes(number, Some(v)),
            Self::RendererInitialize(v) => w.message(number, Some(v)),
            Self::RendererFlushUntil(v) => w.message(number, Some(v)),
            Self::TimeUpdate(v) => w.message(number, Some(v)),
            Self::NaturalSize(v) => w.message(number, Some(v)),
            Self::BufferingStateChange(v) => w.message(number, Some(&Wrapped(*v))),
            Self::AudioConfigChange(v) => w.message(number, Some(&Wrapped(v.clone()))),
            Self::VideoConfigChange(v) => w.message(number, Some(&Wrapped(v.clone()))),
            Self::DemuxerStreamReadUntil(v) => w.message(number, Some(v)),
            Self::DemuxerStreamInitializeCallback(v) => w.message(number, Some(v)),
            Self::DemuxerStreamReadUntilCallback(v) => w.message(number, Some(v)),
            Self::Other { message, .. } => w.bytes(number, Some(message)),
        }
    }

    /// Decodes a `oneof` member, or returns `None` for a field number outside the `oneof`.
    fn read(number: u32, value: WireValue<'_>) -> DecodeResult<Option<Self>> {
        Ok(Some(match number {
            3 => Self::Integer(value.as_i32("integer_value")?),
            4 => Self::Integer64(value.as_i64("integer64_value")?),
            5 => Self::Double(value.as_f64("double_value")?),
            6 => Self::Boolean(value.as_bool("boolean_value")?),
            7 => Self::String(pb::raw_field(value, "string_value")?),
            100 => Self::RendererInitialize(value.as_message("renderer_initialize_rpc")?),
            101 => Self::RendererFlushUntil(value.as_message("renderer_flushuntil_rpc")?),
            200 => Self::TimeUpdate(value.as_message("rendererclient_ontimeupdate_rpc")?),
            201 => Self::NaturalSize(value.as_message("rendererclient_onvideonatualsizechange_rpc")?),
            203 => Self::BufferingStateChange(
                value
                    .as_message::<Wrapped<BufferingState>>("rendererclient_onbufferingstatechange_rpc")?
                    .0,
            ),
            204 => Self::AudioConfigChange(
                value
                    .as_message::<Wrapped<AudioDecoderConfig>>("rendererclient_onaudioconfigchange_rpc")?
                    .0,
            ),
            205 => Self::VideoConfigChange(
                value
                    .as_message::<Wrapped<VideoDecoderConfig>>("rendererclient_onvideoconfigchange_rpc")?
                    .0,
            ),
            300 => Self::DemuxerStreamReadUntil(value.as_message("demuxerstream_readuntil_rpc")?),
            400 => Self::DemuxerStreamInitializeCallback(value.as_message("demuxerstream_initializecb_rpc")?),
            401 => Self::DemuxerStreamReadUntilCallback(value.as_message("demuxerstream_readuntilcb_rpc")?),
            102 | 202 | 500..=506 | 600..=603 => Self::Other {
                field: number,
                message: pb::raw_field(value, "rpc")?,
            },
            _ => return Ok(None),
        }))
    }
}

/// Media remoting RPC (`media.remoting.pb.RpcMessage`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RpcMessage {
    /// Handle of the object the call is addressed to.
    pub handle: Option<i32>,
    pub proc: Option<RpcProc>,
    pub value: Option<RpcValue>,
}

impl RpcMessage {
    pub fn new(handle: i32, proc: RpcProc, value: Option<RpcValue>) -> Self {
        Self {
            handle: Some(handle),
            proc: Some(proc),
            value,
        }
    }
}

impl Message for RpcMessage {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.handle);
        w.int32(2, self.proc.map(|v| v.0));
        if let Some(value) = &self.value {
            value.write(w);
        }
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.handle = Some(value.as_i32("handle")?),
            2 => self.proc = Some(RpcProc(value.as_i32("proc")?)),
            _ => {
                if let Some(member) = RpcValue::read(number, value)? {
                    // As in protobuf, the last member of a `oneof` on the wire wins.
                    self.value = Some(member);
                }
            }
        }
        Ok(())
    }
}

impl_message_codec!(RpcMessage, "MMR_RPC_MESSAGE");

/// Description of one encoded media frame (`media.remoting.pb.DecoderBuffer`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecoderBuffer {
    pub timestamp_usec: Option<i64>,
    pub duration_usec: Option<i64>,
    pub is_key_frame: Option<bool>,
    /// `DecryptConfig` message, left undecoded.
    pub decrypt_config: Option<Vec<u8>>,
    pub front_discard_usec: Option<i64>,
    pub back_discard_usec: Option<i64>,
    /// Deprecated splice timestamp.
    pub splice_timestamp_usec: Option<i64>,
    pub side_data: Option<Vec<u8>>,
    /// End of stream.
    pub is_eos: Option<bool>,
}

impl Message for DecoderBuffer {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int64(1, self.timestamp_usec);
        w.int64(2, self.duration_usec);
        w.bool(3, self.is_key_frame);
        w.bytes(4, self.decrypt_config.as_deref());
        w.int64(5, self.front_discard_usec);
        w.int64(6, self.back_discard_usec);
        w.int64(7, self.splice_timestamp_usec);
        w.bytes(8, self.side_data.as_deref());
        w.bool(9, self.is_eos);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.timestamp_usec = Some(value.as_i64("timestamp_usec")?),
            2 => self.duration_usec = Some(value.as_i64("duration_usec")?),
            3 => self.is_key_frame = Some(value.as_bool("is_key_frame")?),
            4 => self.decrypt_config = Some(pb::raw_field(value, "decrypt_config")?),
            5 => self.front_discard_usec = Some(value.as_i64("front_discard_usec")?),
            6 => self.back_discard_usec = Some(value.as_i64("back_discard_usec")?),
            7 => self.splice_timestamp_usec = Some(value.as_i64("splice_timestamp_usec")?),
            8 => self.side_data = Some(pb::raw_field(value, "side_data")?),
            9 => self.is_eos = Some(value.as_bool("is_eos")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(DecoderBuffer, "MMR_DECODER_BUFFER");

/// One media frame as carried in the `data` field of an `MSRDC_DATA` message.
///
/// Layout: an 8-bit payload version (0), the size of the [`DecoderBuffer`] message as a big-endian 16-bit value,
/// the message, the frame size as a big-endian 32-bit value, and the frame bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFrame {
    /// Payload version; Windows App writes 0 and ignores it on read.
    pub version: u8,
    pub buffer: DecoderBuffer,
    pub data: Vec<u8>,
}

impl MediaFrame {
    const NAME: &'static str = "MMR_MEDIA_FRAME";

    /// Smallest frame Windows App accepts.
    pub const MIN_SIZE: usize = 1 /* payload_version */ + 2 /* message_size */ + 4 /* frame_data_size */;

    pub fn new(buffer: DecoderBuffer, data: Vec<u8>) -> Self {
        Self {
            version: 0,
            buffer,
            data,
        }
    }
}

impl Encode for MediaFrame {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u8(self.version);
        dst.write_u16_be(cast_length!("message_size", self.buffer.encoded_len())?);
        self.buffer.write(&mut Writer::new(dst));
        dst.write_u32_be(cast_length!("frame_data_size", self.data.len())?);
        dst.write_slice(&self.data);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        1 // payload_version
            + 2 // message_size
            + self.buffer.encoded_len() // message
            + 4 // frame_data_size
            + self.data.len() // frame_data
    }
}

impl<'de> ironrdp_core::Decode<'de> for MediaFrame {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        ensure_size!(ctx: Self::NAME, in: src, size: Self::MIN_SIZE);
        let version = src.read_u8();
        let message_size = usize::from(src.read_u16_be());
        ensure_size!(ctx: Self::NAME, in: src, size: message_size + 4 /* frame_data_size */);
        let base = src.pos();
        let buffer = DecoderBuffer::decode_at(src.read_slice(message_size), base)?;
        let data_size = usize::try_from(src.read_u32_be())
            .map_err(|_| invalid_field_err!(Self::NAME, "frame_data_size", "too large", in: src))?;
        ensure_size!(ctx: Self::NAME, in: src, size: data_size);
        let data = src.read_slice(data_size).to_vec();
        Ok(Self { version, buffer, data })
    }
}
