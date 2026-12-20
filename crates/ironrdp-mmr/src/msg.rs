//! Channel messages (`msrdc.media.remoting.pb`).
//!
//! Every message on the channel is an [`MmrMessage`].
//! Field names are IronRDP's: the protobuf-lite classes in Windows App carry no field names.
//! Fields whose meaning was not recovered are named after their field number.
//! See [`PROTOCOL.md`] for the layouts and the client behavior.
//!
//! [`PROTOCOL.md`]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-mmr/PROTOCOL.md#messages

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::DecodeResult;
use ironrdp_dvc::DvcEncode;

use crate::pb::{self, Message, WireValue, Writer, impl_message_codec};
use crate::remoting::{AudioCodec, Rect, RpcMessage, VideoCodec};
use crate::webrtc::WebRtcControl;

/// What an [`MmrMessage`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MessageType(pub i32);

impl MessageType {
    pub const NONE: Self = Self(0);
    /// A media remoting RPC for the source named by the message id.
    pub const CAST_RPC: Self = Self(1);
    /// A control message.
    pub const MSRDC_RPC: Self = Self(2);
    /// A media frame for the source named by the message id.
    pub const MSRDC_DATA: Self = Self(3);
    /// A WebRTC redirection message for the object named by the message id.
    pub const MSRDC_WEBRTC_RPC: Self = Self(4);
}

/// Message on the channel (`MsRdcMmrRpcMessage`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MmrMessage {
    /// Source id for media messages; WebRTC object id for WebRTC messages.
    pub id: Option<u32>,
    pub message_type: Option<MessageType>,
    pub rpc: Option<RpcMessage>,
    pub control: Option<Control>,
    /// For `MSRDC_DATA`: the stream the frame belongs to.
    ///
    /// When the server's sink-init parameters set [`SinkInitParams::stream_is_demuxer_handle`] this is the remote
    /// demuxer handle; otherwise it is the stream's index in the renderer (audio first, when present).
    pub stream: Option<u32>,
    /// For `MSRDC_DATA`: a [`MediaFrame`](crate::remoting::MediaFrame).
    pub data: Option<Vec<u8>>,
    pub webrtc: Option<WebRtcControl>,
}

impl MmrMessage {
    /// Creates a control message.
    pub fn control(control: Control) -> Self {
        Self {
            message_type: Some(MessageType::MSRDC_RPC),
            control: Some(control),
            ..Self::default()
        }
    }

    /// Creates a media remoting RPC for a source.
    pub fn cast_rpc(source_id: u32, rpc: RpcMessage) -> Self {
        Self {
            id: Some(source_id),
            message_type: Some(MessageType::CAST_RPC),
            rpc: Some(rpc),
            ..Self::default()
        }
    }

    /// Creates a WebRTC message for an object.
    pub fn webrtc(object_id: u32, webrtc: WebRtcControl) -> Self {
        Self {
            id: Some(object_id),
            message_type: Some(MessageType::MSRDC_WEBRTC_RPC),
            webrtc: Some(webrtc),
            ..Self::default()
        }
    }
}

