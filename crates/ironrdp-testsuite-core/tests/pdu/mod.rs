mod autodetect;
mod capability_sets;
mod client_auto_reconnect;
mod dynamic_time_zone;
mod gcc;
mod gfx;
mod input;
mod logon_info;
mod mcs;
mod message_channel;
mod orders;
#[expect(
    clippy::needless_raw_strings,
    reason = "the lint is disable to not interfere with expect! macro"
)]
mod pointer;
mod rdp;
mod rdstls;
mod rfx;
mod server_license;
mod server_notifications;
mod server_redirection;
mod slow_path;
mod window;
mod x224;
