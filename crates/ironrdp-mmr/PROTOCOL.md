# Multimedia redirection channel

This document describes the Azure Virtual Desktop multimedia redirection (MMR) channel, following the Windows App 2.0.1747.0 client, whose `MsMmrDVCPlugin.dll` (plugin version 1.0.2610.26004) implements it.
No public specification exists.
Statements marked *IronRDP* describe this crate's choices where the client's behavior is not known or not followed.

Multimedia redirection moves browser media playback, and WebRTC calls, from the session to the client.
A browser extension in the session intercepts `<video>` and `<audio>` playback and WebRTC objects; the session side sends the demuxed media and the WebRTC calls over the channel, and the client decodes, renders and places the video in an overlay over the remote desktop.

## Loading

`MsMmrDVCPlugin.dll` is a dynamic virtual channel plugin: its only export is `VirtualChannelGetInstance`, and its `IWTSPlugin::Initialize` creates a listener for one channel:

```text
com.microsoft.rdc.dvc.mmr.1
```

Each connection of the channel gets a message handler of its own from `MainMessageHandlerFactory` (`MsMmrVirtualChannel::OnNewChannelConnection` at `0x18000F2F0`; addresses here are in `MsMmrDVCPlugin.dll` 1.0.2610.26004, image base `0x180000000`), which owns the connection's sources, renderers and composition handler; the connections share only the factory of the video frame sinks.

*IronRDP:* each opening of the channel gets a handler of its own from `MmrHandlers`, with its own renderers, mappings and layer groups, and the session loop polls every open one.

The Windows App RDP client (`msrdc.exe`) loads it from its built-in table of optional add-ins under the name `Multimedia Remoter`, next to `WebRTC Redirector` (`MsRdcWebRTCAddIn.dll`), `VDI Plugin 2.0` (`MsTeamsPluginAvd.dll`) and `ACS Calling Redirector` (`CallRemoting.dll`).
The plugin reads its settings from `Software\Microsoft\Terminal Server Client\Default\AddIns\MMR` (`EnableDoubleHopScenario`, `OcclusionVersion`), and asks the host client for its activity id through the RDP client data service.

## Framing

The channel carries a byte stream.
Each message is a protobuf message preceded by its length as a protobuf varint.
The client writes the length prefix and the message as two separate channel writes, and reads the stream without regard to where the server's writes begin and end.

The client rejects a length prefix of 8 bytes or more and a zero-length message.

*IronRDP:* the decoder also rejects a message larger than 64 MiB, and after a framing error it drops the rest of the channel's data until the channel reopens.
DRDYNVC refuses a channel write larger than that message with its longest prefix before reassembling it.

## Messages

The messages are proto2 messages, compiled as protobuf-lite: the binary carries field numbers and types but no field names.
The names below are IronRDP's; message names and the enum value names come from the binary.
Enum fields are closed proto2 enums; the crate keeps any value it reads.

### MsRdcMmrRpcMessage

Every message on the channel is a `msrdc.media.remoting.pb.MsRdcMmrRpcMessage`:

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | uint32 | id | Source id for media messages; WebRTC object id for WebRTC messages. |
| 2 | enum | type | `NONE` 0, `CAST_RPC` 1, `MSRDC_RPC` 2, `MSRDC_DATA` 3, `MSRDC_WEBRTC_RPC` 4. |
| 3 | `media.remoting.pb.RpcMessage` | rpc | Media remoting RPC, for `CAST_RPC`. |
| 4 | `MsRdcMmrControl` | control | Control message, for `MSRDC_RPC`. |
| 5 | uint32 | stream | Stream of a media frame, for `MSRDC_DATA`. |
| 6 | bytes | data | Media frame, for `MSRDC_DATA`. |
| 7 | `MsRdcMmrWebRtcControl` | webrtc | WebRTC message, for `MSRDC_WEBRTC_RPC`. |

The client routes `CAST_RPC` and `MSRDC_DATA` messages to the source named by the id, `MSRDC_RPC` messages to its control handler, and `MSRDC_WEBRTC_RPC` messages to its WebRTC handler.
Messages the client sends on behalf of a source carry the source id; its answer to `SINK_INIT` carries none.

The `stream` field holds the remote demuxer handle when the server's `SinkInitParams` field 4 is set, and otherwise the stream's index among the renderer's streams: 0 for the first of audio and video, 1 for the second.