impl Message for MmrMessage {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.uint32(1, self.id);
        w.int32(2, self.message_type.map(|v| v.0));
        w.message(3, self.rpc.as_ref());
        w.message(4, self.control.as_ref());
        w.uint32(5, self.stream);
        w.bytes(6, self.data.as_deref());
        w.message(7, self.webrtc.as_ref());
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.id = Some(value.as_u32("id")?),
            2 => self.message_type = Some(MessageType(value.as_i32("type")?)),
            3 => self.rpc = Some(value.as_message("rpc")?),
            4 => self.control = Some(value.as_message("control")?),
            5 => self.stream = Some(value.as_u32("stream")?),
            6 => self.data = Some(pb::raw_field(value, "data")?),
            7 => self.webrtc = Some(value.as_message("webrtc")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(MmrMessage, "MMR_MESSAGE");

impl DvcEncode for MmrMessage {}

/// Kind of control message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ControlType(pub i32);

impl ControlType {
    /// Server to client: start of the session.
    pub const SINK_INIT: Self = Self(0);
    /// Client to server: answer to `SINK_INIT`, with the client's capabilities.
    pub const SINK_INIT_CB: Self = Self(1);
    /// Server to client: a new media source, named by the message id.
    pub const SOURCE_INIT: Self = Self(2);
    /// Server to client: binds a renderer to a layer group.
    pub const SET_RENDERER_MAPPING: Self = Self(3);
    /// Server to client: places a layer group (the video overlay).
    pub const CONFIGURE_LAYER_GROUP: Self = Self(4);
    /// Server to client: removes a layer group.
    pub const DESTROY_LAYER_GROUP: Self = Self(5);
    /// Client to server: a renderer failed.
    pub const ON_SINK_ERROR: Self = Self(6);
    /// Client to server: playback statistics.
    pub const ON_SINK_EXTENDED_STATS: Self = Self(7);
    pub const ON_SINK_ASSERT_FAILURE: Self = Self(8);
    pub const SINK_START_FULL_TRACING: Self = Self(9);
    pub const SINK_STOP_FULL_TRACING: Self = Self(10);
    pub const SINK_STOP_FULL_TRACING_RESULT: Self = Self(11);
    pub const ON_SINK_DIAGNOSTIC_INFO: Self = Self(12);
    pub const DEVICE_PRIVACY_STATUS: Self = Self(13);
    pub const SINK_INIT_DOUBLE_HOP: Self = Self(14);
    pub const SINK_INIT_DOUBLE_HOP_CB: Self = Self(15);
}

/// Status Windows App puts in `SINK_INIT_CB` when the server's host version is not supported.
pub const STATUS_UNSUPPORTED_HOST: i32 = i32::from_ne_bytes(0x8376_0005u32.to_ne_bytes());

/// Member of the control message's `oneof`.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlPayload {
    /// Field 3: the host version in `SINK_INIT`, the mapping id in `SET_RENDERER_MAPPING`.
    Value(i64),
    /// Field 4.
    Capabilities(Capabilities),
    /// Field 5.
    LayerGroup(LayerGroupParameters),
    /// Field 7.
    ExtendedStatistics(ExtendedPipelineStatistics),
    /// Field 8: `AssertionFailure` (uint32, two strings, int64), left undecoded: the meaning of its fields was not
    /// recovered.
    AssertionFailure(Vec<u8>),
    /// Field 11.
    Tracing(SinkTracingParams),
    /// Field 12: `DiagnosticInfo` (two strings, int32, two int64), left undecoded: the meaning of its fields was
    /// not recovered.
    DiagnosticInfo(Vec<u8>),
    /// Field 13: `DevicePrivacyStatus` (two bools), left undecoded: the meaning of its fields was not recovered.
    DevicePrivacyStatus(Vec<u8>),
}

/// Control message (`MsRdcMmrControl`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Control {
    pub control_type: Option<ControlType>,
    /// Status in `SINK_INIT_CB` (0 or [`STATUS_UNSUPPORTED_HOST`]); error code in `ON_SINK_ERROR`.
    pub status: Option<i32>,
    pub payload: Option<ControlPayload>,
    /// Field 6: the renderer id in `SET_RENDERER_MAPPING` (low 32 bits), the mapping id in
    /// `CONFIGURE_LAYER_GROUP` and `DESTROY_LAYER_GROUP`.
    pub target: Option<i64>,
    pub sink_init: Option<SinkInitParams>,
}

impl Control {
    pub fn new(control_type: ControlType) -> Self {
        Self {
            control_type: Some(control_type),
            ..Self::default()
        }
    }
}

