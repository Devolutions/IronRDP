//! One RDP session to a browser server, run by `ironrdp-client` on its own thread.

use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination, TransportKind};
use ironrdp_client::h264::H264DecoderFactory;
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{RdpClient, RdpInputSender, RdpOutputEvent};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;

use crate::launch::{Endpoint, Host};

/// What the window learns from the session.
pub enum Event {
    /// Pixels changed: `pixels` covers `width` x `height` at (`x`, `y`) of a `desktop_width` x `desktop_height`
    /// desktop, as premultiplied BGRA rows with no padding.
    Frame {
        desktop_width: u32,
        desktop_height: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// The server's pointer shape, as premultiplied RGBA, or `None` for the default arrow.
    Pointer(Option<Pointer>),
    PointerHidden,
    /// The session is up.
    Connected,
    /// The session ended, with the reason to show.
    Ended(String),
}

/// Local devices and settings prepared on the UI thread for the session.
#[derive(Default)]
pub struct Devices {
    /// The local clipboard; without it, `ironrdp-client` opens its own where it can.
    #[cfg(windows)]
    pub clipboard: Option<crate::devices::Clipboard>,
    /// The window's native handle, which WebAuthn prompts are shown over; 0 when unknown.
    pub window: isize,
    /// The keyboard layout (KLID) the server types keys with.
    pub keyboard_layout: Option<u32>,
    /// Share the device's location with the session.
    pub location: bool,
    /// The NOW-BROWSER channel, and where what the server says on it goes; `None` leaves the chrome to the server.
    pub chrome: Option<(crate::now::Link, crate::now::Deliver)>,
}

pub struct Pointer {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub pixels: Vec<u8>,
}

/// Starts a session to `host` with a `width` x `height` desktop and hands what happens to `deliver`.
pub fn start(
    host: &Host,
    width: u16,
    height: u16,
    scale_factor: u32,
    devices: Devices,
    mut deliver: impl FnMut(Event) + Send + 'static,
) -> anyhow::Result<RdpInputSender> {
    tracing::info!(endpoint = ?host.endpoint, artifacts = %host.artifacts.display(), "Connecting to the browser server");
    let pinned = host.certificate.clone();
    let builder = ConfigBuilder::new()
        .with_username(host.username.clone())
        .with_password(host.password.clone())
        // The server requires NLA; plain TLS is never offered.
        .with_credssp(true)
        .with_tls(false)
        .with_desktop_width(width)
        .with_desktop_height(height)
        .with_desktop_scale_factor(scale_factor)
        // The identity the server sees; it names no machine or user.
        .with_client_name("devolutions-browser")
        .with_client_build(0)
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
        .with_platform(platform())
        .with_graphics_pipeline(true)
        .with_h264_decoder(H264DecoderFactory::platform_default())
        // Everything the browser server redirects: pages copy and paste through the clipboard, play sound, use the
        // microphone and cameras, upload from and save to the drives, print, and sign in with passkeys.
        .with_clipboard(ClipboardType::Enable)
        .with_sound(true)
        .with_audio_capture(true)
        // The server's certificate is self-signed for localhost: accept exactly the one it wrote for this user,
        // never another, whatever name it carries.
        .with_certificate_validation_callback(Arc::new(move |certificate: &[u8], _: &str, _: &str| {
            certificate == pinned.as_slice()
        }));
    #[cfg(windows)]
    let builder = {
        use ironrdp_client::camera::CameraConfig;
        use ironrdp_client::config::DriveRedirection;

        let builder = builder
            .with_rdpdr(true)
            .with_drive_redirection(DriveRedirection::all())
            .with_printers(true)
            .with_easy_print(true)
            .with_cameras(CameraConfig {
                redirect_all: true,
                ..CameraConfig::default()
            })
            .with_webauthn(true)
            .with_location_redirection(devices.location);
        if devices.window == 0 {
            builder
        } else {
            builder.with_webauthn_parent_hwnd(devices.window)
        }
    };
    let builder = match devices.chrome {
        Some((link, deliver)) => builder.with_dvc(move |_| Some(link.processor(Arc::clone(&deliver)))),
        None => builder,
    };
    let builder = match devices.keyboard_layout {
        Some(layout) => builder.with_keyboard_layout(layout),
        None => builder,
    };
    let builder = match &host.endpoint {
        Endpoint::Tcp(addr) => builder.with_destination(Destination::new(addr.clone())?),
        #[cfg(windows)]
        Endpoint::Pipe(path) => builder
            // The pipe carries the whole connection; the name is what TLS and CredSSP see.
            .with_destination(Destination::new("localhost")?)
            .with_transport(TransportKind::NamedPipe { path: path.clone() })
            // The server authenticates pipe connections with NLA too.
            .with_local_transport_enhanced_security(true),
        #[cfg(not(windows))]
        Endpoint::Pipe(_) => anyhow::bail!("named pipes need Windows"),
    };
    let config = builder.build().context("invalid session configuration")?;

    let (sender, mut receiver) = output_channel(64);
    let client = RdpClient::new(config, sender).with_desktop_updates();
    let input = client.input_sender();
    #[cfg(windows)]
    let client = match devices.clipboard {
        Some(clipboard) => {
            clipboard.session.attach(input.clone());
            client.with_cliprdr_backend_factory(clipboard.factory)
        }
        None => client,
    };
    #[cfg(windows)]
    let (client, drive_watcher) = {
        let (factory, watcher) = crate::devices::drives_and_printers(&input)?;
        (client.with_rdpdr_backend_factory(Box::new(factory)), watcher)
    };
    let ended = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    if devices.location {
        crate::devices::share_location(input.clone(), Arc::clone(&ended));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to create the session runtime")?;
    std::thread::Builder::new()
        .name("rdp-session".to_owned())
        .spawn(move || {
            let forwarder = runtime.spawn(async move {
                let mut stats = Stats::default();
                while let Some(event) = receiver.recv().await {
                    if let RdpOutputEvent::DesktopUpdate(update) = &event {
                        stats.record(update.buffer().len());
                    }
                    if let Some(event) = translate(event) {
                        let ended = matches!(event, Event::Ended(_));
                        deliver(event);
                        if ended {
                            break;
                        }
                    }
                }
            });
            runtime.block_on(client.run());
            ended.store(true, Ordering::Release);
            // Drives stop being announced once the session is over.
            #[cfg(windows)]
            drop(drive_watcher);
            // Deliver the final event before the runtime goes.
            if let Err(error) = runtime.block_on(forwarder) {
                tracing::warn!(%error, "Session event forwarder failed");
            }
        })
        .context("failed to start the session thread")?;
    Ok(input)
}

/// Desktop update throughput, logged at debug level every few seconds while pixels flow.
struct Stats {
    since: Instant,
    updates: u64,
    pixels: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            updates: 0,
            pixels: 0,
        }
    }
}