### MsRdcMmrControl

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | enum | type | Control type, below. |
| 2 | int32 | status | `SINK_INIT_CB`: 0, or `0x83760005` when the host is not supported. `ON_SINK_ERROR`: error code. |
| 3 | int64 (oneof) | value | `SINK_INIT`: host version. `SET_RENDERER_MAPPING`: mapping id. |
| 4 | `MsRdcCapabilities` (oneof) | capabilities | `SINK_INIT_CB`. |
| 5 | `LayerGroupParameters` (oneof) | layer_group | `CONFIGURE_LAYER_GROUP`. |
| 6 | int64 | target | `SET_RENDERER_MAPPING`: renderer id (the client keeps the low 32 bits). `CONFIGURE_LAYER_GROUP`, `DESTROY_LAYER_GROUP`: mapping id. |
| 7 | `ExtendedPipelineStatistics` (oneof) | statistics | `ON_SINK_EXTENDED_STATS`. |
| 8 | `AssertionFailure` (oneof) | | `ON_SINK_ASSERT_FAILURE`. |
| 9 | `SinkInitParams` | sink_init | `SINK_INIT`. |
| 11 | `SinkTracingParams` (oneof) | tracing | `SINK_STOP_FULL_TRACING_RESULT`. |
| 12 | `DiagnosticInfo` (oneof) | | `ON_SINK_DIAGNOSTIC_INFO`. |
| 13 | `DevicePrivacyStatus` (oneof) | | `DEVICE_PRIVACY_STATUS`. |

Control types:

| Value | Name | Direction |
|---|---|---|
| 0 | `SINK_INIT` | server to client |
| 1 | `SINK_INIT_CB` | client to server |
| 2 | `SOURCE_INIT` | server to client |
| 3 | `SET_RENDERER_MAPPING` | server to client |
| 4 | `CONFIGURE_LAYER_GROUP` | server to client |
| 5 | `DESTROY_LAYER_GROUP` | server to client |
| 6 | `ON_SINK_ERROR` | client to server |
| 7 | `ON_SINK_EXTENDED_STATS` | client to server |
| 8 | `ON_SINK_ASSERT_FAILURE` | client to server |
| 9 | `SINK_START_FULL_TRACING` | server to client |
| 10 | `SINK_STOP_FULL_TRACING` | server to client |
| 11 | `SINK_STOP_FULL_TRACING_RESULT` | client to server |
| 12 | `ON_SINK_DIAGNOSTIC_INFO` | client to server |
| 13 | `DEVICE_PRIVACY_STATUS` | |
| 14 | `SINK_INIT_DOUBLE_HOP` | |
| 15 | `SINK_INIT_DOUBLE_HOP_CB` | |

`AssertionFailure` (uint32, string, string, int64), `DiagnosticInfo` (string, string, int32, int64, int64) and `DevicePrivacyStatus` (bool, bool) are known by type only; the crate keeps them as raw bytes.

### MsRdcCapabilities

The client's capabilities, sent in `SINK_INIT_CB`:

| Field | Type | Name | Windows App value |
|---|---|---|---|
| 1 | repeated group, codec in field 2 | audio_codecs | Audio codecs the platform decodes, limited to 1 through 17. |
| 3 | repeated group, codec in field 4 | video_codecs | Video codecs the platform decodes, limited to 1 through 10. |
| 5 | bool | field_5 | A flag from the client's media capabilities object; meaning not recovered. |
| 6 | string | client_version | `1.0.2610.26004` |
| 7 | string | activity_id | The RDP client's activity id, a GUID string. |
| 8 | uint32 | occlusion_version | The `OcclusionVersion` registry value, or 0. |
| 9 | uint32 | field_9 | A value from the client's WebRTC manager; meaning not recovered. |
| 10 | uint32 | field_10 | 1; meaning not recovered. |
| 11 | bool | webrtc_all_sites | WebRTC redirection allowed on all sites (`AllowWebRTCRedirectAllSites`, `AllowCallRedirectionAllSites`). |
| 12 | string | os_name | Client OS name. |
| 13 | string | os_version | Client OS version. |
| 14 | string | app_name | Client application name. |
| 15 | string | app_version | Client application version. |
| 16 | uint32 | screen_width | Client screen width. |
| 17 | uint32 | screen_height | Client screen height. |
| 18 | string | webrtc_version | WebRTC stack version, such as `M133 (02.10.25) (cd3e295) (3.0.2304.04002)`. |
| 19 | bool | double_hop | Double-hop redirection enabled. |
| 20 | bool | field_20 | `true`; meaning not recovered. |

