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
mod fast_path;
mod finalize_timeout;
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

use ironrdp_pdu::gcc::ClientEarlyCapabilityFlags;
use ironrdp_server_session::{ServerActiveStage, ServerActiveStageBuilder};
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
