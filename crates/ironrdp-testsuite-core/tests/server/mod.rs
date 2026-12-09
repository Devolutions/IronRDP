mod acceptor;
mod activation;
mod audio_redirection;
mod autodetect;
mod bitmap_update;
mod cliprdr;
mod connection_policy;
mod credential_validator;
mod dynamic_channel_factory;
mod echo;
mod finalize_timeout;
mod framebuffer;
mod max_request_size;
mod multitransport_finalize;
mod negotiation_timeout;
mod pointer_cache_index;
mod pointer_mask;
mod pointer_updates;
mod rdpdr;
mod rdpei;
mod reactivation;
mod remote_app;
mod remotefx_codec_choice;
mod remotefx_entropy_coder;
mod remotefx_surface_command;
mod session_startup;

use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu};
use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_server_session::{ServerActiveStage, ServerActiveStageBuilder, UpdateFragmenter};
use ironrdp_svc::StaticChannelSet;

/// Wraps `static_channels` into an active stage joined under user channel 1002 and I/O channel 1003.
pub(crate) fn stage(static_channels: StaticChannelSet) -> ServerActiveStage {
    ServerActiveStageBuilder {
        static_channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        client_early_capability_flags: ClientEarlyCapabilityFlags::empty(),
        rail: None,
        window_list: None,
        max_graphics_size: None,
        autodetect: false,
        soft_sync_negotiated: false,
        multitransport_response_success: None,
    }
    .build()
}

/// Reassembles the update data `fragmenter` splits into Fast-Path Update PDUs.
pub(crate) fn update_data(mut fragmenter: UpdateFragmenter) -> Vec<u8> {
    let mut buffer = vec![0; fragmenter.size_hint()];
    let mut data = Vec::new();
    while let Some(written) = fragmenter.next(&mut buffer) {
        let mut cursor = ReadCursor::new(&buffer[..written]);
        decode_cursor::<FastPathHeader>(&mut cursor).expect("a Fast-Path header");
        let update = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor).expect("a Fast-Path update");
        data.extend_from_slice(update.data);
    }
    data
}