The groups are proto2 groups: `Supported_audio_codecs` and `Supported_video_codecs`.

### SinkInitParams

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | uint32 | occlusion_version | The host's occlusion support version. |
| 2 | uint32 | field_2 | Passed to the client's WebRTC manager; meaning not recovered. |
| 3 | bool | webrtc_feature_gated | WebRTC redirection is enabled by feature flag instead of the client's `EnableWebRTCRedirect` registry value. |
| 4 | bool | stream_is_demuxer_handle | The `stream` field of `MSRDC_DATA` holds the remote demuxer handle. |

### LayerGroupParameters

The placement of the overlay that shows a renderer's video:

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | `media.remoting.pb.Rect` | rect | Overlay rectangle. |
| 2 | int32 | field_2 | Passed to the client's compositor; meaning not recovered. |
| 3 | bool | field_3 | Passed to the client's compositor; meaning not recovered. |

### ExtendedPipelineStatistics

| Field | Type | Name |
|---|---|---|
| 1 | uint32 | frames_rendered |
| 2 | uint32 | frames_dropped |
| 3 | float | frames_per_second |
| 4 | double | playback_jitter |
| 5 | uint32 | frames_corrupted |
| 6 | double | total_frame_delay |

### SinkTracingParams

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | string | log | A chunk of the client's trace log, about 256 KiB. |
| 2 | bool | last | Set on the last chunk. |

## Media remoting

`media.remoting.pb.RpcMessage` is the Chromium media remoting RPC, as published in the Open Screen `cast/streaming/remoting.proto`; the field names below come from that file.

| Field | Type | Name |
|---|---|---|
| 1 | int32 | handle |
| 2 | enum | proc |
| 3 | int32 (oneof) | integer_value |
| 4 | int64 (oneof) | integer64_value |
| 5 | double (oneof) | double_value |
| 6 | bool (oneof) | boolean_value |
| 7 | string (oneof) | string_value |
| 100 | `RendererInitialize` (oneof) | renderer_initialize_rpc |
| 101 | `RendererFlushUntil` (oneof) | renderer_flushuntil_rpc |
| 102 | `RendererSetCdm` (oneof) | |
| 200 | `RendererClientOnTimeUpdate` (oneof) | rendererclient_ontimeupdate_rpc |
| 201 | `Size` (oneof) | rendererclient_onvideonatualsizechange_rpc |
| 202 | `PipelineStatistics` (oneof) | rendererclient_onstatisticsupdate_rpc |
| 203 | `RendererClientOnBufferingStateChange` (oneof) | rendererclient_onbufferingstatechange_rpc |
| 204 | `RendererClientOnAudioConfigChange` (oneof) | rendererclient_onaudioconfigchange_rpc |
| 205 | `RendererClientOnVideoConfigChange` (oneof) | rendererclient_onvideoconfigchange_rpc |
| 300 | `DemuxerStreamReadUntil` (oneof) | demuxerstream_readuntil_rpc |
| 400 | `DemuxerStreamInitializeCallback` (oneof) | demuxerstream_initializecb_rpc |
| 401 | `DemuxerStreamReadUntilCallback` (oneof) | demuxerstream_readuntilcb_rpc |
| 500 to 506, 600 to 603 | CDM messages (oneof) | |

The crate leaves 102, 202 and the CDM messages undecoded: the client does not support encrypted media.

Procedures (`RpcProc`) in this binary; `RPC_R_SETLOOP` and `RPC_RC_ONSEEKED` are Windows App additions:

