mod error_info;
mod graphics_bandwidth;
mod heartbeat;
mod input;
mod input_events;
mod multitransport;
mod refresh_rect;
mod schedule;
mod tunnel_autodetect;
mod update_fragmenter;

use core::any::TypeId;
use core::time::Duration;

use ironrdp_core::{MonotonicInstant, encode_vec, impl_as_any};
use ironrdp_dvc::pdu::{CapabilitiesResponsePdu, CapsVersion, CreateResponsePdu, CreationStatus, DrdynvcClientPdu};
use ironrdp_dvc::{DrdynvcServer, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::Action;
use ironrdp_pdu::PduResult;
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::x224::X224;
use ironrdp_server_session::{ServerActiveStage, ServerActiveStageBuilder, ServerActiveStageOutput};
use ironrdp_svc::{StaticChannelSet, SvcMessage, SvcProcessor as _, client_encode_svc_messages};

const USER_CHANNEL_ID: u16 = 1002;
const IO_CHANNEL_ID: u16 = 1003;
const DRDYNVC_CHANNEL_ID: u16 = 1004;
const MESSAGE_CHANNEL_ID: u16 = 1008;

fn now() -> MonotonicInstant {
    at(0)
}

fn at(milliseconds: u64) -> MonotonicInstant {
    MonotonicInstant::from_millis(milliseconds)
}

/// The redraw interval of the tests that pace redraws.
const REDRAW_INTERVAL: Duration = Duration::from_millis(300);

/// A stage with a message channel, `static_channels`, and nothing else negotiated.
fn builder(static_channels: StaticChannelSet) -> ServerActiveStageBuilder {
    let mut builder = ServerActiveStageBuilder::new(static_channels, USER_CHANNEL_ID, IO_CHANNEL_ID);
    builder.message_channel_id = Some(MESSAGE_CHANNEL_ID);
    builder
}

/// The static channels of a connection whose client joined DRDYNVC, so `drdynvc` has started.
fn drdynvc_channels(mut drdynvc: DrdynvcServer) -> StaticChannelSet {
    drdynvc.start().expect("start DRDYNVC");
    let mut static_channels = StaticChannelSet::new();
    static_channels.insert(drdynvc);
    static_channels.attach_channel_id(TypeId::of::<DrdynvcServer>(), DRDYNVC_CHANNEL_ID);
    static_channels
}

/// An X.224 frame in which the client sends `user_data` on `channel_id`.
fn client_frame(channel_id: u16, user_data: Vec<u8>) -> Vec<u8> {
    encode_vec(&X224(SendDataRequest {
        initiator_id: USER_CHANNEL_ID,
        channel_id,
        user_data: user_data.into(),
    }))
    .expect("encode the frame")
}

/// Hands the stage one client DRDYNVC PDU.
fn send_drdynvc(stage: &mut ServerActiveStage, pdu: DrdynvcClientPdu) -> Vec<ServerActiveStageOutput> {
    let frame = client_encode_svc_messages(vec![SvcMessage::from(pdu)], DRDYNVC_CHANNEL_ID, USER_CHANNEL_ID)
        .expect("encode the DRDYNVC PDU");
    stage
        .process(Action::X224, &frame, now())
        .expect("process the DRDYNVC PDU")
}

/// Has the client answer the DRDYNVC Capabilities Request, after which the server offers its dynamic channels.
fn confirm_drdynvc_capabilities(stage: &mut ServerActiveStage) {
    send_drdynvc(
        stage,
        DrdynvcClientPdu::Capabilities(CapabilitiesResponsePdu::new(CapsVersion::V3)),
    );
}

/// Has the client open the offered dynamic channel `T`, and returns its ID.
fn open_dynamic_channel<T: DvcServerProcessor + 'static>(stage: &mut ServerActiveStage) -> u32 {
    let channel_id = stage
        .get_svc_processor::<DrdynvcServer>()
        .expect("DRDYNVC")
        .get_channel_id_by_type::<T>()
        .expect("the channel is offered");
    send_drdynvc(
        stage,
        DrdynvcClientPdu::Create(CreateResponsePdu::new(channel_id, CreationStatus::OK)),
    );
    channel_id
}

/// A dynamic channel standing in for the graphics pipeline, whose messages the embedder hands to the stage.
#[derive(Debug)]
struct GraphicsChannel;

impl_as_any!(GraphicsChannel);

impl DvcProcessor for GraphicsChannel {
    fn channel_name(&self) -> &str {
        "Test::Graphics"
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for GraphicsChannel {}

/// The static channels of a connection whose DRDYNVC offers [`GraphicsChannel`].
fn graphics_channels() -> StaticChannelSet {
    drdynvc_channels(DrdynvcServer::new().with_dynamic_channel(GraphicsChannel))
}

/// Has the client open [`GraphicsChannel`], and returns its ID.
fn open_graphics(stage: &mut ServerActiveStage) -> u32 {
    confirm_drdynvc_capabilities(stage);
    open_dynamic_channel::<GraphicsChannel>(stage)
}

/// A dynamic channel standing in for the audio playback channel, whose data the embedder routes through the stage.
#[derive(Debug)]
struct AudioChannel;

impl_as_any!(AudioChannel);

impl DvcProcessor for AudioChannel {
    fn channel_name(&self) -> &str {
        "Test::Audio"
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(Vec::new())
    }
}

impl DvcServerProcessor for AudioChannel {}

/// A stage whose graphics and audio channels are open and whose UDP transport is up, with the two channel IDs.
fn stage_with_graphics_and_audio_open() -> (ServerActiveStage, u32, u32) {
    let static_channels = drdynvc_channels(
        DrdynvcServer::new()
            .with_dynamic_channel(GraphicsChannel)
            .with_dynamic_channel(AudioChannel),
    );
    let mut builder = builder(static_channels);
    builder.activation.soft_sync_negotiated = true;
    builder.activation.multitransport_response_success = Some(true);
    let mut stage = builder.build();
    confirm_drdynvc_capabilities(&mut stage);
    let graphics_id = open_dynamic_channel::<GraphicsChannel>(&mut stage);
    let audio_id = open_dynamic_channel::<AudioChannel>(&mut stage);
    stage.udp_transport_opened();
    (stage, graphics_id, audio_id)
}

/// A stage with auto-detect on whose graphics have moved onto the UDP transport, with the graphics channel ID.
fn stage_with_graphics_on_udp() -> (ServerActiveStage, u32) {
    let mut builder = builder(graphics_channels());
    builder.autodetect = true;
    builder.activation.soft_sync_negotiated = true;
    builder.activation.multitransport_response_success = Some(true);
    let mut stage = builder.build();
    let graphics_id = open_graphics(&mut stage);
    stage.udp_transport_opened();

    // The first graphics after the transport comes up ask the client to move the channel, and go over UDP from then on.
    let outputs = stage
        .encode_egfx_messages(Some(graphics_id), vec![SvcMessage::from(vec![0; 16])], now())
        .expect("encode the graphics");
    assert!(
        matches!(
            outputs.as_slice(),
            [
                ServerActiveStageOutput::ResponseFrame(_),
                ServerActiveStageOutput::TunnelData { .. }
            ]
        ),
        "{outputs:?}"
    );
    (stage, graphics_id)
}
