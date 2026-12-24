#![allow(unused_crate_dependencies)] // false positives because there is both a library and a binary
#![allow(clippy::unwrap_used, reason = "unwrap is fine in tests")]

mod agent;
mod async_framed;
mod audio_endpoints;
mod audio_retry;
mod avd_nano_side;
mod capture_helpers;
mod client;
#[cfg(any(target_os = "linux", windows))]
mod clipboard_completion;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod cliprdr_native;
#[cfg(windows)]
mod credssp_backend;
mod credssp_provider;
mod daemon_teams_video;
mod directstream;
mod dsgfx;
mod dvc_pipe_proxy;
mod dynamic_channel;
mod e2e;
mod fuzz_regression;
mod gateway_detect;
mod login_log;
mod media_redirection;
mod outbound_queue;
mod playback_device;
mod rdpdr_completion;
#[cfg(windows)]
mod rdpei_native;
mod rdpeudp_tokio;
mod rdpnano_bridge;
mod rdpnano_side_tunnel;
mod rdpnano_udp_srtp;
mod rdptwain_native;
mod rdsext_native;
#[cfg(windows)]
mod sspi_native;
mod static_channel;
mod teams_slimcore;
mod teams_webrtc;
mod tls;
mod vmconnect;
mod volume;
mod web_replay;