| Value | Name | Value | Name |
|---|---|---|---|
| 0 | `RPC_INTERNAL` | 2003 | `RPC_RC_ONERROR` |
| 1 | `RPC_ACQUIRE_RENDERER` | 2004 | `RPC_RC_ONVIDEONATURALSIZECHANGE` |
| 2 | `RPC_ACQUIRE_RENDERER_DONE` | 2005 | `RPC_RC_ONVIDEOOPACITYCHANGE` |
| 3 | `RPC_ACQUIRE_CDM` | 2006 | `RPC_RC_ONSTATISTICSUPDATE` |
| 4 | `RPC_ACQUIRE_CDM_DONE` | 2007 | `RPC_RC_ONWAITINGFORDECRYPTIONKEY` |
| 1000 | `RPC_R_INITIALIZE` | 2008 | `RPC_RC_ONDURATIONCHANGE` |
| 1001 | `RPC_R_FLUSHUNTIL` | 2009 | `RPC_RC_ONAUDIOCONFIGCHANGE` |
| 1002 | `RPC_R_STARTPLAYINGFROM` | 2010 | `RPC_RC_ONVIDEOCONFIGCHANGE` |
| 1003 | `RPC_R_SETPLAYBACKRATE` | 2011 | `RPC_RC_ONSEEKED` |
| 1004 | `RPC_R_SETVOLUME` | 3000 | `RPC_DS_INITIALIZE` |
| 1005 | `RPC_R_SETCDM` | 3001 | `RPC_DS_READUNTIL` |
| 1006 | `RPC_R_SETLOOP` | 3002 | `RPC_DS_ENABLEBITSTREAMCONVERTER` |
| 1100 | `RPC_R_INITIALIZE_CALLBACK` | 3100 | `RPC_DS_INITIALIZE_CALLBACK` |
| 1101 | `RPC_R_FLUSHUNTIL_CALLBACK` | 3101 | `RPC_DS_READUNTIL_CALLBACK` |
| 1102 | `RPC_R_SETCDM_CALLBACK` | 4000 to 4106 | CDM procedures |
| 2000 | `RPC_RC_ONTIMEUPDATE` | 5000 to 5003 | CDM client procedures |
| 2001 | `RPC_RC_ONBUFFERINGSTATECHANGE` | | |
| 2002 | `RPC_RC_ONENDED` | | |

The argument messages follow `remoting.proto`:

- `RendererInitialize`: `client_handle` 1, `audio_demuxer_handle` 2, `video_demuxer_handle` 3, `callback_handle` 4, all int32; -1 stands for no stream.
- `RendererFlushUntil`: `audio_count` 1 (uint32), `video_count` 2 (uint32), `callback_handle` 3 (int32).
- `RendererClientOnTimeUpdate`: `time_usec` 1, `max_time_usec` 2, both int64.
- `RendererClientOnBufferingStateChange`: `state` 1: `BUFFERING_HAVE_NOTHING` 0, `BUFFERING_HAVE_ENOUGH` 1.
- `RendererClientOnAudioConfigChange`, `RendererClientOnVideoConfigChange`: the configuration in field 1.
- `DemuxerStreamReadUntil`: `callback_handle` 1 (int32), `count` 2 (uint32).
- `DemuxerStreamInitializeCallback`: `type` 1 (int32), `audio_decoder_config` 2, `video_decoder_config` 3.
- `DemuxerStreamReadUntilCallback`: `status` 1 (`kOk` 0, `kAborted` 1, `kConfigChanged` 2, `kError` 3), `count` 2 (uint32), `audio_decoder_config` 3, `video_decoder_config` 4.
- `AudioDecoderConfig`: `codec` 1, `encryption_scheme` 2, `sample_format` 3, `channel_layout` 4, `samples_per_second` 5 (int32), `seek_preroll_usec` 6 (int64), `codec_delay` 7 (int32), `extra_data` 8 (bytes).
- `VideoDecoderConfig`: `codec` 1, `encryption_scheme` 2, `profile` 3, `format` 4, `color_space` 5, `coded_size` 6 (`Size`), `visible_rect` 7 (`Rect`), `natural_size` 8 (`Size`), `extra_data` 9 (bytes).
- `EncryptionScheme`: `mode` 1 (`CIPHER_MODE_UNENCRYPTED` 0, `CIPHER_MODE_AES_CTR` 1, `CIPHER_MODE_AES_CBC` 2), `encrypt_blocks` 2, `skip_blocks` 3 (uint32).
- `Size`: `width` 1, `height` 2, both int32.
- `Rect`: `x` 1, `y` 2, `width` 3, `height` 4, all int32.