impl Stats {
    const PERIOD: Duration = Duration::from_secs(5);

    fn record(&mut self, pixels: usize) {
        self.updates += 1;
        self.pixels += u64::try_from(pixels).unwrap_or(u64::MAX);
        let elapsed = self.since.elapsed();
        if elapsed >= Self::PERIOD {
            let seconds = elapsed.as_secs_f64();
            #[expect(clippy::cast_precision_loss, reason = "a log line's rates need no exact counts")]
            let (updates, megapixels) = (self.updates as f64 / seconds, self.pixels as f64 / seconds / 1e6);
            tracing::debug!(updates_per_second = %format!("{updates:.1}"), megapixels_per_second = %format!("{megapixels:.2}"), "Desktop updates");
            *self = Self::default();
        }
    }
}

fn platform() -> MajorPlatformType {
    if cfg!(windows) {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    }
}

fn translate(event: RdpOutputEvent) -> Option<Event> {
    Some(match event {
        RdpOutputEvent::DesktopUpdate(update) => {
            let region = update.region();
            Event::Frame {
                desktop_width: u32::from(NonZeroU16::get(update.width())),
                desktop_height: u32::from(NonZeroU16::get(update.height())),
                x: i32::from(region.left),
                y: i32::from(region.top),
                width: u32::from(region.right - region.left + 1),
                height: u32::from(region.bottom - region.top + 1),
                pixels: bgra(update.buffer()),
            }
        }
        RdpOutputEvent::PointerBitmap(pointer) => Event::Pointer(Some(Pointer {
            width: u32::from(pointer.width),
            height: u32::from(pointer.height),
            hotspot_x: u32::from(pointer.hotspot_x),
            hotspot_y: u32::from(pointer.hotspot_y),
            pixels: premultiplied(&pointer.bitmap_data),
        })),
        RdpOutputEvent::PointerDefault => Event::Pointer(None),
        RdpOutputEvent::PointerHidden => Event::PointerHidden,
        RdpOutputEvent::Connected => Event::Connected,
        RdpOutputEvent::ConnectionFailure(error) => Event::Ended(format!("connection failed: {error}")),
        RdpOutputEvent::Terminated(result) => Event::Ended(match result {
            Ok(reason) => format!("disconnected: {reason}"),
            Err(error) => format!("disconnected: {error}"),
        }),
        _ => return None,
    })
}

/// Packed `0x00RRGGBB` pixels as opaque BGRA bytes, which is their little-endian layout with alpha set.
fn bgra(pixels: &[u32]) -> Vec<u8> {
    pixels
        .iter()
        .flat_map(|pixel| (pixel | 0xFF00_0000).to_le_bytes())
        .collect()
}

/// Straight RGBA as the premultiplied RGBA the surface draws.
fn premultiplied(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4)
        .flat_map(|pixel| {
            let alpha = u16::from(pixel[3]);
            let scale = |channel: u8| u8::try_from((u16::from(channel) * alpha + 127) / 255).expect("at most 255");
            [scale(pixel[0]), scale(pixel[1]), scale(pixel[2]), pixel[3]]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: 0x00RRGGBB in little-endian memory is B, G, R, 0; the surface draws premultiplied BGRA, so opaque
    // pixels need alpha 255
    // mutant: channels swapped, or alpha left at zero so the desktop draws transparent
    #[test]
    fn desktop_pixels_become_opaque_bgra() {
        assert_eq!(
            bgra(&[0x0011_2233, 0x00FF_0000]),
            vec![0x33, 0x22, 0x11, 0xFF, 0x00, 0x00, 0xFF, 0xFF]
        );
    }

    // oracle: premultiplied alpha scales each colour channel by alpha / 255, rounding to nearest
    // mutant: straight alpha passed through, drawing a cursor's soft edge too bright
    #[test]
    fn pointer_pixels_are_premultiplied() {
        assert_eq!(
            premultiplied(&[255, 128, 0, 128, 10, 20, 30, 255, 200, 200, 200, 0]),
            vec![128, 64, 0, 128, 10, 20, 30, 255, 0, 0, 0, 0]
        );
    }
}