impl Message for Control {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(1, self.control_type.map(|v| v.0));
        w.int32(2, self.status);
        match &self.payload {
            Some(ControlPayload::Value(v)) => w.int64(3, Some(*v)),
            Some(ControlPayload::Capabilities(v)) => w.message(4, Some(v)),
            Some(ControlPayload::LayerGroup(v)) => w.message(5, Some(v)),
            _ => {}
        }
        w.int64(6, self.target);
        match &self.payload {
            Some(ControlPayload::ExtendedStatistics(v)) => w.message(7, Some(v)),
            Some(ControlPayload::AssertionFailure(v)) => w.bytes(8, Some(v)),
            _ => {}
        }
        w.message(9, self.sink_init.as_ref());
        match &self.payload {
            Some(ControlPayload::Tracing(v)) => w.message(11, Some(v)),
            Some(ControlPayload::DiagnosticInfo(v)) => w.bytes(12, Some(v)),
            Some(ControlPayload::DevicePrivacyStatus(v)) => w.bytes(13, Some(v)),
            _ => {}
        }
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.control_type = Some(ControlType(value.as_i32("type")?)),
            2 => self.status = Some(value.as_i32("status")?),
            3 => self.payload = Some(ControlPayload::Value(value.as_i64("value")?)),
            4 => self.payload = Some(ControlPayload::Capabilities(value.as_message("capabilities")?)),
            5 => self.payload = Some(ControlPayload::LayerGroup(value.as_message("layer_group")?)),
            6 => self.target = Some(value.as_i64("target")?),
            7 => self.payload = Some(ControlPayload::ExtendedStatistics(value.as_message("statistics")?)),
            8 => self.payload = Some(ControlPayload::AssertionFailure(pb::raw_field(value, "assertion")?)),
            9 => self.sink_init = Some(value.as_message("sink_init")?),
            11 => self.payload = Some(ControlPayload::Tracing(value.as_message("tracing")?)),
            12 => self.payload = Some(ControlPayload::DiagnosticInfo(pb::raw_field(value, "diagnostic")?)),
            13 => self.payload = Some(ControlPayload::DevicePrivacyStatus(pb::raw_field(value, "privacy")?)),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(Control, "MMR_CONTROL");

/// Repeated group entry of [`Capabilities::audio_codecs`] (group 1, codec in field 2).
#[derive(Default)]
struct AudioCodecEntry(Option<AudioCodec>);

impl Message for AudioCodecEntry {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(2, self.0.map(|v| v.0));
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        if number == 2 {
            self.0 = Some(AudioCodec(value.as_i32("audio_codec")?));
        }
        Ok(())
    }
}

/// Repeated group entry of [`Capabilities::video_codecs`] (group 3, codec in field 4).
#[derive(Default)]
struct VideoCodecEntry(Option<VideoCodec>);

impl Message for VideoCodecEntry {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.int32(4, self.0.map(|v| v.0));
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        if number == 4 {
            self.0 = Some(VideoCodec(value.as_i32("video_codec")?));
        }
        Ok(())
    }
}

/// Client capabilities, sent in `SINK_INIT_CB` (`MsRdcCapabilities`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// Field 1, a repeated group; Windows App sends the codecs its platform decodes, limited to 1 through 17.
    ///
    /// A group entry without a codec is dropped on decode.
    pub audio_codecs: Vec<AudioCodec>,
    /// Field 3, a repeated group; Windows App sends the codecs its platform decodes, limited to 1 through 10.
    pub video_codecs: Vec<VideoCodec>,
    /// Field 5: a flag Windows App takes from its media capabilities object; its meaning was not recovered.
    pub field_5: Option<bool>,
    /// Field 6: plugin version, such as `1.0.2610.26004`.
    pub client_version: Option<String>,
    /// Field 7: the RDP client's activity id, as a GUID string.
    pub activity_id: Option<String>,
    /// Field 8: occlusion support version (the `OcclusionVersion` registry value, or 0).
    pub occlusion_version: Option<u32>,
    /// Field 9: a value Windows App takes from its WebRTC manager; its meaning was not recovered.
    pub field_9: Option<u32>,
    /// Field 10: Windows App sends 1; its meaning was not recovered.
    pub field_10: Option<u32>,
    /// Field 11: WebRTC redirection is allowed on all sites.
    pub webrtc_all_sites: Option<bool>,
    /// Field 12.
    pub os_name: Option<String>,
    /// Field 13.
    pub os_version: Option<String>,
    /// Field 14.
    pub app_name: Option<String>,
    /// Field 15.
    pub app_version: Option<String>,
    /// Field 16.
    pub screen_width: Option<u32>,
    /// Field 17.
    pub screen_height: Option<u32>,
    /// Field 18: WebRTC stack version string.
    pub webrtc_version: Option<String>,
    /// Field 19: double-hop redirection is enabled.
    pub double_hop: Option<bool>,
    /// Field 20: Windows App sends `true`; its meaning was not recovered.
    pub field_20: Option<bool>,
}