Audio codecs: `kUnknownAudioCodec` 0, `kCodecAAC` 1, `kCodecMP3` 2, `kCodecPCM` 3, `kCodecVorbis` 4, `kCodecFLAC` 5, `kCodecAMR_NB` 6, `kCodecAMR_WB` 7, `kCodecPCM_MULAW` 8, `kCodecGSM_MS` 9, `kCodecPCM_S16BE` 10, `kCodecPCM_S24BE` 11, `kCodecOpus` 12, `kCodecEAC3` 13, `kCodecPCM_ALAW` 14, `kCodecALAC` 15, `kCodecAC3` 16, `kCodecMpegHAudio` 17.

Video codecs: `kUnknownVideoCodec` 0, `kCodecH264` 1, `kCodecVC1` 2, `kCodecMPEG2` 3, `kCodecMPEG4` 4, `kCodecTheora` 5, `kCodecVP8` 6, `kCodecVP9` 7, `kCodecHEVC` 8, `kCodecDolbyVision` 9, `kCodecAV1` 10.

The sample format, channel layout, video profile, pixel format and color space enums are Chromium's; the crate keeps their raw values.

### Media frames

The `data` field of an `MSRDC_DATA` message holds one frame:

| Size | Field |
|---|---|
| 1 | `payload_version`: 0. The client does not check it. |
| 2 | Size of the `DecoderBuffer` message, big-endian. |
| variable | `media.remoting.pb.DecoderBuffer`. |
| 4 | Size of the frame data, big-endian. |
| variable | Frame data. |

The client rejects a frame shorter than 7 bytes.

`DecoderBuffer`: `timestamp_usec` 1, `duration_usec` 2 (int64), `is_key_frame` 3 (bool), `decrypt_config` 4 (`DecryptConfig`, kept as raw bytes), `front_discard_usec` 5, `back_discard_usec` 6, `splice_timestamp_usec` 7 (deprecated) (int64), `side_data` 8 (bytes), `is_eos` 9 (bool).

## WebRTC redirection

WebRTC redirection shares the channel.
The session's browser extension mirrors its WebRTC objects on the client, which runs them on a local WebRTC stack.
Each message is an `MsRdcMmrWebRtcControl` in an `MSRDC_WEBRTC_RPC` message whose id names the object:

| Field | Type | Name | Meaning |
|---|---|---|---|
| 1 | enum | object_type | `MEDIA_DEVICES` 0, `AUDIO_ELEMENT` 1, `RTCPEERCONNECTION` 2, `MEDIA_STREAM_TRACK` 3, `RTCDATACHANNEL` 4, `VIDEO_ELEMENT` 5, `AUDIO_NODE` 6. |
| 2 | int64 | field_2 | Echoed unchanged in the client's answer; otherwise not recovered. |
| 3 | int32 | status | Status of an answer: 0 for success, negative for an error. |
| 4, 5, 6, 27, 30, 44 | enum (oneof) | method | The method, by object kind, below. |
| 26 | string | field_26 | Meaning not recovered. |
| 7 to 55 | (oneof) | payload | The method's arguments, below. |

Methods:

- Field 4, media devices: `CREATE_MEDIA_DEVICES` 0, `DEVICE_CHANGE_EVENT` 1, `GET_USER_MEDIA` 2, `GET_USER_MEDIA_CB` 3, `ENUMERATE_DEVICES` 4, `ENUMERATE_DEVICES_CB` 5.
- Field 5, media element: `CREATE_MEDIA_ELEMENT` 0, `PLAY` 1, `PLAY_CB` 2, `PAUSE` 3, `SET_ATTRIBUTE` 4, `SET_SINK_ID` 5, `SET_SINK_ID_CB` 6, `SET_AUDIO_TRACK` 7, `SET_VIDEO_TRACK` 8.
- Field 6, peer connection: `CREATE_RTCPEERCONNECTION` 0, `ON_RTCPEERCONNECTION_EVENT` 1, `VOID_RTCPEERCONNECTION_CALLBACK` 2, `SET_CONFIGURATION` 3, `CREATE_OFFER` 4, `CREATE_OFFER_CB` 5, `CREATE_ANSWER` 6, `CREATE_ANSWER_CB` 7, `SET_LOCAL_DESCRIPTION` 8, `SET_REMOTE_DESCRIPTION` 9, `RTCPEERCONNECTION_PROPERTY_CHANGE` 10, `CLOSE` 11, `ICE_CANDIDATE_EVENT` 12, `ADD_ICE_CANDIDATE` 13, `ADD_ICE_CANDIDATE_CB` 14, `ICE_CANDIDATE_ERROR_EVENT` 15, `ADD_TRACK` 16, `ADD_TRACK_CB` 17, `ON_TRACK_EVENT` 18, `SIGNALING_STATE_CHANGE_EVENT` 19, `GET_STATS` 20, `GET_STATS_CB` 21, `GET_CSRCS` 22, `GET_CSRCS_CB` 23, `GET_SSRCS` 24, `GET_SSRCS_CB` 25, `SET_STREAMS` 26, `SET_PARAMETERS` 27, `SET_PARAMETERS_CB` 28, `INITIALIZE_DATA_CHANNEL` 29, `ON_DATA_CHANNEL_EVENT` 30, `ADD_TRANSCEIVER` 31, `ADD_TRANSCEIVER_CB` 32, `REPLACE_TRACK` 33, `SET_TRANSCEIVER_DIRECTION` 34, `INSERT_DTMF` 35, `DTMF_TONE_CHANGE_EVENT` 36, `RTP_SENDER_STATE_UPDATE` 37, `REMOVE_TRACK_EVENT` 38, `RESTART_ICE` 39, `TRANSPORT_STATE_UPDATE` 40.
- Field 27, media stream track: `CREATE_MEDIA_STREAM_TRACK` 0, `MEDIA_STREAM_TRACK_ENABLED` 1, `MEDIA_STREAM_TRACK_DISABLED` 2, `MEDIA_STREAM_TRACK_STOP` 3, `ON_MEDIA_STREAM_TRACK_EVENT` 4, `MEDIA_STREAM_TRACK_APPLY_CONSTRAINTS` 5, `MEDIA_STREAM_TRACK_APPLY_CONSTRAINTS_CB` 6.
- Field 30, data channel: `CREATE_RTCDATACHANNEL` 0, `RTCDATACHANNEL_PROPERTY_CHANGE` 1, `ON_RTCDATACHANNEL_EVENT` 2, `RTCDATACHANNEL_SEND` 3, `RTCDATACHANNEL_CLOSE` 4, `GET_BUFFERED_AMOUNT` 5, `SET_BUFFERED_AMOUNT_LOW_THRESHOLD` 6.
- Field 44, audio node: `CREATE_AUDIO_NODE` 0, `CONNECT` 1, `CONNECT_CB` 2, `DISCONNECT` 3, `DISCONNECT_CB` 4, `SET_GAIN` 5, `SET_GAIN_CB` 6, `SET_ANALYSER_PROPERTIES` 7, `SET_ANALYSER_PROPERTIES_CB` 8, `GET_BYTE_FREQUENCY_DATA` 9 through `GET_FLOAT_TIME_DOMAIN_DATA_CB` 16.

Payloads: 7 `MediaDevicesConstraints`, 8 `MediaTrackInfo`, 9 `MediaTrackCreationInfo`, 10 `MediaDeviceInfos`, 11 `AttributeNameValuePair`, 12 `WebrtcErrorInfo`, 13 `RTCPeerConnectionConfiguration`, 14 `RTCOfferOptions`, 15 `RTCSessionDescription`, 16 `ICECandidateEvent`, 17 `ICECandidate`, 18 `ICECandidateErrorEvent`, 19 `RtpSendParameters`, 20 `TrackEvent`, 21 `SignalingState`, 22 `GetStatsRequest`, 23 `StatsReport`, 24 `RtpSenderState`, 25 `RtpSourcesStats`, 28 string, 29 `DataChannelInit`, 31 string, 32 double, 33 `DataChannelMessage`, 34 `AddTransceiverRequest`, 35 `AddTransceiverResponse`, 36 `ReplaceTrackRequest`, 37 `TransceiverDirection`, 38 `MediaStreamCreationInfo`, 39 uint32, 40 `DtmfRequest`, 41 `DtmfToneChangeEvent`, 42 `AllRtpSenderState`, 43 `SetTrackPayload`, 45 `AudioNodeCreationInfo`, 46 uint32, 47 `RemoveTrackEvent`, 48 `MediaDevicesStreamConstraints`, 49 `MediaTrackUpdatedInfo`, 50 double, 51 `AnalyserNodeProperties`, 52 uint32, 53 `AnalyserNodeByteArray`, 54 `AnalyserNodeFloatArray`, 55 `TransportStateUpdate`.