impl Message for Capabilities {
    fn write(&self, w: &mut Writer<'_, '_>) {
        for codec in &self.audio_codecs {
            w.group(1, &AudioCodecEntry(Some(*codec)));
        }
        for codec in &self.video_codecs {
            w.group(3, &VideoCodecEntry(Some(*codec)));
        }
        w.bool(5, self.field_5);
        w.string(6, self.client_version.as_deref());
        w.string(7, self.activity_id.as_deref());
        w.uint32(8, self.occlusion_version);
        w.uint32(9, self.field_9);
        w.uint32(10, self.field_10);
        w.bool(11, self.webrtc_all_sites);
        w.string(12, self.os_name.as_deref());
        w.string(13, self.os_version.as_deref());
        w.string(14, self.app_name.as_deref());
        w.string(15, self.app_version.as_deref());
        w.uint32(16, self.screen_width);
        w.uint32(17, self.screen_height);
        w.string(18, self.webrtc_version.as_deref());
        w.bool(19, self.double_hop);
        w.bool(20, self.field_20);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self
                .audio_codecs
                .extend(value.as_group::<AudioCodecEntry>("supported_audio_codecs")?.0),
            3 => self
                .video_codecs
                .extend(value.as_group::<VideoCodecEntry>("supported_video_codecs")?.0),
            5 => self.field_5 = Some(value.as_bool("field_5")?),
            6 => self.client_version = Some(value.as_string("client_version")?),
            7 => self.activity_id = Some(value.as_string("activity_id")?),
            8 => self.occlusion_version = Some(value.as_u32("occlusion_version")?),
            9 => self.field_9 = Some(value.as_u32("field_9")?),
            10 => self.field_10 = Some(value.as_u32("field_10")?),
            11 => self.webrtc_all_sites = Some(value.as_bool("webrtc_all_sites")?),
            12 => self.os_name = Some(value.as_string("os_name")?),
            13 => self.os_version = Some(value.as_string("os_version")?),
            14 => self.app_name = Some(value.as_string("app_name")?),
            15 => self.app_version = Some(value.as_string("app_version")?),
            16 => self.screen_width = Some(value.as_u32("screen_width")?),
            17 => self.screen_height = Some(value.as_u32("screen_height")?),
            18 => self.webrtc_version = Some(value.as_string("webrtc_version")?),
            19 => self.double_hop = Some(value.as_bool("double_hop")?),
            20 => self.field_20 = Some(value.as_bool("field_20")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(Capabilities, "MMR_CAPABILITIES");

/// Server parameters carried by `SINK_INIT` (`SinkInitParams`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SinkInitParams {
    /// Field 1: the host's occlusion support version.
    pub occlusion_version: Option<u32>,
    /// Field 2: a value Windows App passes to its WebRTC manager; its meaning was not recovered.
    pub field_2: Option<u32>,
    /// Field 3: WebRTC redirection is enabled by feature flag rather than by the client's `EnableWebRTCRedirect`
    /// registry value.
    pub webrtc_feature_gated: Option<bool>,
    /// Field 4: the `stream` field of `MSRDC_DATA` messages holds the remote demuxer handle.
    pub stream_is_demuxer_handle: Option<bool>,
}

impl Message for SinkInitParams {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.uint32(1, self.occlusion_version);
        w.uint32(2, self.field_2);
        w.bool(3, self.webrtc_feature_gated);
        w.bool(4, self.stream_is_demuxer_handle);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.occlusion_version = Some(value.as_u32("occlusion_version")?),
            2 => self.field_2 = Some(value.as_u32("field_2")?),
            3 => self.webrtc_feature_gated = Some(value.as_bool("webrtc_feature_gated")?),
            4 => self.stream_is_demuxer_handle = Some(value.as_bool("stream_is_demuxer_handle")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(SinkInitParams, "MMR_SINK_INIT_PARAMS");

/// Placement of a layer group: the video overlay (`LayerGroupParameters`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayerGroupParameters {
    /// Field 1: the overlay rectangle.
    pub rect: Option<Rect>,
    /// Field 2: a value Windows App passes to its compositor; its meaning was not recovered.
    pub field_2: Option<i32>,
    /// Field 3: a flag Windows App passes to its compositor; its meaning was not recovered.
    pub field_3: Option<bool>,
}

impl Message for LayerGroupParameters {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.message(1, self.rect.as_ref());
        w.int32(2, self.field_2);
        w.bool(3, self.field_3);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.rect = Some(value.as_message("rect")?),
            2 => self.field_2 = Some(value.as_i32("field_2")?),
            3 => self.field_3 = Some(value.as_bool("field_3")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(LayerGroupParameters, "MMR_LAYER_GROUP_PARAMETERS");

/// Playback statistics sent with `ON_SINK_EXTENDED_STATS` (`ExtendedPipelineStatistics`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExtendedPipelineStatistics {
    pub frames_rendered: Option<u32>,
    pub frames_dropped: Option<u32>,
    pub frames_per_second: Option<f32>,
    pub playback_jitter: Option<f64>,
    pub frames_corrupted: Option<u32>,
    pub total_frame_delay: Option<f64>,
}

impl Message for ExtendedPipelineStatistics {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.uint32(1, self.frames_rendered);
        w.uint32(2, self.frames_dropped);
        w.float(3, self.frames_per_second);
        w.double(4, self.playback_jitter);
        w.uint32(5, self.frames_corrupted);
        w.double(6, self.total_frame_delay);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.frames_rendered = Some(value.as_u32("frames_rendered")?),
            2 => self.frames_dropped = Some(value.as_u32("frames_dropped")?),
            3 => self.frames_per_second = Some(value.as_f32("frames_per_second")?),
            4 => self.playback_jitter = Some(value.as_f64("playback_jitter")?),
            5 => self.frames_corrupted = Some(value.as_u32("frames_corrupted")?),
            6 => self.total_frame_delay = Some(value.as_f64("total_frame_delay")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(ExtendedPipelineStatistics, "MMR_EXTENDED_PIPELINE_STATISTICS");

/// One chunk of the client's trace log, sent with `SINK_STOP_FULL_TRACING_RESULT` (`SinkTracingParams`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SinkTracingParams {
    pub log: Option<String>,
    /// Set on the last chunk.
    pub last: Option<bool>,
}

impl Message for SinkTracingParams {
    fn write(&self, w: &mut Writer<'_, '_>) {
        w.string(1, self.log.as_deref());
        w.bool(2, self.last);
    }

    fn read_field(&mut self, number: u32, value: WireValue<'_>) -> DecodeResult<()> {
        match number {
            1 => self.log = Some(value.as_string("log")?),
            2 => self.last = Some(value.as_bool("last")?),
            _ => {}
        }
        Ok(())
    }
}

impl_message_codec!(SinkTracingParams, "MMR_SINK_TRACING_PARAMS");