The payload messages' fields are known by number and type only; the crate keeps the message and string payloads as raw bytes with their field number.
The audio element's `SET_ATTRIBUTE` names the attribute in an `AttributeNameValuePair`: `autoplay`, `volume` (a double) or `srcObject`.

## Client behavior

### Session start

1. The server sends `SINK_INIT` with the host version in field 3 and `SinkInitParams`.
2. The client answers `SINK_INIT_CB` with status 0 and its `MsRdcCapabilities`, in an `MSRDC_RPC` message without an id.
3. The server announces each media source with `SOURCE_INIT`; the message id is the source id.

*IronRDP:* the status is always 0; the handler supplies the capabilities.

### Renderers and streams

1. The server sends `RPC_ACQUIRE_RENDERER` with the renderer's handle in `integer_value`.
   The client answers `RPC_ACQUIRE_RENDERER_DONE` with `handle` and `integer_value` both set to that handle: it uses the server's handle as its own.
   For a handle the source already has, the client logs "Renderer already exists", reports a failed check (`E_FAIL`) to the plugin's check handler, and carries on: it creates a new renderer message handler from the factory and stores it under the handle in place of the previous one (`SourceMessageHandler::HandleRendererAcquisition`, `0x18001BD20`).
   Whether that check handler returns was not traced.
   The new renderer message handler has no local renderer until its `RPC_R_INITIALIZE`.
2. The server sends `RPC_R_INITIALIZE` to the renderer handle.
   The client uses `audio_demuxer_handle` and `video_demuxer_handle`; it does not use `client_handle` or `callback_handle`.
   For each stream it sends `RPC_DS_INITIALIZE` with `handle` set to the stream's remote handle and `integer_value` set to its local handle.
3. The server answers each with `RPC_DS_INITIALIZE_CALLBACK`, addressed to the local handle, carrying the stream's configuration.
4. Once every stream reported, the client initializes its local renderer and sends `RPC_R_INITIALIZE_CALLBACK` with the result in `boolean_value`.

*IronRDP:* the local demuxer handle is the remote one.
No message removes a source or a renderer, so the processor keeps at most 64 sources and 8 renderers per source.
Past either limit, it forgets the source or the source's renderer created longest ago, and tells the handler which renderers it forgot.

Each `RPC_R_INITIALIZE` drops the renderer's demuxer streams, detaches the previous local renderer from its callbacks, and replaces it with a new one from the renderer factory (`RendererMessageHandler::HandleInitialization`, `0x180015AE0`).
The new local renderer (`media::RendererWin`) creates a new Media Foundation media engine with no creation flags and sets its source without playing it (`RendererWin::CreateMediaEngine`, `0x180099CA0`), so it starts paused at time 0, with the media engine's default rate and volume, unmuted and not looping.
The renderer's message handler keeps no position, rate, volume or loop setting, and applies none to the new renderer: it hands it only the new streams, its callback bridge, and the object the source gave it when the renderer was acquired (`RendererMessageHandler::CheckInitCompletion`, `0x1800170C0`; `SourceMessageHandler::HandleRendererAcquisition`, `0x18001BD20`).
`RPC_R_FLUSHUNTIL`, `RPC_R_STARTPLAYINGFROM`, `RPC_R_SETPLAYBACKRATE`, `RPC_R_SETVOLUME` and `RPC_R_SETLOOP` go to the current local renderer (`RendererWin::StartPlayingFrom` sets the time, then plays).
While the renderer has none, before its first `RPC_R_INITIALIZE` or after an initialization whose local renderer failed to initialize, the renderer's message handler drops them (`0x1800156B0`; `HandleFlushUntil`, `0x180016360`; `HandleStartPlayingFrom`, `0x180016780`; `CheckInitCompletion` releases a local renderer that failed).
It sends nothing in answer, not even `RPC_R_FLUSHUNTIL_CALLBACK`: the failure it returns goes back up to the transceiver that read the message, which ignores it (`RemoteTransceiver::ParseAndRouteMessage`, `0x180013ED0`; `LocalTransceiver::OnDataReceived`, `0x180020940`).
From `RPC_R_INITIALIZE` until its streams have reported, the requests go to the new local renderer before its media engine exists.

*IronRDP:* each initialization replaces the engine's renderer with a new one, paused at time 0, at rate 1 and full volume, unmuted, the defaults of the HTML media element the media engine implements.
It forgets whether playback started, the rate and volume the server set, and which streams ended, so `RPC_RC_ONENDED` is sent again once the new streams end.
It places the new renderer again from the renderer mappings and layer groups.
The processor tells the handler as soon as `RPC_R_INITIALIZE` arrives, and the handler replaces the engine renderer then, so nothing the previous one played is reported while the streams report.
The processor passes those five requests to the handler only while the renderer's latest initialization succeeded, and answers nothing otherwise.
It also drops them from `RPC_R_INITIALIZE` until the initialization completes, as the handler has no renderer for them yet.

The client ignores `RPC_ACQUIRE_CDM` and `RPC_R_SETCDM`.

### Playback

Renderer procedures from the server:

- `RPC_R_FLUSHUNTIL`: with an audio or a video count, the client pauses its local renderer and drops the frames it holds (`RendererWin::Flush`, `0x18009A890`), passes each count to its stream, then sends `RPC_R_FLUSHUNTIL_CALLBACK`; with neither count, it only pauses the local renderer (`RendererWin::Pause`, `0x18009B080`) and sends nothing (`HandleFlushUntil`, `0x180016360`).
- `RPC_R_STARTPLAYINGFROM`: `integer64_value` is the start time in microseconds, or -1 to start without a time.
- `RPC_R_SETPLAYBACKRATE`, `RPC_R_SETVOLUME`: `double_value`.
- `RPC_R_SETLOOP`: `boolean_value`.

Every message the client sends for a renderer is a `CAST_RPC` message with the source id, addressed to the renderer handle:

- `RPC_RC_ONTIMEUPDATE` with `time_usec` and `max_time_usec` both set to the position.
- `RPC_RC_ONBUFFERINGSTATECHANGE`, `RPC_RC_ONENDED`, `RPC_RC_ONVIDEONATURALSIZECHANGE`, `RPC_RC_ONSEEKED`.
- On a failure, an `ON_SINK_ERROR` control message with the error code in `status`, then `RPC_RC_ONERROR`.
- Statistics go in an `ON_SINK_EXTENDED_STATS` control message with the source id.

*IronRDP:* the `RPC_R_FLUSHUNTIL_CALLBACK` goes out as soon as the handler returns.
A flush without a count pauses the engine renderer and keeps its frames; playback resumes with the next `RPC_R_STARTPLAYINGFROM`.

### Reading frames

The client pulls frames: `RPC_DS_READUNTIL` to the stream's remote handle carries the client's local handle as `callback_handle` and, as `count`, the total number of frames requested on the stream so far.
Each request adds one second of frames, computed from the last frame's duration and kept between 5 and 50; the first request adds 5.
The server sends the frames as `MSRDC_DATA` messages and answers the request with `RPC_DS_READUNTIL_CALLBACK`.

*IronRDP:* the callback's `count` replaces the total requested, as Chromium's media remoting receiver does, because a read that ends early with `kConfigChanged` or `kAborted` sent fewer frames than requested.

### Overlay

The server binds a renderer to a layer group with `SET_RENDERER_MAPPING` (renderer id in field 6, mapping id in field 3), places the group with `CONFIGURE_LAYER_GROUP` (mapping id in field 6, `LayerGroupParameters` in field 5), and removes it with `DESTROY_LAYER_GROUP` (mapping id in field 6).
The composition handler binds the mapping to a late-binding frame sink it gets for the source and renderer ids, without looking at the renderer's initialization (`CompositionMessageHandler::HandleMappingCreation`, `0x18001E4E0`), so a mapping does not depend on whether that renderer's latest initialization succeeded.

*IronRDP:* a mapping that names no source applies to every renderer with its handle.
It stays until the server removes it, or until the processor releases a renderer with that handle and keeps no other one with it; a kept renderer whose initialization failed still holds it.

### Tracing

On `SINK_STOP_FULL_TRACING` the client sends its trace log in `SINK_STOP_FULL_TRACING_RESULT` messages, the last with `last` set.

*IronRDP:* the crate keeps no trace log and answers with one chunk holding an empty log and `last` set.

### Double hop

`SINK_INIT_DOUBLE_HOP` turns on double-hop redirection, where the client relays the channel into a nested session (the session side opens the channel with `WTSVirtualChannelOpenEx`).
*IronRDP:* not implemented; the processor ignores it.
